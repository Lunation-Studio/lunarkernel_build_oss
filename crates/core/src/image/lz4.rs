// SPDX-License-Identifier: Apache-2.0
use anyhow::{Result, bail};

pub const LEGACY_MAGIC: [u8; 4] = [0x02, 0x21, 0x4c, 0x18];
const MAX_BLOCK_SIZE: usize = 8 << 20;
const MAX_COMPRESSED_BLOCK: usize = MAX_BLOCK_SIZE + MAX_BLOCK_SIZE / 255 + 16;

pub fn decode_block(input: &[u8], out: &mut Vec<u8>) -> Result<()> {
    let start = out.len();
    let mut pos = 0usize;
    let read_length = |pos: &mut usize, base: usize| -> Result<usize> {
        let mut length = base;
        if base == 15 {
            loop {
                let Some(&byte) = input.get(*pos) else {
                    bail!("lz4 block ends inside a length field");
                };
                *pos += 1;
                length += usize::from(byte);
                if byte != 255 {
                    break;
                }
            }
        }
        Ok(length)
    };
    while pos < input.len() {
        let token = input[pos];
        pos += 1;
        let literals = read_length(&mut pos, usize::from(token >> 4))?;
        let Some(end) = pos.checked_add(literals).filter(|end| *end <= input.len()) else {
            bail!("lz4 block has {literals} literal bytes but the input ends first");
        };
        out.extend_from_slice(&input[pos..end]);
        pos = end;
        if pos == input.len() {
            return Ok(());
        }
        let Some(offset) = input.get(pos..pos + 2) else {
            bail!("lz4 block ends inside a match offset");
        };
        let offset = usize::from(u16::from_le_bytes([offset[0], offset[1]]));
        pos += 2;
        if offset == 0 || offset > out.len() - start {
            bail!("lz4 block has an invalid match offset {offset}");
        }
        let length = read_length(&mut pos, usize::from(token & 0x0f))? + 4;
        if out.len() - start + length > MAX_BLOCK_SIZE {
            bail!("lz4 block expands beyond {MAX_BLOCK_SIZE} bytes");
        }
        let from = out.len() - offset;
        if offset >= length {
            out.extend_from_within(from..from + length);
        } else {
            for i in 0..length {
                out.push(out[from + i]);
            }
        }
    }
    Ok(())
}

pub fn decode_legacy(data: &[u8], limit: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some(word) = data.get(pos..pos + 4) {
        if word == LEGACY_MAGIC {
            pos += 4;
            continue;
        }
        let size = u32::from_le_bytes(word.try_into().expect("4 bytes")) as usize;
        if size == 0 && data[pos..].iter().all(|b| *b == 0) {
            break;
        }
        pos += 4;
        if size > MAX_COMPRESSED_BLOCK {
            bail!("lz4 legacy block of {size} bytes at offset {pos} is not valid");
        }
        let Some(block) = data.get(pos..pos + size) else {
            bail!("lz4 legacy stream is truncated at offset {pos}");
        };
        decode_block(block, &mut out)?;
        if out.len() > limit {
            bail!("lz4 legacy stream expands beyond {limit} bytes");
        }
        pos += size;
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) fn encode_legacy(data: &[u8], block: usize) -> Vec<u8> {
    let mut out = LEGACY_MAGIC.to_vec();
    for chunk in data.chunks(block) {
        let mut encoded = Vec::new();
        let literals = chunk.len();
        if literals < 15 {
            encoded.push((literals as u8) << 4);
        } else {
            encoded.push(0xf0);
            let mut rest = literals - 15;
            while rest >= 255 {
                encoded.push(255);
                rest -= 255;
            }
            encoded.push(rest as u8);
        }
        encoded.extend_from_slice(chunk);
        out.extend((encoded.len() as u32).to_le_bytes());
        out.extend(encoded);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals_and_matches_are_decoded() {
        let mut out = Vec::new();
        decode_block(&[0x32, b'a', b'b', b'c', 3, 0, 0x20, b'x', b'y'], &mut out).unwrap();
        assert_eq!(out, b"abcabcabcxy");
    }

    #[test]
    fn overlapping_match_repeats_the_previous_byte() {
        let mut out = Vec::new();
        decode_block(&[0x1a, b'z', 1, 0, 0x10, b'!'], &mut out).unwrap();
        assert_eq!(out, b"zzzzzzzzzzzzzzz!");
    }

    #[test]
    fn long_lengths_are_extended() {
        let literals = vec![7u8; 300];
        let mut block = vec![0xf0, 255, 30];
        block.extend(&literals);
        let mut out = Vec::new();
        decode_block(&block, &mut out).unwrap();
        assert_eq!(out, literals);

        let mut block = vec![0x1f, b'q', 1, 0, 255, 1, 0x10, b'e'];
        let mut out = Vec::new();
        decode_block(&block, &mut out).unwrap();
        assert_eq!(out.len(), 1 + (15 + 255 + 1 + 4) + 1);
        block[2] = 2;
        assert!(decode_block(&block, &mut Vec::new()).is_err());
    }

    #[test]
    fn broken_blocks_are_rejected() {
        assert!(decode_block(&[0x50, b'a'], &mut Vec::new()).is_err());
        assert!(decode_block(&[0x10, b'a'], &mut Vec::new()).is_ok());
        assert!(decode_block(&[0x11, b'a', 1], &mut Vec::new()).is_err());
        assert!(decode_block(&[0x11, b'a', 0, 0, 0x10, b'b'], &mut Vec::new()).is_err());
        assert!(decode_block(&[0xf0], &mut Vec::new()).is_err());
    }

    #[test]
    fn legacy_stream_with_several_blocks_and_padding() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        let mut stream = encode_legacy(&data, 300);
        assert_eq!(decode_legacy(&stream, 1 << 20).unwrap(), data);
        stream.extend([0u8; 100]);
        assert_eq!(decode_legacy(&stream, 1 << 20).unwrap(), data);
        let mut concatenated = encode_legacy(b"first-", 4);
        concatenated.extend(encode_legacy(b"second", 100));
        assert_eq!(
            decode_legacy(&concatenated, 1 << 20).unwrap(),
            b"first-second"
        );
        assert!(decode_legacy(&stream[..40], 1 << 20).is_err());
        assert!(decode_legacy(&stream, 10).is_err());
    }
}
