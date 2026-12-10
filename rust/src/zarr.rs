//! Read Zarr arrays using any data source with seekable raw files.
use crate::{
    arrays::{invalid, resolve},
    ArrayBlock, ArrayDType, ArrayInfo, ArrayReadOptions, ArraySelection, CancellationToken,
    CodecReader, DataSource, DecodedStream, Facet, InterchangeError, Metadata, Node, Result,
    StreamOptions,
};
use arrow::{array::*, datatypes::SchemaRef};
use fsspec_rs::{ErrorKind, OperationError};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    io::SeekFrom,
    sync::{Arc, Mutex},
};
use zarrs::{
    array::{Array as ZArray, ArrayBytes, ElementOwned},
    plugin::{ExtensionName, ZarrVersion},
    storage::{
        byte_range::{ByteRange, ByteRangeIterator},
        MaybeBytesIterator, ReadableStorageTraits, StorageError, StoreKey,
    },
};

struct Store {
    source: Arc<dyn DataSource>,
    root: String,
    max_bytes: usize,
    control: Option<crate::ArrayReadControl>,
    failure: Mutex<Option<InterchangeError>>,
}
fn kind(error: &InterchangeError) -> ErrorKind {
    match error {
        InterchangeError::FileSystem(e) => e.kind(),
        InterchangeError::Operation(e) => e.kind(),
        InterchangeError::Io(e) => match e.kind() {
            std::io::ErrorKind::NotFound => ErrorKind::NotFound,
            std::io::ErrorKind::PermissionDenied => ErrorKind::PermissionDenied,
            _ => ErrorKind::Other,
        },
        _ => ErrorKind::Other,
    }
}
fn error(kind: ErrorKind, message: impl Into<String>) -> InterchangeError {
    OperationError::Detailed {
        kind,
        message: message.into(),
        retry_safe: false,
    }
    .into()
}
impl Store {
    fn check(&self) -> Result<()> {
        self.control.as_ref().map_or(Ok(()), |c| c.check())
    }

    fn path(&self, key: &str) -> String {
        if self.root.is_empty() {
            key.to_owned()
        } else {
            format!("{}/{}", self.root.trim_end_matches('/'), key)
        }
    }
    fn fail(&self, e: InterchangeError) -> StorageError {
        let message = e.to_string();
        self.failure.lock().unwrap().get_or_insert(e);
        StorageError::Other(message)
    }
    fn open(
        &self,
        key: &StoreKey,
    ) -> std::result::Result<Option<Box<dyn CodecReader>>, StorageError> {
        self.check().map_err(|e| self.fail(e))?;
        match self.source.open_raw(&self.path(key.as_str())) {
            Ok(file) => Ok(Some(file)),
            Err(e) if kind(&e) == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(self.fail(e)),
        }
    }
    fn decode_error(&self, e: impl std::fmt::Display) -> InterchangeError {
        self.failure
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| error(ErrorKind::Corrupt, e.to_string()))
    }
}
impl ReadableStorageTraits for Store {
    fn get_partial_many<'a>(
        &'a self,
        key: &StoreKey,
        ranges: ByteRangeIterator<'a>,
    ) -> std::result::Result<MaybeBytesIterator<'a>, StorageError> {
        let Some(mut file) = self.open(key)? else {
            return Ok(None);
        };
        let size = file
            .seek(SeekFrom::End(0))
            .map_err(|e| self.fail(e.into()))?;
        Ok(Some(Box::new(ranges.map(move |range| {
            self.check().map_err(|e| self.fail(e))?;
            let (start, end) = match range {
                ByteRange::FromStart(start, length) => {
                    (start, length.map_or(Some(size), |n| start.checked_add(n)))
                }
                ByteRange::Suffix(n) => (
                    size.checked_sub(n)
                        .ok_or_else(|| self.fail(invalid("invalid Zarr byte range")))?,
                    Some(size),
                ),
            };
            let end = end
                .filter(|end| *end >= start && *end <= size)
                .ok_or_else(|| self.fail(invalid("invalid Zarr byte range")))?;
            let len = usize::try_from(end - start)
                .ok()
                .filter(|len| *len <= self.max_bytes)
                .ok_or_else(|| self.fail(invalid("encoded Zarr read exceeds byte limit")))?;
            file.seek(SeekFrom::Start(start))
                .map_err(|e| self.fail(e.into()))?;
            let mut bytes = vec![0; len];
            file.read_exact(&mut bytes)
                .map_err(|e| self.fail(e.into()))?;
            Ok(bytes.into())
        }))))
    }
    fn size_key(&self, key: &StoreKey) -> std::result::Result<Option<u64>, StorageError> {
        self.open(key)?
            .map(|mut f| f.seek(SeekFrom::End(0)).map_err(|e| self.fail(e.into())))
            .transpose()
    }
    fn supports_get_partial(&self) -> bool {
        true
    }
}

