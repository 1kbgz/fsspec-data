import json

import numpy as np
import pyarrow as pa
import pytest
import zarr
from fsspec.implementations.memory import MemoryFileSystem

from fsspec_data import ArrayBlock, ArrayInfo, Facet, FileDataSource, ZarrDataSource


def block():
    return ArrayBlock.from_numpy(
        np.arange(24).reshape(2, 3, 4),
        dimensions=["date", "asset", "field"],
        coordinates={"date": ["mon", "tue"], "asset": [10, 20, 30], "field": ["a", "b", "c", "d"]},
    )


def test_numpy_tensor_and_storage_table_roundtrip():
    original = block()
    for restored in [ArrayBlock.from_tensor(original.to_tensor()), ArrayBlock.from_table(original.to_table())]:
        assert restored.info == original.info
        np.testing.assert_array_equal(restored.to_numpy(), original.to_numpy())
    assert original.to_tensor().schema.field(0).type.extension_name == "arrow.fixed_shape_tensor"
    assert original.to_table().num_rows == 6
    assert original.to_table().num_columns == 4


@pytest.mark.parametrize("shape", [(), (0,), (2, 0), (0, 3), (2, 1)])
@pytest.mark.parametrize("dtype", ["bool", "int8", "uint64", "float32", "float64"])
def test_scalar_empty_and_numeric_dtypes(shape, dtype):
    original = ArrayBlock.from_numpy(np.ones(shape, dtype=dtype))
    for restored in [ArrayBlock.from_tensor(original.to_tensor()), ArrayBlock.from_table(original.to_table())]:
        assert restored.shape == shape
        np.testing.assert_array_equal(restored.to_numpy(), original.to_numpy())


def test_dimension_selection_and_output_limits():
    original = block()
    result = original.select({"date": {"kind": "coordinates", "values": ["tue"]}, "asset": [2, 0, 2], "field": slice(0, 4, 2)})
    np.testing.assert_array_equal(result.to_numpy(), original.to_numpy()[1:2, [2, 0, 2], ::2])
    assert result.info.coordinates["asset"] == (30, 10, 30)
    assert original.select({"date": 1}).shape == (1, 3, 4)
    for selection in [{"missing": [0]}, {"date": [-1]}, {"date": slice(None, None, -1)}, {"date": {"kind": "coordinates", "values": ["wed"]}}]:
        with pytest.raises(ValueError):
            original.select(selection)
    with pytest.raises(ValueError, match="limit"):
        original.select(max_bytes=1)
    with pytest.raises(ValueError):
        ArrayInfo(["x", "x"], [2, 3], "int64")
    with pytest.raises(ValueError):
        ArrayBlock(ArrayInfo(["x"], [2], "int64"), [1, None])


def test_coordinate_table_pivot_rejects_holes_and_duplicates():
    table = pa.table({"x": ["b", "a", "b", "a"], "y": [2, 1, 1, 2], "value": [22, 11, 21, 12]})
    result = ArrayBlock.from_table(table, dimensions=["x", "y"])
    np.testing.assert_array_equal(result.to_numpy(), [[22, 21], [12, 11]])
    assert result.info.coordinates == {"x": ("b", "a"), "y": (2, 1)}
    with pytest.raises(ValueError, match="grid"):
        ArrayBlock.from_table(table.slice(0, 3), dimensions=["x", "y"])
    duplicate = pa.table({"x": [0, 0, 1, 1], "y": [0, 0, 1, 1], "value": [1, 2, 3, 4]})
    with pytest.raises(ValueError, match="duplicate"):
        ArrayBlock.from_table(duplicate, dimensions=["x", "y"])


