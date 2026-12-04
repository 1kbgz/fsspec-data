use std::io::{self, BufReader, Cursor, Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex};

use arrow::array::{RecordBatch, RecordBatchReader};
use arrow::csv::reader::Format as CsvFormat;
use arrow::csv::{
    ReaderBuilder as CsvReaderBuilder, Writer as CsvWriter, WriterBuilder as CsvWriterBuilder,
};
use arrow::datatypes::{Schema, SchemaRef};
use arrow::ipc::reader::StreamReader;
use arrow::ipc::writer::StreamWriter;
use arrow::json::reader::infer_json_schema;
use arrow::json::{LineDelimitedWriter, ReaderBuilder as JsonReaderBuilder};
use bytes::Bytes;
use parquet::arrow::arrow_reader::{ArrowReaderBuilder, ParquetRecordBatchReaderBuilder};
use parquet::arrow::{ArrowWriter, ProjectionMask};
use parquet::errors::ParquetError;
use parquet::file::reader::{ChunkReader, Length};

use crate::{
    CancellationToken, DataFormat, DecodedStream, InterchangeError, Result, ScanSelection,
    StreamOptions,
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CodecCapabilities {
    pub encode: bool,
    pub decode: bool,
    pub streaming: bool,
    pub needs_schema: bool,
    pub infers_schema: bool,
    pub column_selection: bool,
    pub row_selection: bool,
}

pub struct DecodedBatches {
    pub schema: SchemaRef,
    pub batches: Vec<RecordBatch>,
}

pub trait CodecWriter: Send {
    fn write_batch(&mut self, batch: &RecordBatch) -> Result<()>;
    fn finish(self: Box<Self>) -> Result<()>;
}

pub trait CodecReader: Read + Seek + Send {}

impl<T: Read + Seek + Send> CodecReader for T {}

/// Per-encoding configuration. Implementations must reject unknown options.
pub type CodecOptions = std::collections::BTreeMap<String, serde_json::Value>;

pub trait Codec: Send + Sync {
    fn options(&self) -> CodecOptions {
        CodecOptions::new()
    }
    fn encoding(&self) -> crate::Encoding {
        crate::Encoding {
            format: self.format().as_str().into(),
            options: self.options(),
        }
    }
    /// Return an independent configured handle; never mutate the registered implementation.
    fn configure(&self, _options: &CodecOptions) -> Result<Arc<dyn Codec>> {
        Err(option_error(format!(
            "codec {:?} does not support options",
            self.format().as_str()
        )))
    }
    fn format(&self) -> DataFormat;
    fn capabilities(&self) -> CodecCapabilities;
    /// Internal marker preserving built-in validation through adapters.
    #[doc(hidden)]
    fn is_builtin(&self) -> bool {
        false
    }
    fn descriptor(&self) -> crate::CodecDescriptor {
        crate::CodecDescriptor::for_codec(self.format(), self.capabilities())
    }
    fn encode_stream(
        &self,
        schema: SchemaRef,
        batches: &mut dyn Iterator<Item = Result<RecordBatch>>,
        output: &mut (dyn Write + Send),
    ) -> Result<()> {
        encode_via_owned_writer(self, schema, batches, output)
    }
    fn decode_stream(
        &self,
        data: Vec<u8>,
        schema: Option<SchemaRef>,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream>;

    fn decode_reader(
        &self,
        mut reader: Box<dyn CodecReader>,
        schema: Option<SchemaRef>,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        let mut data = Vec::new();
        reader.read_to_end(&mut data)?;
        self.decode_stream(data, schema, options, cancellation)
    }

    /// Decode selected top-level columns, preserving requested order and duplicates.
    /// The default projects decoded batches; codecs may push selection into decoding.
    fn decode_reader_columns(
        &self,
        reader: Box<dyn CodecReader>,
        schema: Option<SchemaRef>,
        columns: &[String],
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        let stream = self.decode_reader(
            reader,
            schema,
            StreamOptions {
                byte_limit: None,
                ..options
            },
            cancellation.clone(),
        )?;
        crate::stream::project_columns(stream, columns, options, cancellation)
    }

    /// Execute a structured request with local fallback for codecs without filter pushdown.
    fn decode_reader_request(
        &self,
        reader: Box<dyn CodecReader>,
        schema: Option<SchemaRef>,
        request: &crate::ScanRequest,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        let stream = self.decode_reader(
            reader,
            schema,
            StreamOptions {
                row_limit: None,
                byte_limit: None,
                ..options
            },
            cancellation.clone(),
        )?;
        request.apply(stream, options, cancellation)
    }

    /// Select columns and a row offset before applying output limits.
    /// Existing codecs inherit decoded-row skipping; Parquet prunes row groups.
    fn decode_reader_selected(
        &self,
        reader: Box<dyn CodecReader>,
        schema: Option<SchemaRef>,
        selection: &ScanSelection,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        let source_options = if selection.row_offset == 0 {
            options
        } else {
            StreamOptions {
                row_limit: None,
                byte_limit: None,
                ..options
            }
        };
        let stream = match &selection.columns {
            Some(columns) => self.decode_reader_columns(
                reader,
                schema,
                columns,
                source_options,
                cancellation.clone(),
            )?,
            None => self.decode_reader(reader, schema, source_options, cancellation.clone())?,
        };
        if selection.row_offset == 0 {
            return Ok(stream);
        }
        DecodedStream::new_with_offset(
            stream.schema.clone(),
            Box::new(stream),
            options,
            cancellation,
            selection.row_offset,
        )
    }

    fn start_writer<'a>(
        &self,
        _schema: SchemaRef,
        _output: &'a mut (dyn Write + Send),
    ) -> Result<Box<dyn CodecWriter + 'a>> {
        Err(InterchangeError::CodecWriterNotSupported(
            self.format().as_str().to_string(),
        ))
    }

    fn start_owned_writer(
        &self,
        _schema: SchemaRef,
        _output: Box<dyn Write + Send>,
    ) -> Result<Box<dyn CodecWriter>> {
        Err(InterchangeError::CodecWriterNotSupported(
            self.format().as_str().to_string(),
        ))
    }

    /// Infers a schema from the start of an encoded source, reading at most `max_records`
    /// records. A `truncated` sample may end inside a record, which is ignored.
    fn infer_schema(
        &self,
        sample: &[u8],
        max_records: Option<usize>,
        truncated: bool,
    ) -> Result<SchemaRef> {
        let _ = (sample, max_records, truncated);
        Err(InterchangeError::SchemaInferenceNotSupported(
            self.format().as_str().to_string(),
        ))
    }

    fn encode(&self, schema: SchemaRef, batches: &[RecordBatch]) -> Result<Vec<u8>> {
        let mut output = Vec::new();
        let mut batches = batches.iter().cloned().map(Ok);
        self.encode_stream(schema, &mut batches, &mut output)?;
        Ok(output)
    }

    fn decode(&self, data: &[u8], schema: Option<SchemaRef>) -> Result<DecodedBatches> {
        let stream = self.decode_stream(
            data.to_vec(),
            schema,
            StreamOptions::default(),
            CancellationToken::new(),
        )?;
        let schema = stream.schema.clone();
        let batches = stream.collect_batches()?;
        Ok(DecodedBatches { schema, batches })
    }
}

