# How to write table files through a data view

Start with an existing table and a `DataViewFileSystem` whose source binds that table's sink,
as in [use a sink through a data view](how-to-bind-sinks.md). Include `replace` and `append`
in the binding's supported modes when the backend supports them. Include `csv` in the table
mapping to expose a CSV rendering:

```python
source = SinkDataSource(fs, {node.path: SinkBinding(sink, modes={"replace", "append"})})
view = DataViewFileSystem("main", source=source, mapping={"table": ["parquet", "csv"]})
```

To replace the table's rows, write a complete Parquet file through a direct binary handle.
Match the existing destination schema:

```python
import pyarrow as pa
import pyarrow.parquet as pq

replacement = pa.table({"id": [9]})
with view.open("orders.parquet", "wb") as file:
    pq.write_table(replacement, file)
receipt = file.receipt
```

A clean exit from the context publishes the replacement without marking the table complete. An exception in
this direct context discards unpublished input. When an exception should abort the write, use `view.open`
instead of the generic `fsspec.open` wrapper, because that wrapper closes files without
forwarding the exception. Avoid schema-converted views for writes.

To append CSV rows with a retry identity, supply the starting row position and a stable key:

```python
payload = b"id\n10\n11\n"
with view.open("orders.csv", "ab", expected_position=1, key="orders-upload-42") as file:
    file.write(payload)
```

If retrying this append after reopening, reuse the same bytes, key, starting position, format,
and view `batch_size`. Reusing a key with changed data fails with a conflict. For a new independent append,
use a new key and its expected position, or omit both to use the new writer's position and a
generated key. After successful publication, the view and source caches refresh automatically.

Set per-upload limits or backend writer options through `open`:

```python
with view.open("orders.parquet", "ab", max_input_bytes=32 * 1024 * 1024,
               max_batch_bytes=4 * 1024 * 1024) as file:
    pq.write_table(pa.table({"id": [12]}), file)
```

To handle a publication whose outcome is unknown, retain the file handle and save its backend
recovery token before closing. Resolve the same attempt before deciding whether to replay:

```python
file = view.open("orders.csv", "ab", key="orders-upload-43", expected_position=4)
try:
    file.write(b"id\n13\n")
    token = file.recovery_token  # Persist using the backend token's serialization API.
    file.close()
except OSError as error:
    if getattr(error, "kind", None) != "unknown_outcome":
        raise
    receipt = file.resolve()  # If still unresolved, retain the handle/token and retry recovery later.
```

The original error also exposes `write_handle` and `recovery_token` when publication fails.
After a process restart, use the backend's standalone recovery API with the saved token.
Recover replacement uploads through this token instead of opening another `wb` handle.
See [encoded table writes](api.md#encoded-table-writes) for supported modes, limits, and
cleanup errors after publication.

To write Arrow IPC streams, JSONL, or Avro object container files, expose those renderings and
encode the input with the matching codec. Keep the destination's existing schema:

```python
from fsspec_data import DEFAULT_REGISTRY

view = DataViewFileSystem("main", source=source,
                          mapping={"table": ["parquet", "arrow", "jsonl", "avro"]})
for format, value in [("arrow", 14), ("jsonl", 15), ("avro", 16)]:
    batch = pa.record_batch({"id": [value]})
    payload = DEFAULT_REGISTRY.get(format).encode_batches([batch])
    with view.open(f"orders.{format}", "ab") as file:
        file.write(payload)
```

JSONL writes reject fields outside the destination schema, including nested fields. Remove
unwanted fields explicitly before encoding. Use `.jsonl` for newline-delimited records.
`.json` renderings contain arrays and are read-only. For append retries, keep the exact
encoded bytes instead of encoding them again, because container metadata, such as Avro sync markers,
can change between encodings and produce a different upload identity.

Kafka bindings must use the message-value schema. Kafka envelope columns
such as offset and timestamp are not sink fields. The current Kafka sink supports append
but not replacement.