@pytest.mark.parametrize("version", [2, 3])
def test_zarr_array_source_reads_selected_chunks_and_table_views(tmp_path, version):
    root = tmp_path / "data.zarr"
    group = zarr.open_group(root, mode="w", zarr_format=version)
    original = np.arange(24, dtype="int64").reshape(2, 3, 4)
    kwargs = {"dimension_names": ["date", "asset", "field"]} if version == 3 else {}
    array = group.create_array("measurements", data=original, chunks=(1, 2, 2), **kwargs)
    if version == 2:
        array.attrs["_ARRAY_DIMENSIONS"] = ["date", "asset", "field"]
    coordinate_kwargs = {"dimension_names": ["date"]} if version == 3 else {}
    group.create_array("date", data=np.array([100, 200]), **coordinate_kwargs)
    fs = MemoryFileSystem(skip_instance_cache=True)
    for file in root.rglob("*"):
        if file.is_file():
            fs.pipe("/arrays/" + file.relative_to(root).as_posix(), file.read_bytes())
    source = ZarrDataSource(FileDataSource(fs), root="/arrays")
    assert source.describe("measurements").has(Facet.ARRAY)
    assert source.array_info("measurements").shape == (2, 3, 4)
    assert source.array_info("measurements").chunk_shape == (1, 2, 2)
    selection = {"date": {"kind": "coordinates", "values": [200, 100]}, "asset": [2, 0], "field": [3, 1]}
    actual = source.read_array("measurements", selection)
    np.testing.assert_array_equal(actual.to_numpy(), original[np.ix_([1, 0], [2, 0], [3, 1])])
    assert source.scan("measurements").collect().batches[0].num_columns == 4
    import pyarrow.parquet as pq

    from fsspec_data import DataViewFileSystem

    view = DataViewFileSystem(source=source)
    with view.open("measurements.parquet") as file:
        restored = ArrayBlock.from_table(pq.read_table(file))
    np.testing.assert_array_equal(restored.to_numpy(), original)
    assert any(node.path == "measurements" and node.has(Facet.ARRAY) for node in source.children(""))
    with pytest.raises(ValueError, match="limit"):
        source.read_array("measurements", max_elements=1)
    with pytest.raises(FileNotFoundError):
        source.read_array("missing")


@pytest.mark.parametrize("version", [2, 3])
def test_zarr_string_coordinates(tmp_path, version):
    import asyncio

    from fsspec.implementations.local import LocalFileSystem

    group = zarr.open_group(tmp_path, mode="w", zarr_format=version)
    kwargs = {"dimension_names": ["asset"]} if version == 3 else {}
    array = group.create_array("prices", data=np.arange(5), **kwargs)
    if version == 2:
        array.attrs["_ARRAY_DIMENSIONS"] = ["asset"]
    labels = group.create_array("asset", shape=(5,), chunks=(2,), dtype="string", fill_value="", compressors=None)
    labels[:4] = np.asarray(["IBM", "東京", "ABC\0", "IBM"], dtype=object)
    source = ZarrDataSource(FileDataSource(LocalFileSystem()), str(tmp_path))
    assert source.array_info("prices").coordinates["asset"] == ("IBM", "東京", "ABC\0", "IBM", "")
    assert {n.path for n in source.children("")} == {"prices", "asset"}
    assert source.describe("asset").facets == {Facet.METADATA}
    selection = {"asset": {"kind": "coordinates", "values": ["", "ABC\0", "東京", "東京"]}}
    for block in [source.read_array("prices", selection), asyncio.run(source.read_array_async("prices", selection))]:
        assert block.to_numpy().tolist() == [4, 2, 1, 1]
        assert block.info.coordinates["asset"] == ("", "ABC\0", "東京", "東京")
    for label, message in [("IBM", "ambiguous"), ("absent", "not found")]:
        with pytest.raises(ValueError, match=message):
            source.read_array("prices", {"asset": {"kind": "coordinates", "values": [label]}})


def test_zarr_rejects_invalid_utf8_coordinate(tmp_path):
    from fsspec.implementations.local import LocalFileSystem

    group = zarr.open_group(tmp_path, mode="w", zarr_format=3)
    group.create_array("prices", data=np.arange(1), dimension_names=["asset"])
    group.create_array("asset", shape=(1,), dtype="string", compressors=None)[:] = ["X"]
    chunk = tmp_path / "asset/c/0"
    chunk.write_bytes(chunk.read_bytes()[:-1] + b"\xff")
    source = ZarrDataSource(FileDataSource(LocalFileSystem()), str(tmp_path))
    with pytest.raises(OSError) as error:
        source.read_array("prices")
    assert error.value.kind == "corrupt"


