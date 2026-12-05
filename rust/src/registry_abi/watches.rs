use super::{
    dispatch::{object_response, Object},
    operation::*,
    *,
};
use crate::{source_watch::CancelRelay, *};
use arrow::{array::RecordBatchIterator, datatypes::Schema, ffi_stream::RecordBatchStreamReader};
use std::sync::Mutex;

pub(super) struct Reader {
    stream: Mutex<WatchStream>,
    cancellation: CancellationToken,
}
pub(super) fn open(source: &dyn DataSource, path: &str, args: &Value) -> Result<Response> {
    let request: WatchRequest = serde_json::from_value(args["request"].clone())?;
    request.validate()?;
    let cancellation = CancellationToken::new();
    let stream = source.watch(path, request, cancellation.clone())?;
    let schema = FFI_ArrowSchema::try_from(stream.schema.as_ref())?;
    let position = serde_json::to_value(stream.position())?;
    let mut response = object_response(
        Object::Watch(Box::new(Reader {
            cancellation,
            stream: Mutex::new(stream),
        })),
        position,
    )?;
    response.schema = schema;
    Ok(response)
}
pub(super) fn call(reader: &Reader, op: u32) -> Result<Response> {
    match op {
        WATCH_CANCEL => {
            reader.cancellation.cancel();
            Response::value(Value::Null)
        }
        WATCH_CLOSE => {
            reader.cancellation.cancel();
            reader.stream.lock().unwrap().close()?;
            Response::value(Value::Null)
        }
        WATCH_NEXT => {
            let mut stream = reader.stream.lock().unwrap();
            match stream.next().transpose()? {
                Some(item) => {
                    let mut response = Response::value(json!({"position":item.position}))?;
                    response.stream = FFI_ArrowArrayStream::new(Box::new(
                        RecordBatchIterator::new(vec![Ok(item.batch)], stream.schema.clone()),
                    ));
                    Ok(response)
                }
                None => Response::value(
                    json!({"end": stream.end_reason().ok_or_else(|| invalid("watch ended without reason"))?}),
                ),
            }
        }
        _ => Err(invalid("unknown watch operation")),
    }
}
struct ForeignReader {
    handle: Handle,
    _relay: Option<CancelRelay>,
    closed: bool,
}
impl WatchReader for ForeignReader {
    fn next(&mut self) -> Result<WatchEvent> {
        let response = self
            .handle
            .call(WATCH_NEXT, Value::Null, None, None, None)?;
        let payload = response.json()?;
        if let Some(end) = payload.get("end") {
            return Ok(WatchEvent::End(serde_json::from_value(end.clone())?));
        }
        let position = serde_json::from_value(payload["position"].clone())?;
        let mut stream = RecordBatchStreamReader::try_new(response.stream)?;
        let batch = stream
            .next()
            .ok_or_else(|| invalid("watch omitted batch"))??;
        if stream.next().is_some() {
            return Err(invalid("watch returned multiple batches"));
        }
        Ok(WatchEvent::Batch(SourceWatchBatch { batch, position }))
    }
    fn close(&mut self) -> Result<()> {
        if !self.closed {
            self.closed = true;
            self.handle.json(WATCH_CLOSE, Value::Null)?;
        }
        Ok(())
    }
}
impl Drop for ForeignReader {
    fn drop(&mut self) {
        let _ = self.close();
    }
}
pub(super) fn foreign(
    handle: &Handle,
    path: &str,
    request: WatchRequest,
    cancellation: CancellationToken,
) -> Result<WatchStream> {
    request.validate()?;
    let response = handle.call(
        WATCH,
        json!({"path":path,"request":request}),
        None,
        None,
        None,
    )?;
    response.handle.validate()?;
    let payload = response.json();
    let mut reader = ForeignReader {
        handle: response.handle,
        _relay: None,
        closed: false,
    };
    let position = serde_json::from_value(payload?)?;
    let schema = Arc::new(Schema::try_from(&response.schema)?);
    let remote = unsafe { reader.handle.retain_foreign()? };
    reader._relay = Some(CancelRelay::new(cancellation.clone(), move || {
        let _ = remote.json(WATCH_CANCEL, Value::Null);
    })?);
    WatchStream::new(schema, Box::new(reader), position, request, cancellation)
}