/// The complete records of a sample: all of it, or through its last newline when truncated.
fn complete_records(sample: &[u8], truncated: bool) -> &[u8] {
    if !truncated {
        return sample;
    }
    sample
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(&[][..], |end| &sample[..=end])
}

pub struct ArrowIpcCodec;

struct ArrowIpcWriter<W: Write + Send> {
    schema: SchemaRef,
    writer: StreamWriter<W>,
}

impl<W: Write + Send> CodecWriter for ArrowIpcWriter<W> {
    fn write_batch(&mut self, batch: &RecordBatch) -> Result<()> {
        validate_batch(&self.schema, batch)?;
        self.writer.write(batch)?;
        self.writer.flush()?;
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<()> {
        self.writer.finish()?;
        Ok(())
    }
}

impl Codec for ArrowIpcCodec {
    fn is_builtin(&self) -> bool {
        true
    }
    fn format(&self) -> DataFormat {
        DataFormat::Arrow
    }

    fn capabilities(&self) -> CodecCapabilities {
        CodecCapabilities {
            encode: true,
            decode: true,
            streaming: true,
            ..Default::default()
        }
    }

    fn encode_stream(
        &self,
        schema: SchemaRef,
        batches: &mut dyn Iterator<Item = Result<RecordBatch>>,
        output: &mut (dyn Write + Send),
    ) -> Result<()> {
        let mut writer = self.start_writer(schema, output)?;
        for batch in batches {
            writer.write_batch(&batch?)?;
        }
        writer.finish()
    }

    fn decode_stream(
        &self,
        data: Vec<u8>,
        _schema: Option<SchemaRef>,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        self.decode_reader(Box::new(Cursor::new(data)), None, options, cancellation)
    }

    fn decode_reader(
        &self,
        reader: Box<dyn CodecReader>,
        _schema: Option<SchemaRef>,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        let reader = StreamReader::try_new(reader, None)?;
        let schema = reader.schema();
        DecodedStream::new(
            schema,
            Box::new(reader.map(|batch| batch.map_err(InterchangeError::from))),
            options,
            cancellation,
        )
    }

    fn start_writer<'a>(
        &self,
        schema: SchemaRef,
        output: &'a mut (dyn Write + Send),
    ) -> Result<Box<dyn CodecWriter + 'a>> {
        let writer = StreamWriter::try_new(output, schema.as_ref())?;
        Ok(Box::new(ArrowIpcWriter { schema, writer }))
    }

    fn start_owned_writer(
        &self,
        schema: SchemaRef,
        output: Box<dyn Write + Send>,
    ) -> Result<Box<dyn CodecWriter>> {
        let writer = StreamWriter::try_new(output, schema.as_ref())?;
        Ok(Box::new(ArrowIpcWriter { schema, writer }))
    }
}

pub struct ParquetCodec;

struct SharedReader {
    reader: Arc<Mutex<Box<dyn CodecReader>>>,
    position: u64,
}

impl Read for SharedReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let mut reader = self
            .reader
            .lock()
            .map_err(|_| io::Error::other("parquet reader lock is poisoned"))?;
        reader.seek(SeekFrom::Start(self.position))?;
        let read = reader.read(buffer)?;
        self.position += read as u64;
        Ok(read)
    }
}

struct SeekableChunkReader {
    reader: Arc<Mutex<Box<dyn CodecReader>>>,
    len: u64,
}

impl SeekableChunkReader {
    fn new(mut reader: Box<dyn CodecReader>) -> Result<Self> {
        let len = reader.seek(SeekFrom::End(0))?;
        reader.seek(SeekFrom::Start(0))?;
        Ok(Self {
            reader: Arc::new(Mutex::new(reader)),
            len,
        })
    }
}

impl Length for SeekableChunkReader {
    fn len(&self) -> u64 {
        self.len
    }
}

impl ChunkReader for SeekableChunkReader {
    type T = SharedReader;

    fn get_read(&self, start: u64) -> parquet::errors::Result<Self::T> {
        Ok(SharedReader {
            reader: Arc::clone(&self.reader),
            position: start,
        })
    }

    fn get_bytes(&self, start: u64, length: usize) -> parquet::errors::Result<Bytes> {
        let mut reader = self
            .reader
            .lock()
            .map_err(|_| ParquetError::General("parquet reader lock is poisoned".to_string()))?;
        reader.seek(SeekFrom::Start(start))?;
        let mut buffer = vec![0; length];
        reader.read_exact(&mut buffer)?;
        Ok(buffer.into())
    }
}

struct ParquetWriter<W: Write + Send> {
    schema: SchemaRef,
    writer: ArrowWriter<W>,
}

impl<W: Write + Send> CodecWriter for ParquetWriter<W> {
    fn write_batch(&mut self, batch: &RecordBatch) -> Result<()> {
        validate_batch(&self.schema, batch)?;
        self.writer.write(batch)?;
        self.writer.flush()?;
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<()> {
        self.writer.finish()?;
        Ok(())
    }
}

pub(crate) fn select_parquet<T>(
    mut builder: ArrowReaderBuilder<T>,
    selection: &ScanSelection,
    options: StreamOptions,
) -> Result<ArrowReaderBuilder<T>> {
    if let Some(columns) = &selection.columns {
        let indices = columns
            .iter()
            .map(|name| builder.schema().index_of(name))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let projection = ProjectionMask::roots(builder.parquet_schema(), indices);
        builder = builder.with_projection(projection);
    }

    let mut offset = selection.row_offset;
    let mut remaining = options.row_limit.unwrap_or(usize::MAX);
    let mut row_groups = Vec::new();
    let mut first_group_offset = 0;
    for (index, group) in builder.metadata().row_groups().iter().enumerate() {
        if remaining == 0 {
            break;
        }
        let rows = usize::try_from(group.num_rows())
            .map_err(|_| ParquetError::General("row count does not fit usize".into()))?;
        if offset >= rows {
            offset -= rows;
            continue;
        }
        if row_groups.is_empty() {
            first_group_offset = offset;
        }
        row_groups.push(index);
        remaining -= remaining.min(rows - offset);
        offset = 0;
    }
    builder = builder
        .with_row_groups(row_groups)
        .with_offset(first_group_offset)
        .with_batch_size(options.batch_size);
    if let Some(limit) = options.row_limit {
        builder = builder.with_limit(limit);
    }
    Ok(builder)
}

fn decode_parquet_reader(
    reader: Box<dyn CodecReader>,
    selection: &ScanSelection,
    options: StreamOptions,
    cancellation: CancellationToken,
    filter: Option<&crate::FilterExpr>,
) -> Result<DecodedStream> {
    if options.batch_size == 0 {
        return Err(InterchangeError::InvalidBatchSize);
    }
    let reader = SeekableChunkReader::new(reader)?;
    let builder = ParquetRecordBatchReaderBuilder::try_new_with_options(
        reader,
        crate::parquet_filter::reader_options(filter),
    )?;
    let metadata = builder.schema().metadata().clone();
    let builder =
        select_parquet_filtered(builder, selection, options, filter, cancellation.clone())?;
    let reader = builder.build()?;
    let schema = Arc::new(reader.schema().as_ref().clone().with_metadata(metadata));
    let batch_schema = schema.clone();
    let batch_cancellation = cancellation.clone();
    let stream = DecodedStream::new(
        schema,
        Box::new(reader.map(move |batch| {
            if batch_cancellation.is_cancelled() {
                return Err(InterchangeError::StreamCancelled);
            }
            Ok(batch?.with_schema(batch_schema.clone())?)
        })),
        StreamOptions {
            byte_limit: None,
            ..options
        },
        cancellation.clone(),
    )?;
    match &selection.columns {
        Some(columns) => crate::stream::project_columns(stream, columns, options, cancellation),
        None => DecodedStream::new(
            stream.schema.clone(),
            Box::new(stream),
            options,
            cancellation,
        ),
    }
}

pub(crate) fn select_parquet_filtered<T>(
    builder: ArrowReaderBuilder<T>,
    selection: &ScanSelection,
    options: StreamOptions,
    filter: Option<&crate::FilterExpr>,
    cancellation: CancellationToken,
) -> Result<ArrowReaderBuilder<T>> {
    if filter.is_some() {
        if let Some(columns) = &selection.columns {
            for column in columns {
                crate::filter::column_index(builder.schema(), column)?;
            }
        }
    }
    let Some(filter) = filter else {
        return select_parquet(builder, selection, options);
    };
    let prepared = filter.prepare(builder.schema())?;
    let groups = builder
        .metadata()
        .row_groups()
        .iter()
        .enumerate()
        .filter(|(_, group)| prepared.may_match(group))
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let rows = groups
        .iter()
        .map(|&index| crate::parquet_filter::select_pages(&prepared, builder.metadata(), index))
        .collect();
    let predicate = crate::parquet_filter::row_filter(
        filter,
        builder.schema(),
        builder.parquet_schema(),
        cancellation,
    )?;
    Ok(select_parquet(builder, selection, options)?
        .with_row_groups(groups)
        .with_row_selection(rows)
        .with_row_filter(predicate))
}

impl Codec for ParquetCodec {
    fn is_builtin(&self) -> bool {
        true
    }
    fn format(&self) -> DataFormat {
        DataFormat::Parquet
    }

