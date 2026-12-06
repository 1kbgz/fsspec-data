import ctypes
import os
import pathlib
import sys

import pytest

from fsspec_data.interchange import _rust


@pytest.fixture(scope="session")
def extension():
    target = pathlib.Path(os.environ.get("CARGO_TARGET_DIR", pathlib.Path(__file__).parents[2] / "target"))
    name = "data_registry_fixture.dll" if sys.platform == "win32" else "libdata_registry_fixture" + (".dylib" if sys.platform == "darwin" else ".so")
    library = ctypes.CDLL(str(target / "debug" / name))
    get_pointer = ctypes.pythonapi.PyCapsule_GetPointer
    get_pointer.argtypes = [ctypes.py_object, ctypes.c_char_p]
    get_pointer.restype = ctypes.c_void_p
    library.fixture_register.argtypes = [ctypes.c_void_p]
    library.fixture_register.restype = ctypes.c_int
    assert library.fixture_register(get_pointer(_rust._registry_v1, b"fsspec_data.registry.v1")) == 0
    library.fixture_watch_async.argtypes = [ctypes.c_char_p]
    library.fixture_watch_async.restype = ctypes.c_int64
    library.fixture_watch.argtypes = [ctypes.c_char_p]
    library.fixture_watch.restype = ctypes.c_int64
    library.fixture_copy_watch.argtypes = [ctypes.c_char_p, ctypes.c_char_p]
    library.fixture_copy_watch.restype = ctypes.c_int64
    library.fixture_array_async.argtypes = [ctypes.c_char_p]
    library.fixture_array_async.restype = ctypes.c_int64
    library.fixture_array.argtypes = [ctypes.c_char_p]
    library.fixture_array.restype = ctypes.c_int64
    library.fixture_scan_async.argtypes = [ctypes.c_char_p]
    library.fixture_scan_async.restype = ctypes.c_int64
    library.fixture_scan_metadata.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_char_p]
    library.fixture_scan_metadata.restype = ctypes.c_int64
    library.fixture_scan.argtypes = [ctypes.c_char_p, ctypes.c_char_p]
    library.fixture_scan.restype = ctypes.c_int64
    library.fixture_scan_request.argtypes = [ctypes.c_char_p, ctypes.c_char_p]
    library.fixture_scan_request.restype = ctypes.c_int64
    library.fixture_render_csv.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_void_p, ctypes.c_size_t]
    library.fixture_render_csv.restype = ctypes.c_int64
    library.fixture_write.argtypes = [ctypes.c_char_p, ctypes.c_char_p]
    library.fixture_write.restype = ctypes.c_int64
    library.fixture_replace.argtypes = [ctypes.c_char_p]
    library.fixture_replace.restype = ctypes.c_int
    library.fixture_codec_view.argtypes = [ctypes.c_char_p, ctypes.c_void_p, ctypes.c_size_t, ctypes.c_void_p, ctypes.c_size_t]
    library.fixture_codec_view.restype = ctypes.c_int64
    library.fixture_schema.argtypes = [ctypes.c_char_p]
    library.fixture_schema.restype = ctypes.c_int64
    library.fixture_convert.argtypes = [ctypes.c_char_p, ctypes.c_char_p]
    library.fixture_convert.restype = ctypes.c_int
    library.fixture_configured_csv.argtypes = []
    library.fixture_configured_csv.restype = ctypes.c_int
    library.fixture_renderer_view.argtypes = [ctypes.c_char_p, ctypes.c_void_p, ctypes.c_size_t]
    library.fixture_renderer_view.restype = ctypes.c_int64
    return library


@pytest.fixture(scope="session")
def legacy_extension(extension):
    target = pathlib.Path(os.environ.get("CARGO_TARGET_DIR", pathlib.Path(__file__).parents[2] / "target"))
    name = (
        "legacy_data_registry_fixture.dll"
        if sys.platform == "win32"
        else "liblegacy_data_registry_fixture" + (".dylib" if sys.platform == "darwin" else ".so")
    )
    library = ctypes.CDLL(str(target / "debug" / name))
    get_pointer = ctypes.pythonapi.PyCapsule_GetPointer
    get_pointer.argtypes = [ctypes.py_object, ctypes.c_char_p]
    get_pointer.restype = ctypes.c_void_p
    library.legacy_register.argtypes = [ctypes.c_void_p]
    library.legacy_register.restype = ctypes.c_int
    assert library.legacy_register(get_pointer(_rust._registry_v1, b"fsspec_data.registry.v1")) == 0
    library.legacy_scan.argtypes = [ctypes.c_char_p]
    library.legacy_scan.restype = ctypes.c_int64
    return library
