import asyncio
from uuid import uuid4

import pytest

from fsspec_data import ArrayBlock, ArrayInfo, DataSource, open_source, register_source


def test_async_array_selection_through_foreign_registry(extension, legacy_extension):
    async def run():
        source, path = open_source("zarr-fixture://")
        block = await source.read_array_async(path, {"x": slice(1, None), "y": [2, 0, 2]})
        assert block.values.to_pylist() == [6, 4, 6]
        assert block.shape == (1, 3)
        with pytest.raises((ValueError, OSError), match="limit"):
            await source.read_array_async(path, max_elements=2)
        legacy, path = open_source("legacy-rust-fixture://rows")
        with pytest.raises((ValueError, NotImplementedError), match="array facet"):
            await legacy.read_array_async(path)

    asyncio.run(run())


def test_rust_consumer_reads_python_provider_on_its_loop(extension):
    async def run():
        loop = asyncio.get_running_loop()

        class Provider(DataSource):
            asyncio_loop = loop

            async def read_array_async(self, path, selection, **options):
                assert asyncio.get_running_loop() is loop
                assert selection == {"x": {"kind": "indices", "indices": [1]}}
                return ArrayBlock(ArrayInfo(["x"], [1], "int64"), [42])

        protocol = "async-array-" + uuid4().hex
        register_source(protocol, lambda url, options: (Provider(), "rows"))
        assert await asyncio.to_thread(extension.fixture_array_async, f"{protocol}://rows".encode()) == 42

    asyncio.run(run())
