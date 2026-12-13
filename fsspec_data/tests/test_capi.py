"""Exercise the installed libraries with Python, the legacy capsule and plain C."""

import ctypes
import os
import shutil
import subprocess
import sys
from pathlib import Path
from uuid import uuid4

import pyarrow as pa
import pytest

import fsspec_data
from fsspec_data import fsspec_data as native

pytestmark = pytest.mark.skipif(not native.linked_to_libfsspec_data(), reason="direct Rust build")


class Handle(ctypes.Structure):
    _fields_ = [
        ("version", ctypes.c_uint32),
        ("size", ctypes.c_size_t),
        ("data", ctypes.c_void_p),
        ("invoke", ctypes.c_void_p),
        ("retain", ctypes.c_void_p),
        ("release", ctypes.c_void_p),
    ]


def test_capsule_uses_linked_registry():
    name = {"win32": "fsspec_data.dll", "darwin": "libfsspec_data.dylib"}.get(sys.platform, "libfsspec_data.so")
    lib = ctypes.CDLL(str(Path(fsspec_data.get_library_dirs()[0]) / name))
    lib.fsspec_data_registry_v1.restype = ctypes.POINTER(Handle)
    registry = lib.fsspec_data_registry_v1().contents
    assert lib.fsspec_data_abi_version() == registry.version == 1
    assert registry.size == ctypes.sizeof(Handle)
    get_pointer = ctypes.pythonapi.PyCapsule_GetPointer
    get_pointer.argtypes = [ctypes.py_object, ctypes.c_char_p]
    get_pointer.restype = ctypes.c_void_p
    capsule = Handle.from_address(get_pointer(native._registry_v1, b"fsspec_data.registry.v1"))
    assert capsule.invoke == registry.invoke


def test_manifest_uses_shared_filesystem():
    from fsspec_rs import MemoryFileSystem

    root = f"/{uuid4().hex}/table"
    table = fsspec_data.ManifestTable(f"memory:/{root}")
    batch = pa.record_batch({"x": [1]})
    with table.open_writer(batch.schema) as writer:
        writer.write_batch(batch, expected_position=0, key="first")
    fs = MemoryFileSystem()
    try:
        assert fs.cat_file(f"{root}/manifests/{0:020d}/manifest.json")
    finally:
        fs.rm(root, recursive=True)


PROGRAM = """
#include <fsspec_data.h>

int main(void) {
    if (fsspec_data_abi_version() != FSSPEC_DATA_ABI_VERSION) return 1;
    const struct fsspec_data_handle *registry = fsspec_data_registry_v1();
    if (!registry || registry->struct_size != sizeof(*registry)) return 2;
    void *owned = registry->retain(registry->data);
    struct fsspec_data_response out = {0};
    registry->invoke(owned, FSSPEC_DATA_CODECS, (const uint8_t *)"{}", 2, NULL, NULL, NULL, &out);
    int failed = out.error_kind != 0 || out.payload.len <= 2;
    fsspec_data_response_release(&out);
    registry->release(owned);
    return failed;
}
"""


@pytest.mark.skipif(sys.platform == "win32" or not shutil.which("cc"), reason="requires a Unix C compiler")
def test_standalone_registry(tmp_path):
    source = tmp_path / "registry.c"
    source.write_text(PROGRAM)
    program = tmp_path / "registry"
    lib = fsspec_data.get_library_dirs()[0]
    include = Path(fsspec_data.get_include())
    env = os.environ.copy()
    if not include.is_dir():  # Editable build
        import fsspec_rs

        key = "DYLD_LIBRARY_PATH" if sys.platform == "darwin" else "LD_LIBRARY_PATH"
        env[key] = os.pathsep.join([*fsspec_rs.get_library_dirs(), *env.get(key, "").split(os.pathsep)])
        include = Path(fsspec_data.get_prefix()).parent / "rust" / "include"
    command = [
        "cc",
        "-std=c11",
        "-Wall",
        "-Werror",
        str(source),
        "-I",
        str(include),
        "-I",
        pa.get_include(),
        "-L",
        lib,
        f"-l{fsspec_data.get_libraries()[0]}",
        f"-Wl,-rpath,{lib}",
        "-o",
        str(program),
    ]
    subprocess.run(command, check=True, env=env)
    subprocess.run([str(program)], check=True, env=env)
