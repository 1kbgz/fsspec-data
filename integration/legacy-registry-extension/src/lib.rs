//! A published provider predating SCAN_REQUEST and its capability metadata.
use arrow::{
    array::{Decimal128Array, Int64Array, RecordBatch},
    datatypes::SchemaRef,
};
use fsspec_data::{
    registry_abi::{install_shared_registry, Handle},
    *,
};
use std::{
    ffi::{c_char, CStr},
    sync::Arc,
};

#[no_mangle]
pub extern "C" fn legacy_registry() -> *const Handle {
    static REGISTRY: std::sync::LazyLock<Handle> =
        std::sync::LazyLock::new(fsspec_data::registry_abi::export_registry);
    &*REGISTRY
}

struct Rows(RecordBatch);
impl DataSource for Rows {
    fn describe(&self, path: &str) -> Result<Node> {
        Ok(Node::new(path, [Facet::Table]))
    }
    fn schema(&self, _: &str) -> Result<SchemaRef> {
        Ok(self.0.schema())
    }
    fn scan(
        &self,
        _: &str,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        DecodedStream::new(
            self.0.schema(),
            Box::new(std::iter::once(Ok(self.0.clone()))),
            options,
            cancellation,
        )
    }
}
#[no_mangle]
pub unsafe extern "C" fn legacy_register(registry: *const Handle) -> i32 {
    let result = (|| {
        install_shared_registry(&*registry)?;
        register_source(
            "legacy-rust-fixture",
            |_: &str, _: &std::collections::BTreeMap<String, String>| {
                let batch = RecordBatch::try_from_iter(vec![
                    ("value", Arc::new(Int64Array::from(vec![1, 2, 8, 9])) as _),
                    (
                        "amount",
                        Arc::new(
                            Decimal128Array::from(vec![100, 200, 800, 900])
                                .with_precision_and_scale(10, 2)?,
                        ) as _,
                    ),
                ])?;
                Ok((Arc::new(Rows(batch)) as Arc<dyn DataSource>, "rows".into()))
            },
            false,
        )?;
        Ok::<_, InterchangeError>(())
    })();
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("{error}");
            -1
        }
    }
}
#[no_mangle]
pub unsafe extern "C" fn legacy_scan(url: *const c_char) -> i64 {
    let result = (|| {
        let (source, path) =
            open_source(CStr::from_ptr(url).to_str().unwrap(), &Default::default())?;
        source
            .scan(&path, StreamOptions::default(), CancellationToken::new())?
            .try_fold(0, |count, batch| {
                Ok::<_, InterchangeError>(count + batch?.num_rows() as i64)
            })
    })();
    match result {
        Ok(rows) => rows,
        Err(error) => {
            eprintln!("{error}");
            -1
        }
    }
}
