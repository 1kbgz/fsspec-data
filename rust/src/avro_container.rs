//! Checked OCF framing around Arrow's public datum decoder.
use std::io::{self, BufRead, BufReader, Read};

use arrow::{array::RecordBatch, datatypes::SchemaRef, error::ArrowError};
use arrow_avro::{
    compression::CompressionCodec,
    reader::{read_header_info, Decoder, DecoderMode, HeaderInfo, ReaderBuilder},
};

use crate::{CodecReader, InterchangeError, Result};

pub(crate) struct ContainerReader {
    reader: BufReader<Box<dyn CodecReader>>,
    header: HeaderInfo,
    decoder: Decoder,
    data: Vec<u8>,
    offset: usize,
    remaining: u64,
    finished: bool,
}

impl ContainerReader {
    pub(crate) fn new(reader: Box<dyn CodecReader>, batch_size: usize) -> Result<Self> {
        let mut reader = BufReader::new(reader);
        let header = read_header_info(&mut reader).map_err(ArrowError::from)?;
        let schema = header.writer_schema().map_err(ArrowError::from)?;
        let mut store = arrow_avro::schema::SchemaStore::new();
        let fingerprint = store.register(schema.clone())?;
        let decoder = ReaderBuilder::new()
            .with_batch_size(batch_size)
            .with_reader_schema(schema)
            .with_writer_schema_store(store)
            .with_active_fingerprint(fingerprint)
            .with_decoder_mode(DecoderMode::UnframedDatum)
            .build_decoder()?;
        Ok(Self {
            reader,
            header,
            decoder,
            data: Vec::new(),
            offset: 0,
            remaining: 0,
            finished: false,
        })
    }

    pub(crate) fn schema(&self) -> SchemaRef {
        self.decoder.schema()
    }

    fn read_batch(&mut self) -> Result<Option<RecordBatch>> {
        while !self.decoder.batch_is_full() {
            if self.remaining == 0 {
                if self.offset != self.data.len() {
                    return Err(invalid("Avro block has bytes after its declared records"));
                }
                if self.reader.fill_buf()?.is_empty() {
                    self.finished = true;
                    break;
                }
                self.remaining = read_nonnegative_long(&mut self.reader)?;
                let size = read_nonnegative_long(&mut self.reader)?;
                self.data.clear();
                // Read incrementally: a forged size must not cause an upfront allocation.
                self.reader
                    .by_ref()
                    .take(size)
                    .read_to_end(&mut self.data)?;
                if self.data.len() as u64 != size {
                    return Err(invalid("incomplete Avro block"));
                }
                let mut sync = [0; 16];
                self.reader.read_exact(&mut sync)?;
                if sync != self.header.sync() {
                    return Err(invalid("Avro block sync marker mismatch"));
                }
                self.data = decompress(
                    self.header.compression().map_err(ArrowError::from)?,
                    std::mem::take(&mut self.data),
                )?;
                self.offset = 0;
                if self.remaining == 0 {
                    continue;
                }
            }
            // UnframedDatum decodes exactly one record, including zero-byte records.
            self.offset += self
                .decoder
                .decode(&self.data[self.offset..])
                .map_err(ArrowError::from)?;
            self.remaining -= 1;
            if self.remaining == 0 && self.offset != self.data.len() {
                return Err(invalid("Avro block has bytes after its declared records"));
            }
        }
        self.decoder
            .flush()
            .map_err(ArrowError::from)
            .map_err(Into::into)
    }
}

impl Iterator for ContainerReader {
    type Item = Result<RecordBatch>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.finished {
            return None;
        }
        match self.read_batch() {
            Ok(batch) => batch.map(Ok),
            Err(error) => {
                self.finished = true;
                Some(Err(error))
            }
        }
    }
}

fn invalid(message: &str) -> InterchangeError {
    ArrowError::ParseError(message.into()).into()
}

fn read_nonnegative_long(reader: &mut dyn Read) -> Result<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let mut byte = [0];
        reader.read_exact(&mut byte)?;
        if shift == 63 && byte[0] > 1 {
            break;
        }
        value |= u64::from(byte[0] & 0x7f) << shift;
        if byte[0] & 0x80 == 0 {
            return if value & 1 == 0 {
                Ok(value >> 1)
            } else {
                Err(invalid("negative Avro block count or size"))
            };
        }
    }
    Err(invalid("invalid Avro block integer"))
}

