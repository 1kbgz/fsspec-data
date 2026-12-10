use std::ops::Range;
use std::sync::Arc;

use bytes::Bytes;
use fsspec_rs::ByteRange;
use futures::future::BoxFuture;
use futures::{FutureExt, StreamExt};
use parquet::arrow::arrow_reader::ArrowReaderOptions;
use parquet::arrow::async_reader::{
    AsyncFileReader, MetadataSuffixFetch, ParquetRecordBatchStreamBuilder,
};
use parquet::errors::ParquetError;
use parquet::file::metadata::{ParquetMetaData, ParquetMetaDataReader};

use crate::{
    CancellationToken, DecodedStream, InterchangeError, ParquetCodec, Result, ScanSelection,
    StreamOptions,
};

struct RangeReader<F> {
    fetch: F,
    cancellation: CancellationToken,
}

impl<F> RangeReader<F>
where
    F: FnMut(&[ByteRange]) -> Result<Vec<Vec<u8>>> + Send,
{
    fn fetch(&mut self, ranges: &[ByteRange]) -> parquet::errors::Result<Vec<Bytes>> {
        if self.cancellation.is_cancelled() {
            return Err(ParquetError::External(Box::new(
                InterchangeError::StreamCancelled,
            )));
        }
        let data = (self.fetch)(ranges).map_err(|error| ParquetError::External(Box::new(error)))?;
        if data.len() != ranges.len() {
            return Err(ParquetError::General("range result count mismatch".into()));
        }
        Ok(data.into_iter().map(Bytes::from).collect())
    }
}

impl<F> AsyncFileReader for RangeReader<F>
where
    F: FnMut(&[ByteRange]) -> Result<Vec<Vec<u8>>> + Send,
{
    fn get_bytes(&mut self, range: Range<u64>) -> BoxFuture<'_, parquet::errors::Result<Bytes>> {
        async move { Ok(self.get_byte_ranges(vec![range]).await?.remove(0)) }.boxed()
    }

    fn get_byte_ranges(
        &mut self,
        ranges: Vec<Range<u64>>,
    ) -> BoxFuture<'_, parquet::errors::Result<Vec<Bytes>>> {
        async move {
            let bounds = ranges
                .iter()
                .map(|range| {
                    Ok(ByteRange {
                        start: Some(i64::try_from(range.start).map_err(|_| {
                            ParquetError::General("range offset exceeds i64".into())
                        })?),
                        end: Some(i64::try_from(range.end).map_err(|_| {
                            ParquetError::General("range offset exceeds i64".into())
                        })?),
                    })
                })
                .collect::<parquet::errors::Result<Vec<_>>>()?;
            let data = self.fetch(&bounds)?;
            if ranges
                .iter()
                .zip(&data)
                .any(|(range, bytes)| range.end - range.start != bytes.len() as u64)
            {
                return Err(ParquetError::General(
                    "range response length mismatch".into(),
                ));
            }
            Ok(data)
        }
        .boxed()
    }

    fn get_metadata<'a>(
        &'a mut self,
        options: Option<&'a ArrowReaderOptions>,
    ) -> BoxFuture<'a, parquet::errors::Result<Arc<ParquetMetaData>>> {
        async move {
            Ok(Arc::new(
                ParquetMetaDataReader::new()
                    .with_arrow_reader_options(options)
                    .load_via_suffix_and_finish(self)
                    .await?,
            ))
        }
        .boxed()
    }
}

impl<F> MetadataSuffixFetch for &mut RangeReader<F>
where
    F: FnMut(&[ByteRange]) -> Result<Vec<Vec<u8>>> + Send,
{
    fn fetch_suffix(&mut self, suffix: usize) -> BoxFuture<'_, parquet::errors::Result<Bytes>> {
        async move {
            let length = i64::try_from(suffix)
                .map_err(|_| ParquetError::General("footer length exceeds i64".into()))?;
            Ok(self
                .fetch(&[ByteRange {
                    start: Some(-length),
                    end: None,
                }])?
                .remove(0))
        }
        .boxed()
    }
}