    fn capabilities(&self) -> CodecCapabilities {
        CodecCapabilities {
            encode: true,
            decode: true,
            streaming: true,
            column_selection: true,
            row_selection: true,
            ..Default::default()
        }
    }

    fn encode_stream(
        &self,
        schema: SchemaRef,
        batches: &mut dyn Iterator<Item = Result<RecordBatch>>,
        output: &mut (dyn Write + Send),
    ) -> Result<()> {
        let mut writer = self.start_writer(schema, output)?;
        for batch in batches {
            writer.write_batch(&batch?)?;
        }
        writer.finish()
    }

    fn decode_stream(
        &self,
        data: Vec<u8>,
        _schema: Option<SchemaRef>,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        self.decode_reader(Box::new(Cursor::new(data)), None, options, cancellation)
    }

    fn decode_reader(
        &self,
        reader: Box<dyn CodecReader>,
        schema: Option<SchemaRef>,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        self.decode_reader_selected(
            reader,
            schema,
            &ScanSelection::default(),
            options,
            cancellation,
        )
    }

    fn decode_reader_columns(
        &self,
        reader: Box<dyn CodecReader>,
        schema: Option<SchemaRef>,
        columns: &[String],
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        self.decode_reader_selected(
            reader,
            schema,
            &ScanSelection {
                columns: Some(columns.to_vec()),
                row_offset: 0,
            },
            options,
            cancellation,
        )
    }

    fn decode_reader_selected(
        &self,
        reader: Box<dyn CodecReader>,
        _schema: Option<SchemaRef>,
        selection: &ScanSelection,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        decode_parquet_reader(reader, selection, options, cancellation, None)
    }

    fn decode_reader_request(
        &self,
        reader: Box<dyn CodecReader>,
        _schema: Option<SchemaRef>,
        request: &crate::ScanRequest,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        let output = crate::ScanRequest {
            filter: None,
            ..request.clone()
        };
        let stream = decode_parquet_reader(
            reader,
            &output.read_selection(),
            StreamOptions {
                row_limit: None,
                byte_limit: None,
                ..options
            },
            cancellation.clone(),
            request.filter.as_ref(),
        )?;
        output.apply(stream, options, cancellation)
    }

    fn start_writer<'a>(
        &self,
        schema: SchemaRef,
        output: &'a mut (dyn Write + Send),
    ) -> Result<Box<dyn CodecWriter + 'a>> {
        let writer = ArrowWriter::try_new(output, schema.clone(), None)?;
        Ok(Box::new(ParquetWriter { schema, writer }))
    }

    fn start_owned_writer(
        &self,
        schema: SchemaRef,
        output: Box<dyn Write + Send>,
    ) -> Result<Box<dyn CodecWriter>> {
        let writer = ArrowWriter::try_new(output, schema.clone(), None)?;
        Ok(Box::new(ParquetWriter { schema, writer }))
    }
}

pub struct CsvCodec;

struct CsvCodecWriter<W: Write + Send> {
    schema: SchemaRef,
    writer: CsvWriter<W>,
}

impl<W: Write + Send> CodecWriter for CsvCodecWriter<W> {
    fn write_batch(&mut self, batch: &RecordBatch) -> Result<()> {
        validate_batch(&self.schema, batch)?;
        self.writer.write(batch)?;
        Ok(())
    }

    fn finish(self: Box<Self>) -> Result<()> {
        Ok(())
    }
}

impl Codec for CsvCodec {
    fn configure(&self, options: &CodecOptions) -> Result<Arc<dyn Codec>> {
        Ok(Arc::new(ConfiguredCsv::new(options)?))
    }
    fn is_builtin(&self) -> bool {
        true
    }
    fn format(&self) -> DataFormat {
        DataFormat::Csv
    }

    fn capabilities(&self) -> CodecCapabilities {
        CodecCapabilities {
            encode: true,
            decode: true,
            streaming: true,
            needs_schema: true,
            infers_schema: true,
            ..Default::default()
        }
    }

    fn encode_stream(
        &self,
        schema: SchemaRef,
        batches: &mut dyn Iterator<Item = Result<RecordBatch>>,
        output: &mut (dyn Write + Send),
    ) -> Result<()> {
        let mut writer = self.start_writer(schema, output)?;
        for batch in batches {
            writer.write_batch(&batch?)?;
        }
        writer.finish()
    }

    fn decode_stream(
        &self,
        data: Vec<u8>,
        schema: Option<SchemaRef>,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        self.decode_reader(Box::new(Cursor::new(data)), schema, options, cancellation)
    }

    fn decode_reader(
        &self,
        reader: Box<dyn CodecReader>,
        schema: Option<SchemaRef>,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        let schema = required_schema(DataFormat::Csv, schema)?;
        let reader = CsvReaderBuilder::new(schema.clone())
            .with_header(true)
            .with_batch_size(options.batch_size)
            .build(reader)?;
        DecodedStream::new(
            schema,
            Box::new(reader.map(|batch| batch.map_err(InterchangeError::from))),
            options,
            cancellation,
        )
    }