def test_zarr_string_coordinates_enforce_read_budget(tmp_path):
    from fsspec.implementations.local import LocalFileSystem

    group = zarr.open_group(tmp_path, mode="w", zarr_format=3)
    group.create_array("prices", data=np.arange(4), dimension_names=["asset"])
    labels = group.create_array("asset", shape=(4,), chunks=(1,), dtype="string")
    labels[:] = ["東京" * 120] * 4
    source = ZarrDataSource(FileDataSource(LocalFileSystem()), str(tmp_path))
    with pytest.raises(ValueError, match="coordinates exceed"):
        source.read_array("prices", max_bytes=2048)
    with pytest.raises(ValueError, match="coordinates exceed"):
        source.read_array("prices", {"asset": [0] * 10}, max_bytes=4096)


@pytest.mark.parametrize("dtype", ["bool", "int8", "int16", "int32", "int64", "uint8", "uint16", "uint32", "uint64", "float32", "float64"])
def test_zarr_decodes_numeric_values(tmp_path, dtype):
    from fsspec.implementations.local import LocalFileSystem

    root = tmp_path / "array.zarr"
    original = np.array([[0, 1, 0], [1, 0, 1]], dtype=dtype)
    zarr.create_array(root, data=original, chunks=(1, 2), dimension_names=["x", "y"])
    source = ZarrDataSource(FileDataSource(LocalFileSystem()), str(root))
    result = source.read_array("")
    assert result.to_numpy().dtype == original.dtype
    np.testing.assert_array_equal(result.to_numpy(), original)


def test_invalid_storage_metadata_is_rejected():
    table = block().to_table()
    metadata = dict(table.schema.metadata)
    document = json.loads(metadata[b"fsspec_data.array_table"])
    document["version"] = 99
    metadata[b"fsspec_data.array_table"] = json.dumps(document).encode()
    with pytest.raises(ValueError, match="version"):
        ArrayBlock.from_table(table.replace_schema_metadata(metadata))


@pytest.mark.parametrize("stop", ["cancel", "deadline"])
def test_async_array_provider_pending_read_cleanup(stop):
    import asyncio

    from fsspec_data import DataSource
    from fsspec_data.interchange import _rust
    from fsspec_data.registration import _NativeSource

    async def run():
        entered = asyncio.Event()
        closed = asyncio.Event()

        class Provider(DataSource):
            async def read_array_async(self, path, selection, **options):
                entered.set()
                try:
                    await asyncio.Future()
                finally:
                    closed.set()

        source = _NativeSource(_rust.wrap_data_source(Provider()))
        deadline = asyncio.get_running_loop().time() + 0.25 if stop == "deadline" else None
        reading = asyncio.create_task(source.read_array_async("rows", deadline=deadline))
        await asyncio.wait_for(entered.wait(), 5)
        if stop == "cancel":
            reading.cancel()
        with pytest.raises(asyncio.CancelledError if stop == "cancel" else TimeoutError):
            await reading
        await asyncio.wait_for(closed.wait(), 5)

    asyncio.run(run())


def test_async_zarr_returns_sync_selection_for_compressed_chunks(tmp_path):
    import asyncio

    from fsspec.implementations.local import LocalFileSystem

    data = np.arange(24, dtype="int64").reshape(4, 6)
    zarr.create_array(tmp_path, data=data, chunks=(2, 3), dimension_names=["x", "y"])
    source = ZarrDataSource(FileDataSource(LocalFileSystem()), str(tmp_path))

    async def run():
        selection = {"x": [3, 0, 3], "y": slice(2, None, 2)}
        block = await source.read_array_async("", selection)
        np.testing.assert_array_equal(block.to_numpy(), data[[3, 0, 3], 2::2])
        with pytest.raises(ValueError, match="limit"):
            await source.read_array_async("", selection, max_elements=2)

    asyncio.run(run())