pub(crate) fn interchange_error(error: ParquetError) -> InterchangeError {
    match error {
        ParquetError::External(source) => match source.downcast::<InterchangeError>() {
            Ok(error) => *error,
            Err(source) => ParquetError::External(source).into(),
        },
        error => error.into(),
    }
}

impl ParquetCodec {
    /// Read the exact file row count from the footer through the scan range callback.
    pub fn num_rows_from_ranges<F>(&self, fetch: F) -> Result<u64>
    where
        F: FnMut(&[ByteRange]) -> Result<Vec<Vec<u8>>> + Send,
    {
        let mut reader = RangeReader {
            fetch,
            cancellation: CancellationToken::new(),
        };
        let footer = reader
            .get_metadata(None)
            .now_or_never()
            .expect("synchronous range reads complete without yielding")
            .map_err(interchange_error)?;
        let count = footer.file_metadata().num_rows();
        let total = footer.row_groups().iter().try_fold(0u64, |acc, group| {
            acc.checked_add(u64::try_from(group.num_rows()).ok()?)
        });
        total
            .filter(|n| Some(*n) == u64::try_from(count).ok())
            .ok_or_else(|| {
                ParquetError::General("inconsistent Parquet footer row counts".into()).into()
            })
    }

    /// Decode selected Parquet ranges through a synchronous batch fetch callback.
    /// The callback must preserve range order and any object validator across calls.
    /// Footer requests use negative starts and unbounded ends. Data is fetched lazily
    /// one row group at a time; request concurrency belongs to the callback.
    pub fn decode_ranges<F>(
        &self,
        fetch: F,
        selection: &ScanSelection,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream>
    where
        F: FnMut(&[ByteRange]) -> Result<Vec<Vec<u8>>> + Send + Unpin + 'static,
    {
        self.decode_ranges_filtered(fetch, selection, options, cancellation, None)
    }

    /// Prune impossible row groups, then evaluate all remaining rows before limits.
    pub fn decode_ranges_request<F>(
        &self,
        fetch: F,
        request: &crate::ScanRequest,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream>
    where
        F: FnMut(&[ByteRange]) -> Result<Vec<Vec<u8>>> + Send + Unpin + 'static,
    {
        let output = crate::ScanRequest {
            filter: None,
            ..request.clone()
        };
        let stream = self.decode_ranges_filtered(
            fetch,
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

    fn decode_ranges_filtered<F>(
        &self,
        fetch: F,
        selection: &ScanSelection,
        options: StreamOptions,
        cancellation: CancellationToken,
        filter: Option<&crate::FilterExpr>,
    ) -> Result<DecodedStream>
    where
        F: FnMut(&[ByteRange]) -> Result<Vec<Vec<u8>>> + Send + Unpin + 'static,
    {
        if options.batch_size == 0 {
            return Err(InterchangeError::InvalidBatchSize);
        }
        let reader = RangeReader {
            fetch,
            cancellation: cancellation.clone(),
        };
        // Parquet only yields for reader I/O; our callbacks complete synchronously.
        let builder = ParquetRecordBatchStreamBuilder::new_with_options(
            reader,
            crate::parquet_filter::reader_options(filter),
        )
        .now_or_never()
        .expect("synchronous range reads complete without yielding")
        .map_err(interchange_error)?;
        let schema = builder.schema().clone();
        let builder = crate::codec::select_parquet_filtered(
            builder,
            selection,
            options,
            filter,
            cancellation.clone(),
        )?;
        let mut reader = builder.build().map_err(interchange_error)?;
        let schema = Arc::new(
            reader
                .schema()
                .as_ref()
                .clone()
                .with_metadata(schema.metadata().clone()),
        );
        let batch_schema = schema.clone();
        let batch_cancellation = cancellation.clone();
        let batches = std::iter::from_fn(move || {
            reader
                .next()
                .now_or_never()
                .expect("synchronous range reads complete without yielding")
                .map(|batch| {
                    if batch_cancellation.is_cancelled() {
                        return Err(InterchangeError::StreamCancelled);
                    }
                    Ok(batch
                        .map_err(interchange_error)?
                        .with_schema(batch_schema.clone())?)
                })
        });
        let stream = DecodedStream::new(
            schema,
            Box::new(batches),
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
}
