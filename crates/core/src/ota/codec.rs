// SPDX-License-Identifier: Apache-2.0
use std::io::Read;

use anyhow::{Context, Result, bail};

use super::payload::OpKind;

pub fn decode(kind: OpKind, data: &[u8], limit: u64) -> Result<Vec<u8>> {
    match kind {
        OpKind::Replace => {
            if data.len() as u64 > limit {
                bail!("the data is larger than the blocks it replaces");
            }
            Ok(data.to_vec())
        }
        OpKind::ReplaceXz => {
            let reader = lzma_rust2::XzReader::new(data, true);
            read_limited(reader, limit, "xz")
        }
        OpKind::ReplaceBz => read_limited(bzip2_rs::DecoderReader::new(data), limit, "bzip2"),
        OpKind::ReplaceZstd => {
            let reader = ruzstd::decoding::StreamingDecoder::new(data)
                .map_err(|err| anyhow::anyhow!("invalid zstd data: {err}"))?;
            read_limited(reader, limit, "zstd")
        }
        OpKind::Zero | OpKind::Discard => bail!("{} carries no data", kind.as_str()),
    }
}

fn read_limited(reader: impl Read, limit: u64, name: &str) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    reader
        .take(limit + 1)
        .read_to_end(&mut out)
        .with_context(|| format!("cannot decompress {name} data"))?;
    if out.len() as u64 > limit {
        bail!("{name} data expands to more than the blocks it replaces ({limit} bytes)");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ota::testutil::{BZ2_SAMPLE, XZ_SAMPLE, ZSTD_SAMPLE, sample_plain};

    #[test]
    fn every_codec_decodes_its_sample() {
        let plain = sample_plain();
        for (kind, data) in [
            (OpKind::ReplaceXz, XZ_SAMPLE),
            (OpKind::ReplaceBz, BZ2_SAMPLE),
            (OpKind::ReplaceZstd, ZSTD_SAMPLE),
            (OpKind::Replace, plain.as_slice()),
        ] {
            assert_eq!(decode(kind, data, 1 << 20).unwrap(), plain, "{kind:?}");
        }
    }

    #[test]
    fn output_limits_and_garbage_are_refused() {
        let plain = sample_plain();
        for (kind, data) in [
            (OpKind::ReplaceXz, XZ_SAMPLE),
            (OpKind::ReplaceBz, BZ2_SAMPLE),
            (OpKind::ReplaceZstd, ZSTD_SAMPLE),
        ] {
            let limit = plain.len() as u64 - 1;
            assert!(decode(kind, data, limit).is_err(), "{kind:?}");
            assert!(
                decode(kind, &data[..data.len() / 2], 1 << 20).is_err(),
                "{kind:?}"
            );
            assert!(decode(kind, b"not compressed data at all", 1 << 20).is_err());
        }
        assert!(decode(OpKind::Zero, b"", 10).is_err());
    }
}
