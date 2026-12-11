// SPDX-License-Identifier: Apache-2.0
use std::io::Read;

use anyhow::{Context, Result, bail};
use flate2::read::MultiGzDecoder;
use serde::Serialize;

use crate::image::lz4;

const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];
const LZ4_FRAME_MAGIC: [u8; 4] = [0x04, 0x22, 0x4d, 0x18];
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];
const XZ_MAGIC: [u8; 6] = [0xfd, b'7', b'z', b'X', b'Z', 0];
const BZIP2_MAGIC: &[u8] = b"BZh";
const LZMA_MAGIC: [u8; 3] = [0x5d, 0, 0];

pub const DEFAULT_LIMIT: usize = 1 << 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Compression {
    None,
    Gzip,
    Lz4Legacy,
}

impl Compression {
    pub fn as_str(self) -> &'static str {
        match self {
            Compression::None => "none",
            Compression::Gzip => "gzip",
            Compression::Lz4Legacy => "lz4-legacy",
        }
    }
}

pub fn detect(data: &[u8]) -> Result<Compression> {
    if data.starts_with(&GZIP_MAGIC) {
        Ok(Compression::Gzip)
    } else if data.starts_with(&lz4::LEGACY_MAGIC) {
        Ok(Compression::Lz4Legacy)
    } else if data.starts_with(&LZ4_FRAME_MAGIC) {
        bail!("lz4 frame compression is not supported (only lz4 legacy and gzip)")
    } else if data.starts_with(&ZSTD_MAGIC) {
        bail!("zstd compression is not supported (only lz4 legacy and gzip)")
    } else if data.starts_with(&XZ_MAGIC) {
        bail!("xz compression is not supported (only lz4 legacy and gzip)")
    } else if data.starts_with(BZIP2_MAGIC) {
        bail!("bzip2 compression is not supported (only lz4 legacy and gzip)")
    } else if data.starts_with(&LZMA_MAGIC) {
        bail!("lzma compression is not supported (only lz4 legacy and gzip)")
    } else {
        Ok(Compression::None)
    }
}

pub fn decompress(data: &[u8], limit: usize) -> Result<(Compression, Vec<u8>)> {
    let compression = detect(data)?;
    let plain = match compression {
        Compression::None => data.to_vec(),
        Compression::Lz4Legacy => lz4::decode_legacy(data, limit)?,
        Compression::Gzip => {
            let mut plain = Vec::new();
            MultiGzDecoder::new(data)
                .take(limit as u64 + 1)
                .read_to_end(&mut plain)
                .context("cannot decompress gzip data")?;
            if plain.len() > limit {
                bail!("gzip data expands beyond {limit} bytes");
            }
            plain
        }
    };
    Ok((compression, plain))
}

#[cfg(test)]
pub(crate) fn gzip(data: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_are_detected_and_decoded() {
        let data = b"hello hello hello ramdisk".repeat(20);
        let (kind, plain) = decompress(&gzip(&data), 1 << 20).unwrap();
        assert_eq!((kind, plain.as_slice()), (Compression::Gzip, &data[..]));
        let (kind, plain) = decompress(&lz4::encode_legacy(&data, 64), 1 << 20).unwrap();
        assert_eq!(
            (kind, plain.as_slice()),
            (Compression::Lz4Legacy, &data[..])
        );
        let (kind, plain) = decompress(&data, 1 << 20).unwrap();
        assert_eq!((kind, plain.as_slice()), (Compression::None, &data[..]));
    }

    #[test]
    fn concatenated_gzip_members_are_joined() {
        let mut data = gzip(b"one-");
        data.extend(gzip(b"two"));
        assert_eq!(decompress(&data, 100).unwrap().1, b"one-two");
    }

    #[test]
    fn unsupported_formats_and_bombs_are_rejected() {
        for magic in [
            &LZ4_FRAME_MAGIC[..],
            &ZSTD_MAGIC[..],
            &XZ_MAGIC[..],
            BZIP2_MAGIC,
            &LZMA_MAGIC[..],
        ] {
            let err = decompress(magic, 100).unwrap_err().to_string();
            assert!(err.contains("not supported"), "{err}");
        }
        assert!(decompress(&gzip(&vec![0u8; 1000]), 100).is_err());
        assert!(decompress(&gzip(b"abc")[..8], 100).is_err());
    }
}
