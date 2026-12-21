# Use a table sink through a data view

Use explicit sink bindings when your application already has a read source and a configured
writer destination. This example needs an fsspec-db build with `SQLiteTableSink` (added in
[fsspec-db#78](https://github.com/1kbgz/fsspec-db/pull/78)) and fsspec-data's source binding API.
Use a fresh `app.sqlite` database for the example.

Create a managed table through its sink. SQLite's table sink does not adopt arbitrary existing
SQL tables:

```python
import pyarrow as pa
from fsspec_db import SQLiteDatabaseFileSystem, SQLiteTableSink
from fsspec_data import DataViewFileSystem, SinkBinding, SinkDataSource

sink = SQLiteTableSink("app.sqlite", "orders")
batch = pa.record_batch({"id": [1, 2]})
with sink.open_writer(batch.schema) as writer:
    writer.write_batch(batch, expected_position=0, key="initial")
```

Bind the sink to the read source's canonical table path. Declare only the modes you want
this application to offer. The backend still checks permissions, schema, and table state:

```python
fs = SQLiteDatabaseFileSystem(database="app.sqlite")
node = fs.describe("main/orders")
source = SinkDataSource(fs, {node.path: SinkBinding(sink, modes={"append"})})
view = DataViewFileSystem("main", source=source)

print(view.resolve("orders.parquet").node.writable)
print(view.sink("orders.parquet").modes)
```

Open a typed writer through the rendered table path and submit an Arrow batch with its
expected position and stable retry key:

```python
with view.sink("orders.parquet").open_writer(batch.schema, mode="append") as writer:
    writer.write_batch(batch, expected_position=2, key="next-batch")
```

A clean exit from the context commits and closes the writer but does not mark the table complete. Keep the same key
and expected position when retrying the same batch. If publication reports an unknown outcome,
retain the writer and its recovery token and use the backend's recovery operation before replay.
See the [shared writer contract](api.md#shared-sink-interfaces).

Refresh read caches before reading the updated table:

```python
import io
import pyarrow.parquet as pq

fs.invalidate_cache()
view.invalidate_cache()
result = pq.read_table(io.BytesIO(view.cat_file("orders.parquet")))
assert result.column("id").to_pylist() == [1, 2, 1, 2]
```

For a new logical destination, call `source.sink(logical_path)` with an exact binding before
its first publication. A data view resolves only existing read nodes, so it cannot resolve a
rendering of the table until the table exists. Refresh the source and view after creating it.

Apply the same binding pattern to a configured Kafka or manifest sink when its read source
exposes the matching logical table. Configure required Kafka metadata topics and retention
before binding. A filesystem directory is not automatically a manifest table, and a database
view is not automatically a managed sink destination. The [binding reference](api.md#writable-source-bindings)
describes supported modes, errors, and type preservation.
