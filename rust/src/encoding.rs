//! A codec and its options, optionally registered under a filename-friendly name.
use crate::*;
use arrow::{array::RecordBatch, datatypes::SchemaRef};
use std::{io::Write, sync::Arc};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Encoding {
    pub format: String,
    #[serde(default)]
    pub options: CodecOptions,
}
impl Encoding {
    pub fn new(format: impl AsRef<str>, options: CodecOptions) -> Result<Self> {
        Ok(Self {
            format: DataFormat::new(format.as_ref())?.as_str().into(),
            options,
        })
    }
    pub fn codec(&self, registry: &CodecRegistry) -> Result<Arc<dyn Codec>> {
        registry.get_with_options(&self.format, &self.options)
    }
}

pub(crate) struct NamedEncoding {
    descriptor: CodecDescriptor,
    codec: Arc<dyn Codec>,
}
impl NamedEncoding {
    pub(crate) fn new(name: &str, suffixes: Vec<String>, codec: Arc<dyn Codec>) -> Result<Self> {
        let mut descriptor = codec.descriptor();
        descriptor.name = name.into();
        descriptor.suffixes = suffixes;
        descriptor.validate()?;
        Ok(Self { descriptor, codec })
    }
}
impl Codec for NamedEncoding {
    fn format(&self) -> DataFormat {
        DataFormat::new(&self.descriptor.name).expect("validated encoding name")
    }
    fn capabilities(&self) -> CodecCapabilities {
        self.codec.capabilities()
    }
    fn descriptor(&self) -> CodecDescriptor {
        self.descriptor.clone()
    }
    fn is_builtin(&self) -> bool {
        self.codec.is_builtin()
    }
    fn options(&self) -> CodecOptions {
        self.codec.options()
    }
    fn encoding(&self) -> Encoding {
        self.codec.encoding()
    }
    fn configure(&self, options: &CodecOptions) -> Result<Arc<dyn Codec>> {
        let mut merged = self.codec.options();
        merged.extend(options.clone());
        Ok(Arc::new(Self {
            descriptor: self.descriptor.clone(),
            codec: self.codec.configure(&merged)?,
        }))
    }
    fn encode_stream(
        &self,
        schema: SchemaRef,
        batches: &mut dyn Iterator<Item = Result<RecordBatch>>,
        output: &mut (dyn Write + Send),
    ) -> Result<()> {
        self.codec.encode_stream(schema, batches, output)
    }
    fn start_owned_writer(
        &self,
        schema: SchemaRef,
        output: Box<dyn Write + Send>,
    ) -> Result<Box<dyn CodecWriter>> {
        self.codec.start_owned_writer(schema, output)
    }
    fn decode_stream(
        &self,
        data: Vec<u8>,
        schema: Option<SchemaRef>,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        self.codec
            .decode_stream(data, schema, options, cancellation)
    }
    fn decode_reader(
        &self,
        reader: Box<dyn CodecReader>,
        schema: Option<SchemaRef>,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        self.codec
            .decode_reader(reader, schema, options, cancellation)
    }
    fn decode_reader_selected(
        &self,
        reader: Box<dyn CodecReader>,
        schema: Option<SchemaRef>,
        selection: &ScanSelection,
        options: StreamOptions,
        cancellation: CancellationToken,
    ) -> Result<DecodedStream> {
        self.codec
            .decode_reader_selected(reader, schema, selection, options, cancellation)
    }
    fn infer_schema(
        &self,
        sample: &[u8],
        max_records: Option<usize>,
        truncated: bool,
    ) -> Result<SchemaRef> {
        self.codec.infer_schema(sample, max_records, truncated)
    }
}
