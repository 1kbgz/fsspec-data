//! Sequential encoded uploads to typed data writers.
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex};

use arrow::datatypes::SchemaRef;
use fsspec_rs::{FileInfo, FsError, FsFile, FsResult};
use sha2::{Digest, Sha256};
use tempfile::SpooledTempFile;

use crate::{
    plan_schema, sink::RecoveryAction, CancellationToken, DataFormat, DataWriter, DecodedStream,
    InterchangeError, Result, SchemaPolicy, StreamOptions, DEFAULT_REGISTRY,
};

/// Limits apply to encoded staging and decoded Arrow buffers, not codec allocations.
#[derive(Clone, Debug)]
pub struct TableWriteOptions {
    pub spool_max_size: usize,
    pub max_input_bytes: u64,
    pub max_batch_bytes: usize,
    pub batch_size: usize,
    /// A retry must reuse this pair, encoded bytes, format, and batch size.
    pub retry: Option<(u64, String)>,
}
impl Default for TableWriteOptions {
    fn default() -> Self {
        Self {
            spool_max_size: 8 * 1024 * 1024,
            max_input_bytes: 64 * 1024 * 1024,
            max_batch_bytes: 8 * 1024 * 1024,
            batch_size: 1024,
            retry: None,
        }
    }
}
impl TableWriteOptions {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.spool_max_size == 0
            || self.max_input_bytes == 0
            || self.max_batch_bytes == 0
            || self.batch_size == 0
            || self.retry.as_ref().is_some_and(|(_, key)| key.is_empty())
        {
            return Err(invalid(
                "write limits and batch size must be positive; retry keys must be nonempty",
            ));
        }
        Ok(())
    }
}

#[derive(Clone)]
struct Spool(Arc<Mutex<SpooledTempFile>>);
impl Read for Spool {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.0.lock().unwrap().read(out)
    }
}
impl Seek for Spool {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.0.lock().unwrap().seek(pos)
    }
}

#[derive(PartialEq)]
enum State {
    Buffering,
    Published,
    Uncertain,
    Aborted,
}

