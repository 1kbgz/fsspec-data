//! Shared registry for standalone C callers and dynamically linked extensions.
use core_data::registry_abi::{export_registry, Handle, ABI_VERSION};
use std::{panic::catch_unwind, ptr, sync::OnceLock};

#[no_mangle]
pub extern "C" fn fsspec_data_abi_version() -> u32 {
    ABI_VERSION
}

/// Borrow the process registry for the lifetime of this library. The handle
/// owns callbacks into this module, so the caller must keep the library loaded.
#[no_mangle]
pub extern "C" fn fsspec_data_registry_v1() -> *const Handle {
    static REGISTRY: OnceLock<Handle> = OnceLock::new();
    catch_unwind(|| {
        REGISTRY.get_or_init(|| {
            #[cfg(feature = "shared-fs")]
            fsspec_sys::use_shared_registry();
            export_registry()
        }) as *const Handle
    })
    .unwrap_or(ptr::null())
}

#[cfg(test)]
mod tests;
