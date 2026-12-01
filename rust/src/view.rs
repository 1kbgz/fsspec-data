//! Native file representations of data-source facets.
use std::collections::BTreeMap;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::Arc;

use arrow::{array::RecordBatch, datatypes::SchemaRef};
use fsspec_rs::{
    FileInfo, FileSystem, FilesystemFactory, FsError, FsFile, FsOptions, FsResult, OpenMode,
    OpenOptions, SharedFileSystem,
};
use serde_json::{json, Value};
use tempfile::SpooledTempFile;

use crate::{
    plan_schema_with,
    sink::WriteMode,
    view_write::{fs_error, invalid, EncodedTableFile, TableWriteOptions},
    CancellationToken, CodecReader, DataFormat, DataSink, DataSource, DataWriter, DecodedStream,
    Facet, FileDataSource, Node, ProjectionOptions, Result, SchemaPolicy, StreamOptions,
    WritableDataSource, DEFAULT_REGISTRY,
};

pub type ViewMapping = BTreeMap<String, Vec<String>>;

#[derive(Clone, Debug)]
pub struct ViewOptions {
    pub mapping: ViewMapping,
    pub renderers: Arc<crate::ViewRendererRegistry>,
    pub stream: StreamOptions,
    pub spool_max_size: usize,
    pub provided_schema: Option<SchemaRef>,
    pub requested_schema: Option<SchemaRef>,
    pub schema_policy: SchemaPolicy,
    pub projection: ProjectionOptions,
}
impl Default for ViewOptions {
    fn default() -> Self {
        Self {
            renderers: crate::DEFAULT_VIEW_RENDERERS.clone(),
            mapping: [
                ("table", vec!["raw", "parquet"]),
                ("raw", vec!["raw"]),
                ("metadata", vec!["json"]),
                ("schema", vec!["json"]),
                ("index", vec!["json"]),
            ]
            .into_iter()
            .map(|(k, v)| (k.into(), v.into_iter().map(Into::into).collect()))
            .collect(),
            stream: StreamOptions::default(),
            spool_max_size: 8 * 1024 * 1024,
            provided_schema: None,
            requested_schema: None,
            schema_policy: SchemaPolicy::Exact,
            projection: ProjectionOptions::default(),
        }
    }
}
impl ViewOptions {
    fn converts(&self) -> bool {
        self.provided_schema.is_some()
            || self.requested_schema.is_some()
            || self.schema_policy != SchemaPolicy::Exact
            || !self.projection.is_empty()
    }
    fn validate(&self) -> Result<()> {
        if self.spool_max_size == 0 || self.stream.batch_size == 0 {
            return Err(invalid("spool size and batch size must be positive"));
        }
        for (facet, forms) in &self.mapping {
            let mut seen = std::collections::BTreeSet::new();
            for form in forms {
                let tabular = || {
                    form == "json"
                        || DEFAULT_REGISTRY
                            .get(form)
                            .is_ok_and(|c| c.capabilities().encode)
                };
                let document = matches!(facet.as_str(), "metadata" | "schema" | "index")
                    && self.renderers.get(facet, form)?.is_some();
                let valid = match facet.as_str() {
                    "table" => form == "raw" || tabular(),
                    "raw" => form == "raw",
                    "index" => document || tabular(),
                    "metadata" | "schema" => document,
                    _ => false,
                };
                if !valid || !seen.insert(form) {
                    return Err(invalid("invalid or duplicate view mapping"));
                }
            }
            if !["table", "raw", "index", "metadata", "schema"].contains(&facet.as_str()) {
                return Err(invalid("unknown view facet"));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct ViewEntry {
    pub name: String,
    pub node: Node,
    pub facet: String,
    pub form: String,
}

type OpenTable = dyn Fn(&Node, DataFormat, WriteMode) -> Result<Box<dyn FsFile>> + Send + Sync;

/// Seekable rendered files over a native data source. Listings and sizes are refreshed
/// on each request, so publishing through a sink never leaves stale view caches.
#[derive(Clone)]
pub struct DataViewFileSystem {
    source: Arc<dyn DataSource>,
    root: String,
    options: ViewOptions,
    raw_fs: Option<SharedFileSystem>,
    open_table: Option<Arc<OpenTable>>,
}
impl DataViewFileSystem {
    pub fn new(
        source: Arc<dyn DataSource>,
        root: impl Into<String>,
        options: ViewOptions,
    ) -> Result<Self> {
        options.validate()?;
        Ok(Self {
            source,
            root: root.into(),
            options,
            raw_fs: None,
            open_table: None,
        })
    }
    /// Preserve raw byte writes and deletes on the wrapped filesystem.
    pub fn from_filesystem(
        fs: SharedFileSystem,
        root: impl Into<String>,
        options: ViewOptions,
    ) -> Result<Self> {
        let root = fs.strip_protocol(&root.into());
        let mut view = Self::new(Arc::new(FileDataSource::new(fs.clone())), root, options)?;
        view.raw_fs = Some(fs);
        Ok(view)
    }
    /// Bind typed backend options once. Use `EncodedTableFile` directly when callers
    /// need backend-specific receipts or publication recovery tokens.
    pub fn writable<S>(
        source: Arc<S>,
        root: impl Into<String>,
        options: ViewOptions,
        sink_options: <S::Sink as DataSink>::Options,
        write_options: TableWriteOptions,
    ) -> Result<Self>
    where
        S: WritableDataSource + 'static,
        <S::Sink as DataSink>::Options: Clone + Send + Sync + 'static,
        <S::Sink as DataSink>::Writer: 'static,
        <<S::Sink as DataSink>::Writer as DataWriter>::PublicationReceipt: Send,
    {
        write_options.validate()?;
        let mut view = Self::new(source.clone(), root, options)?;
        view.open_table = Some(Arc::new(move |node, format, mode| {
            if mode == WriteMode::Replace && write_options.retry.is_some() {
                return Err(invalid(
                    "replace recovery requires the original writer/token",
                ));
            }
            if !DEFAULT_REGISTRY.get(&format)?.capabilities().decode {
                return Err(invalid("codec does not decode"));
            }
            let schema = source.schema(&node.path)?;
            let writer =
                source
                    .sink(&node.path)?
                    .open_writer(schema, mode, sink_options.clone())?;
            Ok(Box::new(EncodedTableFile::new(
                writer,
                format,
                write_options.clone(),
            )?))
        }));
        Ok(view)
    }
    fn forms(&self, facet: &str) -> &[String] {
        self.options
            .mapping
            .get(facet)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
    fn path(&self, path: &str) -> Result<String> {
        let path = path.strip_prefix("dataview://").unwrap_or(path);
        let root = self.root.trim_end_matches('/');
        let path = if !root.is_empty() && (path == root || path.starts_with(&format!("{root}/"))) {
            &path[root.len()..]
        } else {
            path
        };
        if path.split('/').any(|p| p == ".." || p == ".") {
            return Err(invalid("view paths cannot contain . or .. segments"));
        }
        Ok(path.trim_matches('/').to_string())
    }
    pub fn resolve(&self, path: &str) -> Result<ViewEntry> {
        let path = self.path(path)?;
        if path.is_empty() {
            return Ok(entry(
                &self.source.describe(&self.root)?,
                "",
                "children",
                "dir",
            ));
        }
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", &path));
        let source_dir = self.source_dir(parent)?;
        if let Some(found) = self.entries(&source_dir)?.remove(name) {
            return Ok(found);
        }
        let mut stems = vec![name];
        for (facet, forms) in &self.options.mapping {
            for form in forms {
                let suffix = if facet == "metadata" || facet == "schema" {
                    format!(".{facet}.{form}")
                } else {
                    format!(".{form}")
                };
                if let Some(stem) = name.strip_suffix(&suffix) {
                    stems.push(stem);
                }
            }
        }
        let resolved = DEFAULT_REGISTRY.split_path(name)?;
        if let Some((stem, _)) = &resolved {
            stems.push(stem);
        }
        if let Some((stem, _)) = name.rsplit_once('.') {
            stems.push(stem);
        }
        for stem in stems {
            let node = match self.source.describe(&join(&source_dir, stem)) {
                Ok(node) => node,
                Err(e) if is_missing(&e) => continue,
                Err(e) => return Err(e),
            };
            if let Some(found) = self
                .render_node(&node, stem)?
                .into_iter()
                .find(|e| e.name == name)
            {
                return Ok(found);
            }
        }
        Err(FsError::NotFound(path).into())
    }
    fn source_dir(&self, path: &str) -> Result<String> {
        if path.is_empty() {
            return Ok(self.root.clone());
        }
        let entry = self.resolve(path)?;
        if entry.facet != "children" {
            return Err(FsError::NotADirectory(path.into()).into());
        }
        Ok(entry.node.path)
    }
    fn entries(&self, path: &str) -> Result<BTreeMap<String, ViewEntry>> {
        let mut entries = BTreeMap::new();
        let mut add = |entry: ViewEntry| -> Result<()> {
            if entries.insert(entry.name.clone(), entry).is_some() {
                return Err(invalid("multiple nodes render the same view filename"));
            }
            Ok(())
        };
        if path == self.root {
            let root = self.source.describe(path)?;
            if !root.has(Facet::Children) {
                for entry in self.render_node(&root, basename(&root.path))? {
                    add(entry)?;
                }
                return Ok(entries);
            }
            for entry in self.render_node(&root, "")? {
                if entry.facet != "children" {
                    add(entry)?;
                }
            }
        }
        for node in self.source.children(path)? {
            for entry in self.render_node(&node, basename(&node.path))? {
                add(entry)?;
            }
        }
        Ok(entries)
    }
    fn render_node(&self, node: &Node, base: &str) -> Result<Vec<ViewEntry>> {
        let resolved = if node.native_format.is_some() {
            DEFAULT_REGISTRY.split_path(base)?
        } else {
            None
        };
        let stem = resolved.as_ref().map_or(base, |(stem, _)| stem.as_str());
        let mut entries = Vec::new();
        if node.has(Facet::Children) {
            entries.push(entry(node, base, "children", "dir"));
            if !node.has(Facet::Table) {
                for form in self.forms("index") {
                    entries.push(entry(node, &format!("{stem}.{form}"), "index", form));
                }
            }
        }
        if node.has(Facet::Table) {
            let forms = self.forms("table");
            let native = node.native_format.as_ref().map(DataFormat::as_str);
            let keep_raw = forms.iter().any(|f| f == "raw")
                && node.has(Facet::Raw)
                && !(self.options.converts() && forms.iter().any(|f| Some(f.as_str()) == native));
            for form in forms {
                if form == "raw" {
                    if keep_raw {
                        entries.push(entry(node, base, "raw", "raw"));
                    }
                } else if !(Some(form.as_str()) == native && keep_raw) {
                    entries.push(entry(node, &format!("{stem}.{form}"), "table", form));
                }
            }
            for form in self.forms("schema") {
                entries.push(entry(
                    node,
                    &format!("{stem}.schema.{form}"),
                    "schema",
                    form,
                ));
            }
        } else if node.has(Facet::Raw) && self.forms("raw").iter().any(|f| f == "raw") {
            entries.push(entry(node, base, "raw", "raw"));
        }
        if node.has(Facet::Metadata) {
            for form in self.forms("metadata") {
                entries.push(entry(
                    node,
                    &format!("{stem}.metadata.{form}"),
                    "metadata",
                    form,
                ));
            }
        }
        Ok(entries)
    }
    fn rows(&self, node: &Node) -> Result<DecodedStream> {
        let options = self.options.stream;
        let stream = if let (Some(schema), Some(format), true) = (
            &self.options.provided_schema,
            node.native_format.as_ref(),
            node.has(Facet::Raw),
        ) {
            DEFAULT_REGISTRY.get(format)?.decode_reader(
                self.source.open_raw(&node.path)?,
                Some(schema.clone()),
                options,
                CancellationToken::new(),
            )?
        } else {
            self.source
                .scan(&node.path, options, CancellationToken::new())?
        };
        if self
            .options
            .provided_schema
            .as_ref()
            .is_some_and(|s| s.fields() != stream.schema.fields())
        {
            return Err(invalid("provided schema does not match source schema"));
        }
        if !self.options.converts() {
            return Ok(stream);
        }
        let schema = self
            .options
            .requested_schema
            .clone()
            .unwrap_or_else(|| stream.schema.clone());
        let plan = plan_schema_with(
            stream.schema.clone(),
            schema.clone(),
            self.options.schema_policy,
            &self.options.projection,
        )?;
        // Limits were already applied by the source; do not apply them a second time.
        DecodedStream::new(
            schema,
            Box::new(stream.map(move |b| plan.apply_batch(&b?))),
            StreamOptions {
                batch_size: options.batch_size,
                ..Default::default()
            },
            CancellationToken::new(),
        )
    }
    fn render(&self, entry: &ViewEntry) -> Result<Box<dyn CodecReader>> {
        if entry.facet == "raw"
            || (entry.facet == "table"
                && entry.node.has(Facet::Raw)
                && entry.node.native_format.as_ref().map(DataFormat::as_str)
                    == Some(entry.form.as_str())
                && !self.options.converts())
        {
            return self.source.open_raw(&entry.node.path);
        }
        let mut output = SpooledTempFile::new(self.options.spool_max_size);
        match entry.facet.as_str() {
            "table" => {
                let mut rows = self.rows(&entry.node)?;
                encode(&entry.form, rows.schema.clone(), &mut rows, &mut output)?;
            }
            "metadata" => output.write_all(&self.document(
                entry,
                &Value::Object(self.source.metadata(&entry.node.path)?),
            )?)?,
            "schema" => {
                let schema = if self.options.converts() {
                    self.rows(&entry.node)?.schema
                } else {
                    self.source.schema(&entry.node.path)?
                };
                let fields: Vec<_> = schema.fields().iter().map(|field| json!({"name": field.name(), "type": field.data_type().to_string(), "nullable": field.is_nullable()})).collect();
                output.write_all(&self.document(entry, &json!({"fields": fields}))?)?;
            }
            "index" => {
                let rows = self
                    .source
                    .children(&entry.node.path)?
                    .into_iter()
                    .map(|node| {
                        let mut row = if node.has(Facet::Metadata) {
                            self.source.metadata(&node.path)?
                        } else {
                            Default::default()
                        };
                        row.insert("name".into(), Value::String(basename(&node.path).into()));
                        Ok(Value::Object(row))
                    })
                    .collect::<Result<Vec<_>>>()?;
                if let Some(renderer) = self.options.renderers.get("index", &entry.form)? {
                    output.write_all(&renderer.render(&Value::Array(rows))?)?;
                } else {
                    let data = rows
                        .into_iter()
                        .map(|mut row| {
                            for value in row.as_object_mut().unwrap().values_mut() {
                                if value.is_array() || value.is_object() {
                                    *value = Value::String(value.to_string());
                                }
                            }
                            row.to_string()
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    let schema = Arc::new(
                        arrow::json::reader::infer_json_schema_from_seekable(
                            &mut io::Cursor::new(data.as_bytes()),
                            None,
                        )?
                        .0,
                    );
                    let mut reader = arrow::json::ReaderBuilder::new(schema.clone())
                        .build(io::Cursor::new(data))?
                        .map(|b| b.map_err(Into::into));
                    encode(&entry.form, schema, &mut reader, &mut output)?;
                }
            }
            _ => return Err(FsError::IsADirectory(entry.name.clone()).into()),
        }
        output.rewind()?;
        Ok(Box::new(output))
    }
    fn document(&self, entry: &ViewEntry, value: &Value) -> Result<Vec<u8>> {
        self.options
            .renderers
            .get(&entry.facet, &entry.form)?
            .ok_or_else(|| invalid("view renderer is not registered"))?
            .render(value)
    }
    fn raw_target(&self, path: &str, create: bool) -> Result<String> {
        if self.raw_fs.is_none() {
            return Err(
                FsError::PermissionDenied("source has no writable raw filesystem".into()).into(),
            );
        }
        match self.resolve(path) {
            Ok(entry) if entry.facet == "raw" => Ok(entry.node.path),
            Ok(_) => Err(FsError::PermissionDenied(
                "rendered entries cannot be removed or overwritten as raw files".into(),
            )
            .into()),
            Err(e) if create && is_missing(&e) => {
                let path = self.path(path)?;
                let (parent, name) = path.rsplit_once('/').unwrap_or(("", &path));
                let target = join(&self.source_dir(parent)?, name);
                let mut node = Node::new(&target, [Facet::Raw, Facet::Metadata]);
                if let Some(format) = DataFormat::try_from_path(name)? {
                    node.facets.insert(Facet::Table);
                    node.native_format = Some(format);
                }
                if self
                    .render_node(&node, name)?
                    .iter()
                    .any(|e| e.name == name && e.facet == "raw")
                {
                    Ok(target)
                } else {
                    Err(
                        FsError::PermissionDenied("raw file is hidden by the view mapping".into())
                            .into(),
                    )
                }
            }
            Err(e) => Err(e),
        }
    }
}
fn encode(
    form: &str,
    schema: SchemaRef,
    rows: &mut dyn Iterator<Item = Result<RecordBatch>>,
    output: &mut (dyn Write + Send),
) -> Result<()> {
    if form == "json" {
        let mut writer = arrow::json::ArrayWriter::new(output);
        for batch in rows {
            writer.write(&batch?)?;
        }
        writer.finish()?;
    } else {
        DEFAULT_REGISTRY
            .get(DataFormat::parse(form)?)?
            .encode_stream(schema, rows, output)?;
    }
    Ok(())
}
fn entry(node: &Node, name: &str, facet: &str, form: &str) -> ViewEntry {
    ViewEntry {
        node: node.clone(),
        name: name.into(),
        facet: facet.into(),
        form: form.into(),
    }
}
fn basename(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
}
fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.into()
    } else {
        format!("{}/{name}", parent.trim_end_matches('/'))
    }
}
fn is_missing(error: &crate::InterchangeError) -> bool {
    matches!(
        error,
        crate::InterchangeError::FileSystem(FsError::NotFound(_))
    ) || matches!(error, crate::InterchangeError::Operation(e) if e.kind() == fsspec_rs::ErrorKind::NotFound)
}

struct ReadFile {
    reader: Box<dyn CodecReader>,
    info: FileInfo,
}
impl ReadFile {
    fn new(name: &str, mut reader: Box<dyn CodecReader>) -> FsResult<Self> {
        let size = reader.seek(SeekFrom::End(0))?;
        reader.rewind()?;
        Ok(Self {
            reader,
            info: FileInfo::file(name, size),
        })
    }
}
impl Read for ReadFile {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.reader.read(b)
    }
}
impl Seek for ReadFile {
    fn seek(&mut self, p: SeekFrom) -> io::Result<u64> {
        self.reader.seek(p)
    }
}
impl Write for ReadFile {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "read-only view file",
        ))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl FsFile for ReadFile {
    fn info(&self) -> FsResult<FileInfo> {
        Ok(self.info.clone())
    }
    fn size(&self) -> FsResult<Option<u64>> {
        Ok(Some(self.info.size))
    }
}
impl FileSystem for DataViewFileSystem {
    fn protocol(&self) -> &[&str] {
        &["dataview"]
    }
    fn ls(&self, path: &str, detail: bool) -> FsResult<Vec<FileInfo>> {
        let path = self.path(path).map_err(fs_error)?;
        let source_dir = self.source_dir(&path).map_err(fs_error)?;
        self.entries(&source_dir)
            .map_err(fs_error)?
            .into_values()
            .map(|e| {
                let name = join(&path, &e.name);
                if e.facet == "children" {
                    Ok(FileInfo::directory(name))
                } else if detail {
                    self.info(&name)
                } else {
                    Ok(FileInfo::file(name, 0))
                }
            })
            .collect()
    }
    fn info(&self, path: &str) -> FsResult<FileInfo> {
        let path = self.path(path).map_err(fs_error)?;
        let entry = self.resolve(&path).map_err(fs_error)?;
        if entry.facet == "children" {
            return Ok(FileInfo::directory(path));
        }
        ReadFile::new(&path, self.render(&entry).map_err(fs_error)?)?.info()
    }
    fn open(
        &self,
        path: &str,
        mode: OpenMode,
        opts: Option<OpenOptions>,
    ) -> FsResult<Box<dyn FsFile>> {
        if mode == OpenMode::Read {
            let entry = self.resolve(path).map_err(fs_error)?;
            return Ok(Box::new(ReadFile::new(
                path,
                self.render(&entry).map_err(fs_error)?,
            )?));
        }
        match self.resolve(path) {
            Ok(entry) if entry.facet == "table" => {
                if self.options.converts() {
                    return Err(FsError::PermissionDenied(
                        "converted views cannot write tables".into(),
                    ));
                }
                if !entry.node.writable.contains(&Facet::Table) {
                    return Err(FsError::PermissionDenied("table has no bound sink".into()));
                }
                let mode = match mode {
                    OpenMode::Write => WriteMode::Replace,
                    OpenMode::Append => WriteMode::Append,
                    _ => {
                        return Err(FsError::NotSupported(
                            "table files support replace and append".into(),
                        ))
                    }
                };
                let format = DataFormat::parse(&entry.form).map_err(fs_error)?;
                let open = self
                    .open_table
                    .as_ref()
                    .ok_or_else(|| FsError::PermissionDenied("view is read-only".into()))?;
                open(&entry.node, format, mode).map_err(fs_error)
            }
            Err(e) if !is_missing(&e) => Err(fs_error(e)),
            _ => {
                let target = self.raw_target(path, true).map_err(fs_error)?;
                self.raw_fs.as_ref().unwrap().open(&target, mode, opts)
            }
        }
    }
    fn rm_file(&self, path: &str) -> FsResult<()> {
        let target = self.raw_target(path, false).map_err(fs_error)?;
        self.raw_fs.as_ref().unwrap().rm_file(&target)
    }
    fn cp_file(&self, src: &str, dst: &str) -> FsResult<()> {
        let mut source = self.open(src, OpenMode::Read, None)?;
        let mut target = self.open(
            dst,
            OpenMode::Write,
            Some(OpenOptions {
                autocommit: false,
                ..Default::default()
            }),
        )?;
        if let Err(e) = io::copy(&mut source, &mut target) {
            let _ = target.discard();
            return Err(e.into());
        }
        target.commit()
    }
    fn mv(&self, src: &str, dst: &str) -> FsResult<()> {
        let source = self.raw_target(src, false).map_err(fs_error)?;
        let target = self.raw_target(dst, true).map_err(fs_error)?;
        self.raw_fs.as_ref().unwrap().mv(&source, &target)
    }
    fn mkdir(&self, _: &str, _: bool) -> FsResult<()> {
        Err(FsError::NotSupported(
            "create source directories through the underlying filesystem".into(),
        ))
    }
    fn rmdir(&self, _: &str) -> FsResult<()> {
        Err(FsError::NotSupported(
            "remove source directories through the underlying filesystem".into(),
        ))
    }
}
/// Register a configured view directly: `registry.register("dataview", view)`.
impl FilesystemFactory for DataViewFileSystem {
    fn create(&self, _: &str, options: &FsOptions) -> FsResult<SharedFileSystem> {
        if !options.is_empty() {
            return Err(FsError::InvalidArgument(
                "configure options on the data view before registration".into(),
            ));
        }
        Ok(Arc::new(self.clone()))
    }
}