    fn infer_schema(
        &self,
        sample: &[u8],
        max_records: Option<usize>,
        truncated: bool,
    ) -> Result<SchemaRef> {
        let (schema, _) = CsvFormat::default()
            .with_header(true)
            .infer_schema(complete_records(sample, truncated), max_records)?;
        Ok(Arc::new(schema))
    }

    fn start_writer<'a>(
        &self,
        schema: SchemaRef,
        output: &'a mut (dyn Write + Send),
    ) -> Result<Box<dyn CodecWriter + 'a>> {
        let writer = CsvWriterBuilder::new().build(output);
        Ok(Box::new(CsvCodecWriter { schema, writer }))
    }

    fn start_owned_writer(
        &self,
        schema: SchemaRef,
        output: Box<dyn Write + Send>,
    ) -> Result<Box<dyn CodecWriter>> {
        let writer = CsvWriterBuilder::new().build(output);
        Ok(Box::new(CsvCodecWriter { schema, writer }))
    }
}

pub struct JsonLinesCodec;

struct JsonLinesCodecWriter<W: Write + Send> {
    schema: SchemaRef,
    writer: LineDelimitedWriter<W>,
}

impl<W: Write + Send> CodecWriter for JsonLinesCodecWriter<W> {
    fn write_batch(&mut self, batch: &RecordBatch) -> Result<()> {
        validate_batch(&self.schema, batch)?;
        self.writer.write(batch)?;
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<()> {
        self.writer.finish()?;
        Ok(())
    }
}

impl Codec for JsonLinesCodec {
    fn is_builtin(&self) -> bool {
        true
    }
    fn format(&self) -> DataFormat {
        DataFormat::JsonLines
    }

    fn capabilities(&self) -> CodecCapabilities {
        CodecCapabilities {
            encode: true,
            decode: true,
            streaming: true,
            needs_schema: true,
            infers_schema: true,
            ..Default::default()
        }
    }

    fn encode_stream(
        &self,
        schema: SchemaRef,
        batches: &mut dyn Iterator<Item = Result<RecordBatch>>,
        output: &mut (dyn Write + Send),
    ) -> Result<()> {
        let mut writer = self.start_writer(schema, output)?;
        for batch in batches {
            writer.write_batch(&batch?)?;
        }
        writer.finish()
    }

    fn decode_stream(
        &self,
        data: Vec<u8>,
        schema: Option<SchemaRef>,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        self.decode_reader(Box::new(Cursor::new(data)), schema, options, cancellation)
    }

    fn decode_reader(
        &self,
        reader: Box<dyn CodecReader>,
        schema: Option<SchemaRef>,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        let schema = required_schema(DataFormat::JsonLines, schema)?;
        let reader = JsonReaderBuilder::new(schema.clone())
            .with_batch_size(options.batch_size)
            .build(BufReader::new(reader))?;
        DecodedStream::new(
            schema,
            Box::new(reader.map(|batch| batch.map_err(InterchangeError::from))),
            options,
            cancellation,
        )
    }

    fn infer_schema(
        &self,
        sample: &[u8],
        max_records: Option<usize>,
        truncated: bool,
    ) -> Result<SchemaRef> {
        let records = complete_records(sample, truncated);
        let (schema, _) = infer_json_schema(records, max_records)?;
        let fields = crate::json_schema::record_keys(records, max_records)
            .iter()
            .filter_map(|key| schema.field_with_name(key).ok().cloned())
            .collect::<Vec<_>>();
        Ok(Arc::new(Schema::new(fields)))
    }

    fn start_writer<'a>(
        &self,
        schema: SchemaRef,
        output: &'a mut (dyn Write + Send),
    ) -> Result<Box<dyn CodecWriter + 'a>> {
        let writer = LineDelimitedWriter::new(output);
        Ok(Box::new(JsonLinesCodecWriter { schema, writer }))
    }

    fn start_owned_writer(
        &self,
        schema: SchemaRef,
        output: Box<dyn Write + Send>,
    ) -> Result<Box<dyn CodecWriter>> {
        let writer = LineDelimitedWriter::new(output);
        Ok(Box::new(JsonLinesCodecWriter { schema, writer }))
    }
}

fn required_schema(format: DataFormat, schema: Option<SchemaRef>) -> Result<SchemaRef> {
    schema.ok_or_else(|| InterchangeError::DecodeSchemaRequired(format.as_str().to_string()))
}

pub(crate) fn validate_batch(schema: &SchemaRef, batch: &RecordBatch) -> Result<()> {
    if batch.schema().as_ref() != schema.as_ref() {
        return Err(InterchangeError::InputSchema);
    }
    Ok(())
}

/// Adapt a borrowed output to an owned writer without retaining caller references.
pub(crate) fn encode_via_owned_writer<C: Codec + ?Sized>(
    codec: &C,
    schema: SchemaRef,
    batches: &mut dyn Iterator<Item = Result<RecordBatch>>,
    output: &mut (dyn Write + Send),
) -> Result<()> {
    let mut file = tempfile::tempfile()?;
    let mut writer = codec.start_owned_writer(schema, Box::new(file.try_clone()?))?;
    for batch in batches {
        writer.write_batch(&batch?)?;
    }
    writer.finish()?;
    file.rewind()?;
    io::copy(&mut file, output)?;
    Ok(())
}

