use super::{dispatch::Object, *};
use crate::{CancellationToken, DecodedStream, FilterExpr, StreamOptions};
use arrow::array::RecordBatchReader;
use arrow::ffi_stream::RecordBatchStreamReader;
use serde::{Deserialize, Serialize};

/// Optional source-factory metadata, independent of the handle's ABI version.
#[derive(Deserialize, Serialize)]
pub(super) struct Capabilities {
    pub version: u32,
    #[serde(default)]
    pub literal_types: Vec<String>,
}

impl Capabilities {
    pub fn parse(value: Value) -> Result<Option<Self>> {
        if value.is_null() {
            return Ok(None);
        }
        let version = value
            .get("version")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid("invalid scan_request capability version"))?;
        if version != 1 {
            return Ok(None);
        }
        Ok(Some(serde_json::from_value(value)?))
    }

    pub fn accepts(&self, filter: &FilterExpr) -> bool {
        let literal = |value: &Value| {
            !value.is_object()
                || value
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| {
                        self.literal_types.iter().any(|supported| supported == kind)
                    })
        };
        match filter {
            FilterExpr::Compare { value, .. } => literal(value),
            FilterExpr::In { values, .. } => values.iter().all(literal),
            FilterExpr::And { filters } | FilterExpr::Or { filters } => {
                filters.iter().all(|filter| self.accepts(filter))
            }
            FilterExpr::IsNull { .. } | FilterExpr::IsNotNull { .. } => true,
        }
    }
}

pub(super) fn source_response(
    source: Arc<dyn crate::DataSource>,
    path: String,
) -> Result<Response> {
    super::dispatch::object_response(
        Object::Source(source),
        json!({"path":path,"async_scan":1,"array":1,"async_array":1,"watch":1,"async_watch":1,"scan_request":Capabilities {
            version: 1,
            literal_types: vec!["date".into(), "timestamp".into(), "decimal".into()],
        }}),
    )
}

pub(super) fn stream(
    response: Response,
    options: StreamOptions,
    cancellation: CancellationToken,
) -> Result<DecodedStream> {
    if cancellation.is_cancelled() {
        return Err(crate::InterchangeError::StreamCancelled);
    }
    let reader = RecordBatchStreamReader::try_new(response.stream)?;
    DecodedStream::new(
        reader.schema(),
        Box::new(reader.map(|batch| batch.map_err(Into::into))),
        options,
        cancellation,
    )
}
