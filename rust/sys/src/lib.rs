//! Bindings for consumers linked against libfsspec_data.
use fsspec_data::registry_abi::{install_shared_registry, Handle, ABI_VERSION};
use fsspec_data::Result;

extern "C" {
    fn fsspec_data_abi_version() -> u32;
    fn fsspec_data_registry_v1() -> *const Handle;
}

/// Acquire an owned handle to the registry in the linked library.
pub fn registry() -> Result<Handle> {
    // The linker keeps the provider loaded. The borrowed handle belongs to
    // libfsspec_data, so only release the retained copy.
    unsafe {
        if fsspec_data_abi_version() != ABI_VERSION {
            return Err(std::io::Error::other("incompatible libfsspec_data ABI").into());
        }
        let handle = fsspec_data_registry_v1()
            .as_ref()
            .ok_or_else(|| std::io::Error::other("could not initialize libfsspec_data"))?;
        handle.retain_foreign()
    }
}

/// Route this extension's default registries to the shared library. Call once
/// before registering providers. Keep the returned handle for v1 consumers.
pub fn use_shared_registry() -> Result<Handle> {
    let handle = registry()?;
    unsafe { install_shared_registry(&handle)? };
    Ok(handle)
}