fn decompress(codec: Option<CompressionCodec>, data: Vec<u8>) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    match codec {
        None => return Ok(data),
        Some(CompressionCodec::Deflate) => {
            flate2::read::DeflateDecoder::new(data.as_slice()).read_to_end(&mut output)?;
        }
        Some(CompressionCodec::ZStandard) => {
            zstd::stream::read::Decoder::new(data.as_slice())?.read_to_end(&mut output)?;
        }
        Some(CompressionCodec::Snappy) => {
            let end = data
                .len()
                .checked_sub(4)
                .ok_or_else(|| invalid("missing Avro Snappy checksum"))?;
            output = snap::raw::Decoder::new()
                .decompress_vec(&data[..end])
                .map_err(io::Error::other)?;
            let checksum = u32::from_be_bytes(data[end..].try_into().unwrap());
            if crc32fast::hash(&output) != checksum {
                return Err(invalid("Avro Snappy checksum mismatch"));
            }
        }
        Some(_) => return Err(invalid("unsupported Avro compression codec")),
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    const SYNC: &[u8; 16] = b"0123456789abcdef";
    fn long(value: u64, output: &mut Vec<u8>) {
        let mut value = value << 1;
        while value >= 128 {
            output.push(value as u8 | 128);
            value >>= 7;
        }
        output.push(value as u8);
    }
    fn bytes(value: &[u8], output: &mut Vec<u8>) {
        long(value.len() as u64, output);
        output.extend(value);
    }
    fn container(count: u64, data: &[u8], codec: &str, null: bool) -> Vec<u8> {
        let mut output = b"Obj\x01".to_vec();
        long(2, &mut output);
        bytes(b"avro.schema", &mut output);
        let schema = if null {
            r#"{"type":"record","name":"row","fields":[{"name":"id","type":"null"}]}"#
        } else {
            r#"{"type":"record","name":"row","fields":[{"name":"id","type":"long"}]}"#
        };
        bytes(schema.as_bytes(), &mut output);
        bytes(b"avro.codec", &mut output);
        bytes(codec.as_bytes(), &mut output);
        output.push(0);
        output.extend(SYNC);
        long(count, &mut output);
        bytes(data, &mut output);
        output.extend(SYNC);
        output
    }
    fn reader(data: Vec<u8>, batch_size: usize) -> ContainerReader {
        ContainerReader::new(Box::new(Cursor::new(data)), batch_size).unwrap()
    }
    fn encoded(data: &[u8], codec: &str) -> Vec<u8> {
        match codec {
            "null" => data.to_vec(),
            "deflate" => {
                let mut e = flate2::write::DeflateEncoder::new(Vec::new(), Default::default());
                e.write_all(data).unwrap();
                e.finish().unwrap()
            }
            "snappy" => {
                let mut data_out = snap::raw::Encoder::new().compress_vec(data).unwrap();
                data_out.extend(crc32fast::hash(data).to_be_bytes());
                data_out
            }
            "zstandard" => zstd::stream::encode_all(data, 0).unwrap(),
            _ => unreachable!(),
        }
    }
    #[test]
    fn counts_must_match_payload_in_all_compressions() {
        for codec in ["null", "deflate", "snappy", "zstandard"] {
            let data = encoded(&[2, 4], codec);
            for batch_size in [1, 10] {
                let batches = reader(container(2, &data, codec, false), batch_size)
                    .collect::<Result<Vec<_>>>()
                    .unwrap();
                assert_eq!(batches.iter().map(RecordBatch::num_rows).sum::<usize>(), 2);
                for count in [0, 1, 3] {
                    let mut stream = reader(container(count, &data, codec, false), batch_size);
                    assert!(
                        stream.by_ref().collect::<Result<Vec<_>>>().is_err(),
                        "{codec} {count}"
                    );
                    assert!(stream.next().is_none());
                }
            }
        }
    }
    #[test]
    fn truncated_blocks_and_bad_sync_fail() {
        let data = container(2, &[2, 4], "null", false);
        let header_len = read_header_info(Cursor::new(&data)).unwrap().header_len() as usize;
        for end in header_len + 1..data.len() {
            assert!(reader(data[..end].to_vec(), 1)
                .collect::<Result<Vec<_>>>()
                .is_err());
        }
        let mut bad = data;
        *bad.last_mut().unwrap() ^= 1;
        assert!(reader(bad, 10).next().unwrap().is_err());
    }
    #[test]
    fn zero_byte_records_are_not_dropped() {
        let batches = reader(container(3, &[], "null", true), 2)
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            batches
                .iter()
                .map(RecordBatch::num_rows)
                .collect::<Vec<_>>(),
            [2, 1]
        );
    }
    #[test]
    fn invalid_snappy_blocks_return_errors() {
        for data in [vec![], vec![0, 0, 0], vec![0; 5]] {
            assert!(reader(container(1, &data, "snappy", false), 10)
                .next()
                .unwrap()
                .is_err());
        }
    }
    #[test]
    fn batches_span_complete_blocks() {
        let mut data = container(2, &[2, 4], "null", false);
        data.extend([4, 4, 6, 8]);
        data.extend(SYNC);
        let batches = reader(data, 3).collect::<Result<Vec<_>>>().unwrap();
        assert_eq!(
            batches
                .iter()
                .map(RecordBatch::num_rows)
                .collect::<Vec<_>>(),
            [3, 1]
        );
    }
}