/// A read-only Zarr v2/v3 hierarchy over raw files from another source.
/// Supports regular chunks and dense boolean/integer/float32/float64 arrays.
pub struct ZarrDataSource {
    source: Arc<dyn DataSource>,
    root: String,
}
impl ZarrDataSource {
    pub fn new(source: Arc<dyn DataSource>, root: impl Into<String>) -> Result<Self> {
        Ok(Self {
            source,
            root: root.into(),
        })
    }
    fn store(&self, max_bytes: usize, control: Option<crate::ArrayReadControl>) -> Arc<Store> {
        Arc::new(Store {
            source: self.source.clone(),
            root: self.root.clone(),
            max_bytes,
            control,
            failure: Mutex::new(None),
        })
    }
    fn read_from_store(
        &self,
        path: &str,
        selection: &ArraySelection,
        options: ArrayReadOptions,
        store: Arc<Store>,
    ) -> Result<ArrayBlock> {
        let array = self.open(path, store.clone())?;
        let mut info = Self::info(&array)?;
        self.coordinates(path, store.clone(), &mut info)?;
        read(&array, &store, info, selection, options)
    }
    fn node_path(path: &str) -> Result<String> {
        if path.split('/').any(|p| p == "." || p == "..") || path.contains('\\') {
            return Err(invalid(
                "Zarr paths cannot contain dot components or backslashes",
            ));
        }
        Ok(format!("/{}", path.trim_matches('/')))
    }
    fn open(&self, path: &str, store: Arc<Store>) -> Result<ZArray<Store>> {
        let path = Self::node_path(path)?;
        ZArray::open(store.clone(), &path).map_err(|e| {
            if matches!(e, zarrs::array::ArrayCreateError::MissingMetadata) {
                error(ErrorKind::NotFound, format!("Zarr array not found: {path}"))
            } else {
                store.decode_error(e)
            }
        })
    }
    fn info(array: &ZArray<Store>) -> Result<ArrayInfo> {
        let dtype = match array.data_type().name(ZarrVersion::V3).as_deref() {
            Some("bool") => ArrayDType::Bool,
            Some("int8") => ArrayDType::Int8,
            Some("int16") => ArrayDType::Int16,
            Some("int32") => ArrayDType::Int32,
            Some("int64") => ArrayDType::Int64,
            Some("uint8") => ArrayDType::Uint8,
            Some("uint16") => ArrayDType::Uint16,
            Some("uint32") => ArrayDType::Uint32,
            Some("uint64") => ArrayDType::Uint64,
            Some("float32") => ArrayDType::Float32,
            Some("float64") => ArrayDType::Float64,
            _ => {
                return Err(invalid(format!(
                    "unsupported Zarr array dtype: {}",
                    array.data_type()
                )))
            }
        };
        if array.chunk_grid().name(ZarrVersion::V3).as_deref() != Some("regular") {
            return Err(invalid("only regular Zarr chunk grids are supported"));
        }
        let shape = array
            .shape()
            .iter()
            .map(|n| usize::try_from(*n).map_err(|_| invalid("Zarr shape overflows usize")))
            .collect::<Result<Vec<_>>>()?;
        let dimensions = if let Some(names) = array.dimension_names() {
            names
                .iter()
                .enumerate()
                .map(|(i, n)| n.clone().unwrap_or_else(|| format!("dim_{i}")))
                .collect()
        } else if let Some(names) = array.attributes().get("_ARRAY_DIMENSIONS") {
            serde_json::from_value(names.clone())?
        } else {
            (0..shape.len()).map(|i| format!("dim_{i}")).collect()
        };
        let chunk_shape = array
            .chunk_shape_usize(&vec![0; shape.len()])
            .map_err(|e| error(ErrorKind::Corrupt, e.to_string()))?;
        let info = ArrayInfo {
            dimensions,
            shape,
            dtype,
            coordinates: BTreeMap::new(),
            chunk_shape: Some(chunk_shape),
        };
        info.validate()?;
        Ok(info)
    }
    fn coordinates(&self, path: &str, store: Arc<Store>, info: &mut ArrayInfo) -> Result<()> {
        let parent = path
            .trim_matches('/')
            .rsplit_once('/')
            .map_or("", |(p, _)| p);
        for (name, size) in info.dimensions.iter().zip(&info.shape) {
            if name.contains('/') || name == "." || name == ".." {
                continue;
            }
            let sibling = format!("{parent}/{name}");
            let array = match self.open(&sibling, store.clone()) {
                Ok(a) => a,
                Err(e) if kind(&e) == ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if array.shape() != [*size as u64] {
                continue;
            }
            if array.data_type().name(ZarrVersion::V3).as_deref() == Some("string") {
                let labels = string_coordinates(&array, &store, *size)?;
                info.coordinates.insert(name.clone(), labels);
                continue;
            }
            let coordinate_info = Self::info(&array)?;
            let options = ArrayReadOptions {
                max_bytes: store.max_bytes,
                ..Default::default()
            };
            let block = read(
                &array,
                &store,
                coordinate_info,
                &ArraySelection::new(),
                options,
            )?;
            info.coordinates.insert(
                name.clone(),
                crate::arrays::coordinate_values(block.values().as_ref())?,
            );
        }
        Ok(())
    }
}
impl DataSource for ZarrDataSource {
    fn describe(&self, path: &str) -> Result<Node> {
        let store = self.store(ArrayReadOptions::default().max_bytes, None);
        let node = Self::node_path(path)?;
        let prefix = node.trim_matches('/');
        let key = |name: &str| {
            StoreKey::new(if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            })
            .map_err(|e| invalid(e.to_string()))
        };
        if let Some(bytes) = store
            .get(&key("zarr.json")?)
            .map_err(|e| store.decode_error(e))?
        {
            let metadata: Value = serde_json::from_slice(&bytes)
                .map_err(|e| error(ErrorKind::Corrupt, e.to_string()))?;
            if metadata["node_type"] == "group" {
                zarrs::group::Group::open(store.clone(), &node)
                    .map_err(|e| store.decode_error(e))?;
                return Ok(Node::new(path, [Facet::Children, Facet::Metadata]));
            }
        } else if store
            .get(&key(".zgroup")?)
            .map_err(|e| store.decode_error(e))?
            .is_some()
        {
            zarrs::group::Group::open(store.clone(), &node).map_err(|e| store.decode_error(e))?;
            return Ok(Node::new(path, [Facet::Children, Facet::Metadata]));
        }
        let array = self.open(path, store.clone())?;
        if array.data_type().name(ZarrVersion::V3).as_deref() == Some("string") {
            return Ok(Node::new(path, [Facet::Metadata]));
        }
        let mut info = Self::info(&array)?;
        self.coordinates(path, store, &mut info)?;
        Ok(Node::new(
            path,
            [Facet::Array, Facet::Table, Facet::Metadata],
        ))
    }
    fn children(&self, path: &str) -> Result<Vec<Node>> {
        if !self.describe(path)?.has(Facet::Children) {
            return Err(invalid("Zarr node is not a group"));
        }
        let store = self.store(ArrayReadOptions::default().max_bytes, None);
        let prefix = Self::node_path(path)?;
        let physical = store.path(prefix.trim_matches('/'));
        let mut result = Vec::new();
        for child in self.source.children(physical.trim_end_matches('/'))? {
            if !child.has(Facet::Children) {
                continue;
            }
            let name = child.path.trim_end_matches('/').rsplit('/').next().unwrap();
            let logical = format!("{}/{name}", path.trim_matches('/'))
                .trim_start_matches('/')
                .to_owned();
            match self.describe(&logical) {
                Ok(node) => result.push(node),
                Err(e) if kind(&e) == ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(result)
    }
    fn metadata(&self, path: &str) -> Result<Metadata> {
        let store = self.store(ArrayReadOptions::default().max_bytes, None);
        let node = Self::node_path(path)?;
        let prefix = node.trim_matches('/');
        for name in ["zarr.json", ".zattrs"] {
            let key = StoreKey::new(if prefix.is_empty() {
                name.into()
            } else {
                format!("{prefix}/{name}")
            })
            .map_err(|e| invalid(e.to_string()))?;
            if let Some(bytes) = store.get(&key).map_err(|e| store.decode_error(e))? {
                let value: Value = serde_json::from_slice(&bytes)
                    .map_err(|e| error(ErrorKind::Corrupt, e.to_string()))?;
                return if name == "zarr.json" {
                    serde_json::from_value(
                        value
                            .get("attributes")
                            .cloned()
                            .unwrap_or(serde_json::json!({})),
                    )
                    .map_err(Into::into)
                } else {
                    serde_json::from_value(value).map_err(Into::into)
                };
            }
        }
        self.describe(path)?;
        Ok(Metadata::new())
    }
    fn array_info(&self, path: &str) -> Result<ArrayInfo> {
        let store = self.store(ArrayReadOptions::default().max_bytes, None);
        let array = self.open(path, store.clone())?;
        let mut info = Self::info(&array)?;
        self.coordinates(path, store, &mut info)?;
        Ok(info)
    }
    fn read_array_async(
        self: std::sync::Arc<Self>,
        path: String,
        selection: crate::ArraySelection,
        options: crate::ArrayReadOptions,
        control: crate::ArrayReadControl,
    ) -> futures::future::BoxFuture<'static, Result<crate::ArrayBlock>> {
        control.on_worker(move |control| {
            let store = self.store(options.max_bytes, Some(control));
            self.read_from_store(&path, &selection, options, store)
        })
    }
    fn read_array(
        &self,
        path: &str,
        selection: &ArraySelection,
        options: ArrayReadOptions,
    ) -> Result<ArrayBlock> {
        let store = self.store(options.max_bytes, None);
        self.read_from_store(path, selection, options, store)
    }
    fn schema(&self, path: &str) -> Result<SchemaRef> {
        let mut info = self.array_info(path)?;
        info.chunk_shape = None;
        crate::array_table::table_schema(&info)
    }
    fn scan(
        &self,
        path: &str,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        if cancellation.is_cancelled() {
            return Err(InterchangeError::StreamCancelled);
        }
        let batch = self
            .read_array(path, &ArraySelection::new(), Default::default())?
            .to_table()?;
        DecodedStream::new(
            batch.schema(),
            Box::new(std::iter::once(Ok(batch))),
            options,
            cancellation,
        )
    }
}

fn string_coordinates(array: &ZArray<Store>, store: &Store, size: usize) -> Result<Vec<Value>> {
    if array.chunk_grid().name(ZarrVersion::V3).as_deref() != Some("regular") {
        return Err(invalid("only regular Zarr chunk grids are supported"));
    }
    let width = array
        .chunk_shape_usize(&[0])
        .map_err(|e| store.decode_error(e))?[0];
    let budget = |count: usize| {
        let limit = || invalid("Zarr string coordinates exceed read limit");
        if count > ArrayReadOptions::default().max_elements {
            return Err(limit());
        }
        // vlen-utf8 stores a 32-bit count and a 32-bit length per label.
        let overhead = count
            .checked_add(1)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(limit)?;
        store.max_bytes.checked_sub(overhead).ok_or_else(limit)
    };
    let mut remaining = budget(size)?;
    let chunk_limit = budget(width)?;
    let mut labels = Vec::new();
    for start in (0..size).step_by(width) {
        store.check()?;
        let count = width.min(size - start);
        let chunk = array
            .retrieve_chunk_if_exists::<ArrayBytes>(&[(start / width) as u64])
            .map_err(|e| store.decode_error(e))?;
        if let Some(bytes) = chunk {
            if bytes.size() > chunk_limit {
                return Err(invalid("decoded Zarr string chunk exceeds byte limit"));
            }
            let strings = String::from_array_bytes(array.data_type(), bytes)
                .map_err(|e| store.decode_error(e))?;
            if strings.len() != width {
                return Err(error(
                    ErrorKind::Corrupt,
                    "Zarr string chunk length does not match metadata",
                ));
            }
            for label in strings.into_iter().take(count) {
                remaining = remaining
                    .checked_sub(label.len())
                    .ok_or_else(|| invalid("Zarr string coordinates exceed read limit"))?;
                labels.push(Value::String(label));
            }
        } else {
            let fill = std::str::from_utf8(array.fill_value().as_ne_bytes())
                .map_err(|e| store.decode_error(e))?;
            if fill.len() > chunk_limit / width || fill.len() > remaining / count {
                return Err(invalid("Zarr string coordinates exceed read limit"));
            }
            remaining -= fill.len() * count;
            labels.resize(labels.len() + count, Value::String(fill.to_owned()));
        }
    }
    Ok(labels)
}

type ChunkSelections = BTreeMap<Vec<u64>, Vec<(usize, usize)>>;
fn elements<T: ElementOwned + Default + Copy>(
    array: &ZArray<Store>,
    store: &Store,
    chunks: &ChunkSelections,
    count: usize,
) -> Result<Vec<T>> {
    let mut output = vec![T::default(); count];
    for (chunk, locations) in chunks {
        store.check()?;
        let values = array
            .retrieve_chunk::<Vec<T>>(chunk)
            .map_err(|e| store.decode_error(e))?;
        for (out, local) in locations {
            output[*out] = *values.get(*local).ok_or_else(|| {
                error(
                    ErrorKind::Corrupt,
                    "Zarr chunk length does not match metadata",
                )
            })?;
        }
    }
    Ok(output)
}
fn read(
    array: &ZArray<Store>,
    store: &Store,
    info: ArrayInfo,
    selection: &ArraySelection,
    options: ArrayReadOptions,
) -> Result<ArrayBlock> {
    let (selected, axes) = resolve(&info, selection, options)?;
    let count = selected.len()?;
    let chunk_shape = info.chunk_shape.as_ref().unwrap();
    let chunk_bytes = chunk_shape
        .iter()
        .try_fold(info.dtype.element_bytes(), |n, size| n.checked_mul(*size))
        .ok_or_else(|| invalid("Zarr chunk size overflows usize"))?;
    if count > 0 && chunk_bytes > options.max_bytes {
        return Err(invalid("decoded Zarr chunk exceeds byte limit"));
    }
    let mut chunks = ChunkSelections::new();
    for out in 0..count {
        if out % 4096 == 0 {
            store.check()?;
        }
        let mut n = out;
        let mut indices = vec![0; axes.len()];
        let mut local = 0;
        let mut stride = 1;
        for axis in (0..axes.len()).rev() {
            let index = axes[axis].at(n % axes[axis].len());
            n /= axes[axis].len();
            indices[axis] = (index / chunk_shape[axis]) as u64;
            local += (index % chunk_shape[axis]) * stride;
            stride *= chunk_shape[axis];
        }
        chunks.entry(indices).or_default().push((out, local));
    }
    macro_rules! values {
        ($ty:ty, $arrow:ty) => {
            Arc::new(<$arrow>::from(elements::<$ty>(
                array, store, &chunks, count,
            )?)) as ArrayRef
        };
    }
    let values = match info.dtype {
        ArrayDType::Bool => values!(bool, BooleanArray),
        ArrayDType::Int8 => values!(i8, Int8Array),
        ArrayDType::Int16 => values!(i16, Int16Array),
        ArrayDType::Int32 => values!(i32, Int32Array),
        ArrayDType::Int64 => values!(i64, Int64Array),
        ArrayDType::Uint8 => values!(u8, UInt8Array),
        ArrayDType::Uint16 => values!(u16, UInt16Array),
        ArrayDType::Uint32 => values!(u32, UInt32Array),
        ArrayDType::Uint64 => values!(u64, UInt64Array),
        ArrayDType::Float32 => values!(f32, Float32Array),
        ArrayDType::Float64 => values!(f64, Float64Array),
    };
    ArrayBlock::new(selected, values)
}

#[cfg(test)]
#[path = "zarr_tests.rs"]
mod tests;