/// Commit publishes once; flush only stages bytes. Drop aborts unpublished input.
/// Retain this typed handle to inspect receipts/tokens and resolve uncertain commits.
pub struct EncodedTableFile<W: DataWriter> {
    writer: W,
    format: DataFormat,
    codec: Arc<dyn crate::Codec>,
    options: TableWriteOptions,
    spool: Spool,
    size: u64,
    digest: Sha256,
    position: u64,
    key: String,
    state: State,
    receipt: Option<W::PublicationReceipt>,
}
impl<W: DataWriter> EncodedTableFile<W> {
    /// The caller selects Append/Replace when opening `writer`. Explicit retry pairs
    /// are for append; replacement recovery uses the original writer and token.
    pub fn new(mut writer: W, format: DataFormat, options: TableWriteOptions) -> Result<Self> {
        if let Err(error) = options.validate() {
            let _ = writer.abort();
            return Err(error);
        }
        if writer.progress_unit() != "rows" {
            let _ = writer.abort();
            return Err(invalid("encoded table writes require row-based progress"));
        }
        let codec = match DEFAULT_REGISTRY.get(&format) {
            Ok(codec) if codec.capabilities().decode => codec,
            result => {
                let _ = writer.abort();
                return Err(result
                    .err()
                    .unwrap_or_else(|| invalid("codec does not decode")));
            }
        };
        let (position, key) = options
            .retry
            .clone()
            .unwrap_or_else(|| (writer.position(), uuid::Uuid::new_v4().simple().to_string()));
        Ok(Self {
            writer,
            format,
            codec,
            spool: Spool(Arc::new(Mutex::new(SpooledTempFile::new(
                options.spool_max_size,
            )))),
            options,
            size: 0,
            digest: Sha256::new(),
            position,
            key,
            state: State::Buffering,
            receipt: None,
        })
    }
    pub fn recovery_token(&self) -> W::RecoveryToken {
        self.writer.recovery_token()
    }
    pub fn receipt(&self) -> Option<&W::PublicationReceipt> {
        self.receipt.as_ref()
    }
    pub fn resolve(&mut self, action: RecoveryAction) -> Result<&W::PublicationReceipt> {
        if self.state != State::Uncertain {
            return Err(invalid("no unresolved publication"));
        }
        let receipt = self.writer.resolve(action)?;
        self.published(receipt)
    }
    pub fn publish(&mut self) -> Result<&W::PublicationReceipt> {
        if self.state == State::Published {
            return Ok(self.receipt.as_ref().unwrap());
        }
        if self.state != State::Buffering {
            return Err(invalid("file is closed or publication needs resolve"));
        }
        if let Err(error) = self.decode() {
            let _ = self.abort();
            return Err(error);
        }
        self.state = State::Uncertain;
        self.spool = Spool(Arc::new(Mutex::new(SpooledTempFile::new(
            self.options.spool_max_size,
        ))));
        let receipt = self.writer.commit()?;
        self.published(receipt)
    }
    fn published(&mut self, receipt: W::PublicationReceipt) -> Result<&W::PublicationReceipt> {
        self.receipt = Some(receipt);
        self.state = State::Published;
        self.writer.close()?;
        Ok(self.receipt.as_ref().unwrap())
    }
    pub fn abort(&mut self) -> Result<()> {
        if self.state == State::Uncertain {
            return Err(invalid(
                "resolve the uncertain publication before discarding",
            ));
        }
        if self.state == State::Buffering {
            self.state = State::Aborted;
            self.spool = Spool(Arc::new(Mutex::new(SpooledTempFile::new(
                self.options.spool_max_size,
            ))));
            self.writer.abort()?;
        }
        Ok(())
    }
    fn decode(&mut self) -> Result<()> {
        self.spool.rewind()?;
        let schema = self.writer.schema();
        if self.codec.encoding().format == "csv" && self.codec.is_builtin() {
            let options = self.codec.options();
            let reader: Box<dyn Read> = if options
                .get("compression")
                .and_then(serde_json::Value::as_str)
                == Some("gzip")
            {
                Box::new(flate2::read::MultiGzDecoder::new(self.spool.clone()))
            } else {
                Box::new(self.spool.clone())
            };
            let delimiter = options
                .get("delimiter")
                .and_then(serde_json::Value::as_str)
                .map_or(b',', |s| s.as_bytes()[0]);
            let mut csv = csv::ReaderBuilder::new()
                .delimiter(delimiter)
                .from_reader(reader);
            let header = csv.headers().map_err(io::Error::other)?;
            if header
                .iter()
                .ne(schema.fields().iter().map(|f| f.name().as_str()))
            {
                return Err(invalid(
                    "CSV header must match destination field names and order",
                ));
            }
            drop(csv);
            self.spool.rewind()?;
        }
        let options = StreamOptions {
            batch_size: self.options.batch_size,
            ..Default::default()
        };
        let stream = if self.codec.encoding().format == "jsonl" && self.codec.is_builtin() {
            strict_json(self.spool.clone(), schema.clone(), options)?
        } else {
            self.codec.decode_reader(
                Box::new(self.spool.clone()),
                Some(schema.clone()),
                options,
                CancellationToken::new(),
            )?
        };
        let plan = plan_schema(stream.schema.clone(), schema, SchemaPolicy::Exact)?;
        let encoding = self.codec.encoding();
        let configuration =
            if encoding.options.is_empty() && encoding.format == self.format.as_str() {
                String::new()
            } else {
                format!("\0{}", serde_json::to_string(&encoding)?)
            };
        let identity = format!(
            "{:x}",
            Sha256::digest(
                format!(
                    "{}\0{}\0{}{}\0{:x}",
                    self.key,
                    self.format.as_str(),
                    self.options.batch_size,
                    configuration,
                    self.digest.clone().finalize()
                )
                .as_bytes()
            )
        );
        let mut position = self.position;
        for (index, batch) in stream.enumerate() {
            let batch = batch?;
            if batch.get_array_memory_size() > self.options.max_batch_bytes {
                return Err(invalid("decoded batch exceeds max_batch_bytes"));
            }
            let batch = plan.apply_batch(&batch)?;
            self.writer
                .write_batch(position, &format!("view:{identity}:{index}"), &batch)?;
            position = position
                .checked_add(batch.num_rows() as u64)
                .ok_or_else(|| invalid("row position overflow"))?;
        }
        if self.codec.encoding().format == "arrow"
            && self.codec.is_builtin()
            && self.spool.stream_position()? != self.size
        {
            return Err(invalid("trailing bytes after the Arrow IPC stream"));
        }
        if position == self.position && position != self.writer.position() {
            return Err(invalid(
                "empty input expected_position does not match writer position",
            ));
        }
        Ok(())
    }
}
fn strict_json(reader: Spool, schema: SchemaRef, options: StreamOptions) -> Result<DecodedStream> {
    let reader = arrow::json::ReaderBuilder::new(schema.clone())
        .with_batch_size(options.batch_size)
        .with_strict_mode(true)
        .build(BufReader::new(reader))?;
    DecodedStream::new(
        schema,
        Box::new(reader.map(|b| b.map_err(Into::into))),
        options,
        CancellationToken::new(),
    )
}
impl<W: DataWriter> Drop for EncodedTableFile<W> {
    fn drop(&mut self) {
        if self.state == State::Buffering {
            let _ = self.writer.abort();
        }
    }
}
impl<W: DataWriter> Write for EncodedTableFile<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.state != State::Buffering {
            return Err(io::Error::other("table file is closed"));
        }
        let result = (|| {
            let size = self
                .size
                .checked_add(bytes.len() as u64)
                .filter(|n| *n <= self.options.max_input_bytes)
                .ok_or_else(|| io::Error::other("encoded input exceeds max_input_bytes"))?;
            let mut spool = self.spool.0.lock().unwrap();
            if size > self.options.spool_max_size as u64 {
                spool.roll()?;
            }
            let written = spool.write(bytes)?;
            self.digest.update(&bytes[..written]);
            self.size += written as u64;
            Ok(written)
        })();
        if result.is_err() {
            let _ = self.abort();
        }
        result
    }
    fn flush(&mut self) -> io::Result<()> {
        if self.state == State::Buffering {
            self.spool.0.lock().unwrap().flush()?;
        }
        Ok(())
    }
}
impl<W: DataWriter> Read for EncodedTableFile<W> {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "write-only table file",
        ))
    }
}
impl<W: DataWriter> Seek for EncodedTableFile<W> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match pos {
            SeekFrom::Start(n) if n == self.size => Ok(n),
            SeekFrom::Current(0) | SeekFrom::End(0) => Ok(self.size),
            _ => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "encoded table writes are sequential",
            )),
        }
    }
}
impl<W: DataWriter> FsFile for EncodedTableFile<W>
where
    W::PublicationReceipt: Send,
{
    fn info(&self) -> FsResult<FileInfo> {
        Ok(FileInfo::file("", self.size))
    }
    fn size(&self) -> FsResult<Option<u64>> {
        Ok(Some(self.size))
    }
    fn commit(&mut self) -> FsResult<()> {
        self.publish().map(|_| ()).map_err(fs_error)
    }
    fn discard(&mut self) -> FsResult<()> {
        self.abort().map_err(fs_error)
    }
}
pub(crate) fn invalid(message: &str) -> InterchangeError {
    FsError::InvalidArgument(message.into()).into()
}
pub(crate) fn fs_error(error: InterchangeError) -> FsError {
    match error {
        InterchangeError::FileSystem(e) => e,
        error => FsError::IoError(io::Error::other(error)),
    }
}