struct ConfiguredCsv {
    options: CodecOptions,
    delimiter: u8,
    gzip: bool,
}
impl ConfiguredCsv {
    fn new(options: &CodecOptions) -> Result<Self> {
        for name in options.keys() {
            if !matches!(name.as_str(), "delimiter" | "compression") {
                return Err(option_error(format!("unknown CSV option {name:?}")));
            }
        }
        let delimiter = match options.get("delimiter") {
            None => b',',
            Some(serde_json::Value::String(value))
                if value.len() == 1
                    && !matches!(value.as_bytes()[0], b'\r' | b'\n' | b'"' | 0)
                    && value.is_ascii() =>
            {
                value.as_bytes()[0]
            }
            _ => {
                return Err(option_error(
                    "CSV delimiter must be one ASCII byte other than quote, newline or NUL",
                ))
            }
        };
        let gzip = match options.get("compression") {
            None => false,
            Some(serde_json::Value::String(value)) if value == "gzip" => true,
            Some(serde_json::Value::String(value)) if value == "none" => false,
            _ => return Err(option_error("CSV compression must be gzip or none")),
        };
        Ok(Self {
            options: options.clone(),
            delimiter,
            gzip,
        })
    }
}
fn option_error(message: impl Into<String>) -> InterchangeError {
    fsspec_rs::FsError::InvalidArgument(message.into()).into()
}
struct GzipCsvWriter {
    schema: SchemaRef,
    writer: CsvWriter<flate2::write::GzEncoder<Box<dyn Write + Send>>>,
}
impl CodecWriter for GzipCsvWriter {
    fn write_batch(&mut self, batch: &RecordBatch) -> Result<()> {
        validate_batch(&self.schema, batch)?;
        self.writer.write(batch)?;
        Ok(())
    }
    fn finish(self: Box<Self>) -> Result<()> {
        let mut output = self.writer.into_inner().finish()?;
        output.flush()?;
        Ok(())
    }
}
impl Codec for ConfiguredCsv {
    fn format(&self) -> DataFormat {
        DataFormat::Csv
    }
    fn capabilities(&self) -> CodecCapabilities {
        CsvCodec.capabilities()
    }
    fn is_builtin(&self) -> bool {
        true
    }
    fn options(&self) -> CodecOptions {
        self.options.clone()
    }
    fn configure(&self, options: &CodecOptions) -> Result<Arc<dyn Codec>> {
        CsvCodec.configure(options)
    }
    fn decode_stream(
        &self,
        data: Vec<u8>,
        schema: Option<SchemaRef>,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        self.decode_reader(Box::new(Cursor::new(data)), schema, options, cancellation)
    }
    fn decode_reader(
        &self,
        reader: Box<dyn CodecReader>,
        schema: Option<SchemaRef>,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        let schema = required_schema(DataFormat::Csv, schema)?;
        let reader: Box<dyn Read + Send> = if self.gzip {
            Box::new(flate2::read::MultiGzDecoder::new(reader))
        } else {
            reader
        };
        let reader = CsvReaderBuilder::new(schema.clone())
            .with_header(true)
            .with_delimiter(self.delimiter)
            .with_batch_size(options.batch_size)
            .build(reader)?;
        DecodedStream::new(
            schema,
            Box::new(reader.map(|b| b.map_err(Into::into))),
            options,
            cancellation,
        )
    }
    fn infer_schema(
        &self,
        sample: &[u8],
        max_records: Option<usize>,
        truncated: bool,
    ) -> Result<SchemaRef> {
        let reader: Box<dyn Read + '_> = if self.gzip {
            Box::new(flate2::read::MultiGzDecoder::new(sample))
        } else {
            Box::new(complete_records(sample, truncated))
        };
        let (schema, _) = CsvFormat::default()
            .with_header(true)
            .with_delimiter(self.delimiter)
            .infer_schema(reader, max_records)?;
        Ok(Arc::new(schema))
    }
    fn start_owned_writer(
        &self,
        schema: SchemaRef,
        output: Box<dyn Write + Send>,
    ) -> Result<Box<dyn CodecWriter>> {
        let builder = CsvWriterBuilder::new().with_delimiter(self.delimiter);
        if self.gzip {
            Ok(Box::new(GzipCsvWriter {
                schema,
                writer: builder.build(flate2::write::GzEncoder::new(
                    output,
                    flate2::Compression::default(),
                )),
            }))
        } else {
            Ok(Box::new(CsvCodecWriter {
                schema,
                writer: builder.build(output),
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{CodecRegistry, DEFAULT_REGISTRY};
    use std::collections::HashMap;
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use arrow::array::{Int64Array, RecordBatch, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};

    use super::*;

    #[derive(Clone, Default)]
    struct SharedSink(Arc<Mutex<Vec<u8>>>);

    impl SharedSink {
        fn bytes(&self) -> Vec<u8> {
            self.0.lock().unwrap().clone()
        }

        fn len(&self) -> usize {
            self.0.lock().unwrap().len()
        }
    }

    impl Write for SharedSink {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct CountingReader {
        inner: Cursor<Vec<u8>>,
        bytes_read: Arc<AtomicUsize>,
        ranges: Arc<Mutex<Vec<std::ops::Range<u64>>>>,
    }

    impl CountingReader {
        fn new(data: Vec<u8>) -> (Self, Arc<AtomicUsize>) {
            let bytes_read = Arc::new(AtomicUsize::new(0));
            (
                Self {
                    inner: Cursor::new(data),
                    bytes_read: Arc::clone(&bytes_read),
                    ranges: Arc::default(),
                },
                bytes_read,
            )
        }
    }

    impl Read for CountingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let start = self.inner.position();
            let read = self.inner.read(buffer)?;
            self.ranges.lock().unwrap().push(start..start + read as u64);
            self.bytes_read.fetch_add(read, Ordering::Relaxed);
            Ok(read)
        }
    }

    impl Seek for CountingReader {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.inner.seek(position)
        }
    }

    fn fixture() -> (SchemaRef, Vec<RecordBatch>) {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, true),
        ]));
        let first = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from(vec![1, 2])),
                Arc::new(StringArray::from(vec!["ada", "grace"])),
            ],
        )
        .unwrap();
        let second = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from(vec![3])),
                Arc::new(StringArray::from(vec!["margaret"])),
            ],
        )
        .unwrap();
        (schema, vec![first, second])
    }

    #[test]
    fn default_registry_declares_arrow_ipc_capabilities() {
        let codec = DEFAULT_REGISTRY.get(DataFormat::Arrow).unwrap();

        assert_eq!(
            codec.capabilities(),
            CodecCapabilities {
                encode: true,
                decode: true,
                streaming: true,
                ..Default::default()
            }
        );
    }

    #[test]
    fn registry_rejects_unregistered_formats() {
        let error = CodecRegistry::new()
            .get(DataFormat::Csv)
            .err()
            .unwrap()
            .to_string();

        assert!(error.contains("no codec is registered"));
    }

    #[test]
    fn arrow_ipc_round_trip_preserves_schema_and_batches() {
        let (schema, batches) = fixture();
        let codec = DEFAULT_REGISTRY.get(DataFormat::Arrow).unwrap();

        let encoded = codec.encode(schema.clone(), &batches).unwrap();
        let decoded = codec.decode(&encoded, None).unwrap();

        assert_eq!(decoded.schema, schema);
        assert_eq!(decoded.batches, batches);
    }

    #[test]
    fn arrow_ipc_preserves_empty_stream_schema() {
        let (schema, _) = fixture();
        let codec = DEFAULT_REGISTRY.get(DataFormat::Arrow).unwrap();

        let encoded = codec.encode(schema.clone(), &[]).unwrap();
        let decoded = codec.decode(&encoded, None).unwrap();

        assert_eq!(decoded.schema, schema);
        assert!(decoded.batches.is_empty());
    }

    #[test]
    fn reader_backed_decoding_round_trips_all_formats() {
        let (schema, batches) = fixture();

        for format in [
            DataFormat::Arrow,
            DataFormat::Parquet,
            DataFormat::Csv,
            DataFormat::JsonLines,
            DataFormat::Avro,
        ] {
            let codec = DEFAULT_REGISTRY.get(&format).unwrap();
            let encoded = codec.encode(schema.clone(), &batches).unwrap();
            let decode_schema = match format {
                DataFormat::Csv | DataFormat::JsonLines => Some(schema.clone()),
                _ => None,
            };
            let (reader, _) = CountingReader::new(encoded);
            let decoded = codec
                .decode_reader(
                    Box::new(reader),
                    decode_schema,
                    StreamOptions::default(),
                    CancellationToken::new(),
                )
                .unwrap();
            let decoded_schema = decoded.schema.clone();
            let decoded_batches = decoded.collect_batches().unwrap();

            assert_eq!(decoded_schema, schema);
            let combined = arrow::compute::concat_batches(&schema, &decoded_batches).unwrap();
            let expected = arrow::compute::concat_batches(&schema, &batches).unwrap();
            assert_eq!(combined, expected);
        }
    }

    #[test]
    fn arrow_reader_does_not_eagerly_consume_complete_input() {
        let (schema, fixture_batches) = fixture();
        let batches = (0..128)
            .flat_map(|_| fixture_batches.iter().cloned())
            .collect::<Vec<_>>();
        let codec = DEFAULT_REGISTRY.get(DataFormat::Arrow).unwrap();
        let encoded = codec.encode(schema, &batches).unwrap();
        let encoded_len = encoded.len();
        let (reader, bytes_read) = CountingReader::new(encoded);
        let mut decoded = codec
            .decode_reader(
                Box::new(reader),
                None,
                StreamOptions::default(),
                CancellationToken::new(),
            )
            .unwrap();

        assert!(decoded.next().unwrap().is_ok());
        assert!(bytes_read.load(Ordering::Relaxed) < encoded_len);
    }

    #[test]
    fn resumable_writers_encode_batches_incrementally() {
        let (schema, batches) = fixture();

        for format in [
            DataFormat::Arrow,
            DataFormat::Parquet,
            DataFormat::Csv,
            DataFormat::JsonLines,
            DataFormat::Avro,
        ] {
            let codec = DEFAULT_REGISTRY.get(&format).unwrap();
            let mut sink = SharedSink::default();
            let observed = sink.clone();
            let mut writer = codec.start_writer(schema.clone(), &mut sink).unwrap();
            let header_len = observed.len();
            writer.write_batch(&batches[0]).unwrap();
            let first_len = observed.len();
            writer.write_batch(&batches[1]).unwrap();
            let second_len = observed.len();
            writer.finish().unwrap();

            match format {
                DataFormat::Named(_) => unreachable!(),
                DataFormat::Arrow | DataFormat::Csv | DataFormat::JsonLines | DataFormat::Avro => {
                    assert!(first_len > header_len);
                    assert!(second_len > first_len);
                }
                DataFormat::Parquet => {
                    assert_eq!(first_len, header_len);
                    assert_eq!(second_len, first_len);
                }
            }
            match format {
                DataFormat::Named(_) => unreachable!(),
                DataFormat::Arrow | DataFormat::Parquet => {
                    assert!(observed.len() > second_len);
                }
                DataFormat::Csv | DataFormat::JsonLines | DataFormat::Avro => {
                    assert_eq!(observed.len(), second_len);
                }
            }
            let encoded = observed.bytes();
            let decode_schema = match format {
                DataFormat::Csv | DataFormat::JsonLines => Some(schema.clone()),
                _ => None,
            };
            let decoded = codec.decode(&encoded, decode_schema).unwrap();
            let combined = arrow::compute::concat_batches(&schema, &decoded.batches).unwrap();
            let expected = arrow::compute::concat_batches(&schema, &batches).unwrap();
            assert_eq!(combined, expected);
        }
    }

    #[test]
    fn resumable_writers_reject_mismatched_batches() {
        let (schema, _) = fixture();
        let mismatched = RecordBatch::new_empty(Arc::new(Schema::empty()));

        for format in [
            DataFormat::Arrow,
            DataFormat::Parquet,
            DataFormat::Csv,
            DataFormat::JsonLines,
            DataFormat::Avro,
        ] {
            let codec = DEFAULT_REGISTRY.get(&format).unwrap();
            let mut encoded = Vec::new();
            let mut writer = codec.start_writer(schema.clone(), &mut encoded).unwrap();
            let error = writer.write_batch(&mismatched).unwrap_err().to_string();

            assert!(error.contains("input schema"));
        }
    }

    #[test]
    fn owned_writers_can_outlive_the_sink_binding() {
        let (schema, batches) = fixture();

        for format in [
            DataFormat::Arrow,
            DataFormat::Parquet,
            DataFormat::Csv,
            DataFormat::JsonLines,
            DataFormat::Avro,
        ] {
            let codec = DEFAULT_REGISTRY.get(&format).unwrap();
            let sink = SharedSink::default();
            let observed = sink.clone();
            let mut writer = codec
                .start_owned_writer(schema.clone(), Box::new(sink))
                .unwrap();
            for batch in &batches {
                writer.write_batch(batch).unwrap();
            }
            writer.finish().unwrap();

            let decode_schema = match format {
                DataFormat::Csv | DataFormat::JsonLines => Some(schema.clone()),
                _ => None,
            };
            let decoded = codec.decode(&observed.bytes(), decode_schema).unwrap();
            let combined = arrow::compute::concat_batches(&schema, &decoded.batches).unwrap();
            let expected = arrow::compute::concat_batches(&schema, &batches).unwrap();
            assert_eq!(combined, expected);
        }
    }

    #[test]
    fn column_selection_preserves_order_duplicates_and_empty_rows() {
        let (schema, batches) = fixture();
        for format in [
            DataFormat::Parquet,
            DataFormat::Arrow,
            DataFormat::Csv,
            DataFormat::JsonLines,
            DataFormat::Avro,
        ] {
            let codec = DEFAULT_REGISTRY.get(&format).unwrap();
            let encoded = codec.encode(schema.clone(), &batches).unwrap();
            for indices in [vec![1, 0, 1], vec![], vec![0]] {
                let columns: Vec<_> = indices
                    .iter()
                    .map(|&index| schema.field(index).name().clone())
                    .collect();
                let decoded = codec
                    .decode_reader_columns(
                        Box::new(Cursor::new(encoded.clone())),
                        Some(schema.clone()),
                        &columns,
                        StreamOptions {
                            batch_size: 1,
                            row_limit: Some(2),
                            byte_limit: None,
                        },
                        CancellationToken::new(),
                    )
                    .unwrap();
                assert_eq!(
                    decoded.schema.as_ref(),
                    &schema.project(&indices).unwrap(),
                    "{format:?}"
                );
                let projected = decoded.collect_batches().unwrap();
                assert_eq!(
                    projected.iter().map(RecordBatch::num_rows).sum::<usize>(),
                    2
                );
                assert_eq!(
                    projected[0],
                    batches[0].slice(0, 1).project(&indices).unwrap()
                );
            }
            assert!(codec
                .decode_reader_columns(
                    Box::new(Cursor::new(encoded)),
                    Some(schema.clone()),
                    &["missing".into()],
                    StreamOptions::default(),
                    CancellationToken::new()
                )
                .is_err());
        }
    }

    #[test]
    fn parquet_projection_skips_unselected_column_bytes() {
        let schema = Arc::new(Schema::new_with_metadata(
            vec![
                Field::new("id", DataType::Int64, false),
                Field::new("payload", DataType::Utf8, false),
            ],
            HashMap::from([("source".into(), "projection-test".into())]),
        ));
        let payload: Vec<_> = (0..5000)
            .map(|index| format!("{index:08}-{}", "x".repeat(200)))
            .collect();
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from_iter_values(0..5000)),
                Arc::new(StringArray::from(payload)),
            ],
        )
        .unwrap();
        let encoded = ParquetCodec.encode(schema.clone(), &[batch]).unwrap();
        let (reader, all_bytes) = CountingReader::new(encoded.clone());
        ParquetCodec
            .decode_reader(
                Box::new(reader),
                None,
                StreamOptions::default(),
                CancellationToken::new(),
            )
            .unwrap()
            .collect_batches()
            .unwrap();
        let (reader, selected_bytes) = CountingReader::new(encoded);
        let stream = ParquetCodec
            .decode_reader_columns(
                Box::new(reader),
                None,
                &["id".into()],
                StreamOptions::default(),
                CancellationToken::new(),
            )
            .unwrap();
        assert_eq!(stream.schema.metadata(), schema.metadata());
        assert_eq!(
            stream
                .collect_batches()
                .unwrap()
                .iter()
                .map(RecordBatch::num_rows)
                .sum::<usize>(),
            5000
        );
        assert!(selected_bytes.load(Ordering::Relaxed) < all_bytes.load(Ordering::Relaxed) / 2);
    }

    #[test]
    fn column_selection_applies_byte_limit_after_projection_and_cancels() {
        let (schema, batches) = fixture();
        for format in [DataFormat::Arrow, DataFormat::Parquet] {
            let codec = DEFAULT_REGISTRY.get(&format).unwrap();
            let encoded = codec.encode(schema.clone(), &batches).unwrap();
            let options = StreamOptions {
                byte_limit: Some(0),
                ..Default::default()
            };
            let stream = codec
                .decode_reader_columns(
                    Box::new(Cursor::new(encoded.clone())),
                    None,
                    &[],
                    options,
                    CancellationToken::new(),
                )
                .unwrap();
            assert_eq!(
                stream
                    .collect_batches()
                    .unwrap()
                    .iter()
                    .map(RecordBatch::num_rows)
                    .sum::<usize>(),
                3
            );
            let cancellation = CancellationToken::new();
            let mut stream = codec
                .decode_reader_columns(
                    Box::new(Cursor::new(encoded)),
                    None,
                    &["id".into()],
                    StreamOptions::default(),
                    cancellation.clone(),
                )
                .unwrap();
            cancellation.cancel();
            assert!(matches!(
                stream.next(),
                Some(Err(InterchangeError::StreamCancelled))
            ));
        }
    }

    #[test]
    fn parquet_round_trip_preserves_schema_and_rows() {
        let (schema, batches) = fixture();
        let codec = DEFAULT_REGISTRY.get(DataFormat::Parquet).unwrap();

        let encoded = codec.encode(schema.clone(), &batches).unwrap();
        let decoded = codec.decode(&encoded, None).unwrap();

        assert_eq!(decoded.schema, schema);
        assert_eq!(
            decoded
                .batches
                .iter()
                .map(RecordBatch::num_rows)
                .sum::<usize>(),
            3
        );
        let combined = arrow::compute::concat_batches(&schema, &decoded.batches).unwrap();
        let expected = arrow::compute::concat_batches(&schema, &batches).unwrap();
        assert_eq!(combined, expected);
    }

    #[test]
    fn parquet_preserves_empty_file_schema() {
        let (schema, _) = fixture();
        let codec = DEFAULT_REGISTRY.get(DataFormat::Parquet).unwrap();

        let encoded = codec.encode(schema.clone(), &[]).unwrap();
        let decoded = codec.decode(&encoded, None).unwrap();

        assert_eq!(decoded.schema, schema);
        assert!(decoded.batches.is_empty());
    }

    #[test]
    fn csv_round_trip_preserves_schema_and_rows() {
        let (schema, batches) = fixture();
        let codec = DEFAULT_REGISTRY.get(DataFormat::Csv).unwrap();

        let encoded = codec.encode(schema.clone(), &batches).unwrap();
        let decoded = codec.decode(&encoded, Some(schema.clone())).unwrap();

        assert!(encoded.starts_with(b"id,name\n"));
        assert_eq!(decoded.schema, schema);
        let combined = arrow::compute::concat_batches(&schema, &decoded.batches).unwrap();
        let expected = arrow::compute::concat_batches(&schema, &batches).unwrap();
        assert_eq!(combined, expected);
    }

    #[test]
    fn jsonl_round_trip_preserves_schema_and_rows() {
        let (schema, batches) = fixture();
        let codec = DEFAULT_REGISTRY.get(DataFormat::JsonLines).unwrap();

        let encoded = codec.encode(schema.clone(), &batches).unwrap();
        let decoded = codec.decode(&encoded, Some(schema.clone())).unwrap();

        assert!(encoded.starts_with(b"{\"id\":1,\"name\":\"ada\"}\n"));
        assert_eq!(decoded.schema, schema);
        let combined = arrow::compute::concat_batches(&schema, &decoded.batches).unwrap();
        let expected = arrow::compute::concat_batches(&schema, &batches).unwrap();
        assert_eq!(combined, expected);
    }

    #[test]
    fn text_decoding_requires_schema() {
        for format in [DataFormat::Csv, DataFormat::JsonLines] {
            let codec = DEFAULT_REGISTRY.get(&format).unwrap();
            let error = codec.decode(b"", None).err().unwrap().to_string();

            assert!(error.contains("requires an Arrow schema"));
        }
    }

    #[test]
    fn text_codecs_infer_schemas_from_truncated_samples() {
        let csv = DEFAULT_REGISTRY.get(DataFormat::Csv).unwrap();
        let sample = b"id,score,name\n1,1.5,ada\n2,2.5,grace\n3,x";
        let schema = csv.infer_schema(sample, None, true).unwrap();
        assert_eq!(
            schema
                .fields()
                .iter()
                .map(|field| field.data_type().clone())
                .collect::<Vec<_>>(),
            [DataType::Int64, DataType::Float64, DataType::Utf8]
        );
        let untruncated = csv.infer_schema(b"id,score\n1,x", None, false).unwrap();
        assert_eq!(untruncated.field(1).data_type(), &DataType::Utf8);
        let limited = csv.infer_schema(b"a\n1\nx\n", Some(1), false).unwrap();
        assert_eq!(limited.field(0).data_type(), &DataType::Int64);
        let decoded = csv.decode(&sample[..36], Some(schema)).unwrap();
        assert_eq!(decoded.batches[0].num_rows(), 2);

        let jsonl = DEFAULT_REGISTRY.get(DataFormat::JsonLines).unwrap();
        let schema = jsonl
            .infer_schema(
                b"{\"id\": 1, \"tags\": [\"a\"]}\n{\"id\": 2, \"na",
                None,
                true,
            )
            .unwrap();
        assert_eq!(schema.field(0).data_type(), &DataType::Int64);
        assert!(matches!(schema.field(1).data_type(), DataType::List(_)));
        assert_eq!(
            jsonl
                .infer_schema(b"{\"id\": 1}", None, true)
                .unwrap()
                .fields()
                .len(),
            0
        );
        let ordered = jsonl
            .infer_schema(
                b"{\"z\": 1}\n{\"a\": 2, \"z\": 3}\n{\"m\": 4}\n",
                Some(2),
                false,
            )
            .unwrap();
        assert_eq!(
            ordered
                .fields()
                .iter()
                .map(|field| field.name().as_str())
                .collect::<Vec<_>>(),
            ["z", "a"]
        );
        assert!(jsonl.infer_schema(b"[1]\n", None, false).is_err());

        let error = DEFAULT_REGISTRY
            .get(DataFormat::Parquet)
            .unwrap()
            .infer_schema(b"", None, false)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "schema inference is not supported for parquet"
        );
    }
    #[test]
    fn row_selection_matches_slicing_across_codecs() {
        let (schema, batches) = fixture();
        let all = arrow::compute::concat_batches(&schema, &batches).unwrap();
        for format in [
            DataFormat::Parquet,
            DataFormat::Arrow,
            DataFormat::Csv,
            DataFormat::JsonLines,
            DataFormat::Avro,
        ] {
            let codec = DEFAULT_REGISTRY.get(&format).unwrap();
            let encoded = codec.encode(schema.clone(), &batches).unwrap();
            for offset in [0, 1, 2, 3, 4, usize::MAX] {
                for limit in [None, Some(0), Some(1), Some(2), Some(usize::MAX)] {
                    for columns in [
                        None,
                        Some(vec![]),
                        Some(vec!["name".into(), "id".into(), "name".into()]),
                    ] {
                        let stream = codec
                            .decode_reader_selected(
                                Box::new(Cursor::new(encoded.clone())),
                                Some(schema.clone()),
                                &ScanSelection {
                                    columns: columns.clone(),
                                    row_offset: offset,
                                },
                                StreamOptions {
                                    batch_size: 1,
                                    row_limit: limit,
                                    byte_limit: None,
                                },
                                CancellationToken::new(),
                            )
                            .unwrap();
                        let output_schema = stream.schema.clone();
                        let actual = stream.collect_batches().unwrap();
                        assert!(actual.iter().all(|batch| batch.num_rows() <= 1));
                        let actual =
                            arrow::compute::concat_batches(&output_schema, &actual).unwrap();
                        let start = offset.min(all.num_rows());
                        let length = limit.unwrap_or(usize::MAX).min(all.num_rows() - start);
                        let mut expected = all.slice(start, length);
                        if let Some(columns) = columns {
                            let indices = columns
                                .iter()
                                .map(|name| schema.index_of(name).unwrap())
                                .collect::<Vec<_>>();
                            expected = expected.project(&indices).unwrap();
                        }
                        assert_eq!(
                            actual, expected,
                            "{format:?}, offset={offset}, limit={limit:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn parquet_row_selection_reads_only_overlapping_groups_and_columns() {
        let schema = Arc::new(Schema::new_with_metadata(
            vec![
                Field::new("id", DataType::Int64, false),
                Field::new("name", DataType::Utf8, false),
            ],
            HashMap::from([("source".into(), "row-selection".into())]),
        ));
        let batches = (0..4)
            .map(|group| {
                RecordBatch::try_new(
                    schema.clone(),
                    vec![
                        Arc::new(Int64Array::from_iter_values(group * 100..(group + 1) * 100)),
                        Arc::new(StringArray::from_iter_values(
                            (0..100).map(|row| format!("group-{group}-row-{row}")),
                        )),
                    ],
                )
                .unwrap()
            })
            .collect::<Vec<_>>();
        let encoded = ParquetCodec.encode(schema.clone(), &batches).unwrap();
        let metadata = ParquetRecordBatchReaderBuilder::try_new(Bytes::from(encoded.clone()))
            .unwrap()
            .metadata()
            .clone();
        assert_eq!(metadata.num_row_groups(), 4);
        let all = arrow::compute::concat_batches(&schema, &batches).unwrap();
        // Include a cross-group slice, group boundaries, empty selections and overflow-sized bounds.
        for (offset, limit) in [
            (0, Some(3)),
            (100, Some(100)),
            (190, Some(20)),
            (395, None),
            (0, Some(0)),
            (400, None),
            (usize::MAX, Some(usize::MAX)),
        ] {
            let (reader, bytes_read) = CountingReader::new(encoded.clone());
            let ranges = reader.ranges.clone();
            let stream = ParquetCodec
                .decode_reader_selected(
                    Box::new(reader),
                    None,
                    &ScanSelection {
                        columns: Some(vec!["id".into()]),
                        row_offset: offset,
                    },
                    StreamOptions {
                        row_limit: limit,
                        batch_size: 7,
                        byte_limit: None,
                    },
                    CancellationToken::new(),
                )
                .unwrap();
            assert_eq!(stream.schema.metadata(), schema.metadata());
            let output_schema = stream.schema.clone();
            let actual =
                arrow::compute::concat_batches(&output_schema, &stream.collect_batches().unwrap())
                    .unwrap();
            let start = offset.min(400);
            let length = limit.unwrap_or(usize::MAX).min(400 - start);
            assert_eq!(actual, all.slice(start, length).project(&[0]).unwrap());
            for (index, group) in metadata.row_groups().iter().enumerate() {
                let selected =
                    length > 0 && index * 100 < start + length && (index + 1) * 100 > start;
                for (column_index, column) in group.columns().iter().enumerate() {
                    if selected && column_index == 0 {
                        continue;
                    }
                    let (start, length) = column.byte_range();
                    assert!(ranges.lock().unwrap().iter().all(|read| read.end <= start || read.start >= start + length),
                        "read excluded group {index}, column {column_index}, offset={offset}, limit={limit:?}");
                }
            }
            assert!(bytes_read.load(Ordering::Relaxed) < encoded.len());
        }
        // Existing unselected and column-only entry points also push row limits down.
        for columns in [false, true] {
            let (reader, _) = CountingReader::new(encoded.clone());
            let ranges = reader.ranges.clone();
            let options = StreamOptions {
                row_limit: Some(1),
                ..Default::default()
            };
            let stream = if columns {
                ParquetCodec.decode_reader_columns(
                    Box::new(reader),
                    None,
                    &["id".into()],
                    options,
                    CancellationToken::new(),
                )
            } else {
                ParquetCodec.decode_reader(
                    Box::new(reader),
                    None,
                    options,
                    CancellationToken::new(),
                )
            }
            .unwrap();
            assert_eq!(
                stream
                    .collect_batches()
                    .unwrap()
                    .iter()
                    .map(RecordBatch::num_rows)
                    .sum::<usize>(),
                1
            );
            for group in &metadata.row_groups()[1..] {
                for column in group.columns() {
                    let (start, length) = column.byte_range();
                    assert!(ranges
                        .lock()
                        .unwrap()
                        .iter()
                        .all(|read| read.end <= start || read.start >= start + length));
                }
            }
        }
    }

    #[test]
    fn row_selection_applies_byte_limits_after_skipping_and_observes_cancellation() {
        let (schema, batches) = fixture();
        for format in [DataFormat::Parquet, DataFormat::Arrow] {
            let codec = DEFAULT_REGISTRY.get(&format).unwrap();
            let encoded = codec.encode(schema.clone(), &batches).unwrap();
            let selection = ScanSelection {
                columns: Some(vec![]),
                row_offset: 1,
            };
            let options = StreamOptions {
                batch_size: 1,
                row_limit: Some(1),
                byte_limit: Some(0),
            };
            let stream = codec
                .decode_reader_selected(
                    Box::new(Cursor::new(encoded.clone())),
                    None,
                    &selection,
                    options,
                    CancellationToken::new(),
                )
                .unwrap();
            assert_eq!(stream.collect_batches().unwrap()[0].num_rows(), 1);
            let mut stream = codec
                .decode_reader_selected(
                    Box::new(Cursor::new(encoded)),
                    None,
                    &selection,
                    options,
                    CancellationToken::new(),
                )
                .unwrap();
            stream.cancellation_token().cancel();
            assert!(matches!(
                stream.next(),
                Some(Err(InterchangeError::StreamCancelled))
            ));
            assert!(stream.next().is_none());
        }
    }
}
