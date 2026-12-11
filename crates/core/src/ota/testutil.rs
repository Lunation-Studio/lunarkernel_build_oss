// SPDX-License-Identifier: Apache-2.0
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use flate2::Crc;
use flate2::write::DeflateEncoder;
use sha2::{Digest, Sha256};

use super::proto::encode::{bytes, uint};

pub const XZ_SAMPLE: &[u8] = &[
    0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00, 0x00, 0x01, 0x69, 0x22, 0xde, 0x36, 0x04, 0xc0, 0x97, 0x01,
    0xd2, 0x0b, 0x21, 0x01, 0x16, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xe9, 0x44, 0xfa, 0x7f,
    0xe0, 0x05, 0xd1, 0x00, 0x8f, 0x5d, 0x00, 0x36, 0x1d, 0x49, 0xff, 0x81, 0xd5, 0xe4, 0xd2, 0x7b,
    0x8a, 0xf6, 0x6f, 0x04, 0x49, 0xe3, 0x81, 0x2b, 0xee, 0x90, 0x25, 0xf8, 0xc7, 0xaa, 0xd1, 0x40,
    0xcd, 0xb2, 0x9f, 0xee, 0x15, 0x03, 0xab, 0x8a, 0x61, 0xd4, 0xbb, 0xa8, 0xcb, 0xed, 0xf9, 0xb6,
    0xff, 0x4b, 0xa2, 0xc2, 0x14, 0x1a, 0xf4, 0x2d, 0xe7, 0x59, 0xbe, 0xf5, 0x9d, 0x1f, 0xe0, 0x83,
    0x9b, 0xd8, 0x78, 0x7b, 0x51, 0x0e, 0xdb, 0x67, 0xb3, 0xe7, 0x3e, 0xaa, 0x2d, 0xa6, 0x93, 0x10,
    0xe1, 0xd2, 0xe4, 0xce, 0xa9, 0x4c, 0x09, 0x62, 0xcb, 0x6f, 0xb2, 0x87, 0x09, 0xf5, 0x4e, 0x21,
    0xbf, 0x71, 0x3a, 0x34, 0x38, 0x86, 0xa8, 0xc7, 0xe6, 0xdf, 0x11, 0x9c, 0xa5, 0x45, 0x35, 0xf3,
    0x56, 0xb7, 0x4a, 0x8a, 0xf7, 0x11, 0x94, 0xa4, 0x0c, 0xfc, 0x12, 0x85, 0x7a, 0xb3, 0xd3, 0x05,
    0x5a, 0xee, 0x2f, 0x80, 0x94, 0x4f, 0xd7, 0xc6, 0xbf, 0xa2, 0xdc, 0xca, 0xd9, 0x42, 0xc6, 0x0e,
    0x2a, 0xa6, 0x61, 0xda, 0x3e, 0xa4, 0x00, 0x00, 0xf1, 0x59, 0x4d, 0x28, 0x00, 0x01, 0xaf, 0x01,
    0xd2, 0x0b, 0x00, 0x00, 0xa5, 0xc0, 0x77, 0x96, 0x3e, 0x30, 0x0d, 0x8b, 0x02, 0x00, 0x00, 0x00,
    0x00, 0x01, 0x59, 0x5a,
];
pub const XZ_CRC64_SAMPLE: &[u8] = &[
    0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00, 0x00, 0x04, 0xe6, 0xd6, 0xb4, 0x46, 0x04, 0xc0, 0x97, 0x01,
    0xd2, 0x0b, 0x21, 0x01, 0x16, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xe9, 0x44, 0xfa, 0x7f,
    0xe0, 0x05, 0xd1, 0x00, 0x8f, 0x5d, 0x00, 0x36, 0x1d, 0x49, 0xff, 0x81, 0xd5, 0xe4, 0xd2, 0x7b,
    0x8a, 0xf6, 0x6f, 0x04, 0x49, 0xe3, 0x81, 0x2b, 0xee, 0x90, 0x25, 0xf8, 0xc7, 0xaa, 0xd1, 0x40,
    0xcd, 0xb2, 0x9f, 0xee, 0x15, 0x03, 0xab, 0x8a, 0x61, 0xd4, 0xbb, 0xa8, 0xcb, 0xed, 0xf9, 0xb6,
    0xff, 0x4b, 0xa2, 0xc2, 0x14, 0x1a, 0xf4, 0x2d, 0xe7, 0x59, 0xbe, 0xf5, 0x9d, 0x1f, 0xe0, 0x83,
    0x9b, 0xd8, 0x78, 0x7b, 0x51, 0x0e, 0xdb, 0x67, 0xb3, 0xe7, 0x3e, 0xaa, 0x2d, 0xa6, 0x93, 0x10,
    0xe1, 0xd2, 0xe4, 0xce, 0xa9, 0x4c, 0x09, 0x62, 0xcb, 0x6f, 0xb2, 0x87, 0x09, 0xf5, 0x4e, 0x21,
    0xbf, 0x71, 0x3a, 0x34, 0x38, 0x86, 0xa8, 0xc7, 0xe6, 0xdf, 0x11, 0x9c, 0xa5, 0x45, 0x35, 0xf3,
    0x56, 0xb7, 0x4a, 0x8a, 0xf7, 0x11, 0x94, 0xa4, 0x0c, 0xfc, 0x12, 0x85, 0x7a, 0xb3, 0xd3, 0x05,
    0x5a, 0xee, 0x2f, 0x80, 0x94, 0x4f, 0xd7, 0xc6, 0xbf, 0xa2, 0xdc, 0xca, 0xd9, 0x42, 0xc6, 0x0e,
    0x2a, 0xa6, 0x61, 0xda, 0x3e, 0xa4, 0x00, 0x00, 0xc0, 0xaa, 0xb0, 0xa9, 0x49, 0xab, 0x41, 0x8a,
    0x00, 0x01, 0xb3, 0x01, 0xd2, 0x0b, 0x00, 0x00, 0x45, 0x02, 0x63, 0xe2, 0xb1, 0xc4, 0x67, 0xfb,
    0x02, 0x00, 0x00, 0x00, 0x00, 0x04, 0x59, 0x5a,
];
pub const BZ2_SAMPLE: &[u8] = &[
    0x42, 0x5a, 0x68, 0x39, 0x31, 0x41, 0x59, 0x26, 0x53, 0x59, 0xce, 0xa0, 0x3f, 0xf9, 0x00, 0x01,
    0xbd, 0x59, 0x80, 0x00, 0x10, 0x40, 0x00, 0x7f, 0xe0, 0x22, 0x27, 0xde, 0x00, 0x30, 0x00, 0xc3,
    0x03, 0x4a, 0x3d, 0x3f, 0x55, 0x13, 0xff, 0x55, 0x4f, 0x51, 0xa0, 0x00, 0xa0, 0xd1, 0xa3, 0x41,
    0x90, 0x1a, 0x09, 0xaa, 0xa4, 0x6d, 0x40, 0x00, 0xd1, 0x93, 0x37, 0xa6, 0x98, 0x36, 0xdf, 0x93,
    0xcf, 0x3b, 0xae, 0xaa, 0xaa, 0xec, 0xad, 0xaa, 0xa8, 0xab, 0x85, 0x57, 0x0a, 0xa8, 0xab, 0x77,
    0x77, 0xd6, 0x49, 0x55, 0x5e, 0xe4, 0xaa, 0xae, 0x24, 0xaa, 0xae, 0x33, 0x9c, 0xe7, 0x38, 0x00,
    0x31, 0x2a, 0x06, 0xa0, 0x5c, 0xa8, 0x05, 0x86, 0xb2, 0xa0, 0x06, 0x0d, 0x25, 0x40, 0x00, 0xaa,
    0x80, 0x00, 0x00, 0x00, 0x18, 0xc6, 0x59, 0x63, 0x18, 0xc6, 0xb4, 0x35, 0xa1, 0xf6, 0xa1, 0xa5,
    0x43, 0x5a, 0x1c, 0xe8, 0x69, 0x43, 0xb5, 0x0d, 0xa8, 0x7e, 0xa1, 0x9d, 0x0d, 0x68, 0x67, 0x43,
    0x75, 0x0d, 0xa8, 0x72, 0xa1, 0xfc, 0x5d, 0xc9, 0x14, 0xe1, 0x42, 0x43, 0x3a, 0x80, 0xff, 0xe4,
];
pub const ZSTD_SAMPLE: &[u8] = &[
    0x28, 0xb5, 0x2f, 0xfd, 0x04, 0x58, 0x35, 0x05, 0x00, 0x42, 0x05, 0x10, 0x15, 0xa0, 0xa7, 0x39,
    0xe6, 0xe5, 0x6d, 0x3f, 0xc2, 0xeb, 0x3f, 0x98, 0xdd, 0x5a, 0x4b, 0x29, 0x25, 0x8b, 0xfd, 0x50,
    0xc5, 0x03, 0xa4, 0xfc, 0xff, 0xff, 0xff, 0xb6, 0x6d, 0xdb, 0x76, 0xdb, 0xb6, 0x6d, 0x4b, 0x92,
    0x24, 0x49, 0x6e, 0xdb, 0xb6, 0xad, 0x1c, 0x46, 0x71, 0x97, 0x23, 0x44, 0x9d, 0x04, 0x40, 0x75,
    0xd0, 0x20, 0x60, 0x0a, 0x65, 0x0c, 0x82, 0x22, 0x98, 0x74, 0x40, 0x01, 0x3b, 0x20, 0xb0, 0xa3,
    0xd2, 0x01, 0xa0, 0x80, 0x07, 0x32, 0xa0, 0x80, 0x07, 0xb2, 0xa0, 0x80, 0x07, 0x32, 0xa0, 0x80,
    0x07, 0x32, 0x50, 0x80, 0x07, 0x32, 0x50, 0x82, 0x07, 0x32, 0x50, 0x80, 0x07, 0x32, 0x50, 0xc0,
    0x03, 0x32, 0x50, 0xc0, 0x0b, 0x32, 0x50, 0xc0, 0x03, 0x32, 0x50, 0xc0, 0x03, 0x19, 0x50, 0xc0,
    0x03, 0x59, 0x50, 0xc0, 0x13, 0xc8, 0xfa, 0x80, 0xc2, 0x1f, 0x78, 0xfb, 0x82, 0x4c, 0x0f, 0x28,
    0xf9, 0x81, 0x87, 0x2f, 0xc8, 0xee, 0x80, 0x62, 0x1f, 0x78, 0xf5, 0x82, 0x41, 0x5f, 0xae, 0x66,
    0x6b, 0xa9, 0xaf, 0x66, 0xb5, 0xac, 0xaf, 0x66, 0xb5, 0xe4, 0xfa, 0xb2, 0x8a, 0x1d, 0x03, 0x50,
    0x82, 0xf0, 0xe9,
];

pub fn sample_plain() -> Vec<u8> {
    (0..60)
        .flat_map(|i| format!("lunar ota sample line {i}\n").into_bytes())
        .collect()
}

pub fn deflate(data: &[u8]) -> Vec<u8> {
    let mut encoder = DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

struct ZipItem {
    name: String,
    method: u16,
    stored: Vec<u8>,
    size: u64,
    crc: u32,
}

#[derive(Default)]
pub struct ZipBuilder {
    pub zip64: bool,
    pub comment: Vec<u8>,
    items: Vec<ZipItem>,
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = Crc::new();
    crc.update(data);
    crc.sum()
}

impl ZipBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stored(&mut self, name: &str, data: &[u8]) {
        self.items.push(ZipItem {
            name: name.to_string(),
            method: 0,
            stored: data.to_vec(),
            size: data.len() as u64,
            crc: crc32(data),
        });
    }

    pub fn deflated(&mut self, name: &str, data: Vec<u8>) {
        self.items.push(ZipItem {
            name: name.to_string(),
            method: 8,
            stored: deflate(&data),
            size: data.len() as u64,
            crc: crc32(&data),
        });
    }

    pub fn finish(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for item in &self.items {
            let offset = out.len() as u64;
            let name = item.name.as_bytes();
            let csize = item.stored.len() as u64;
            let local_extra: Vec<u8> = if self.zip64 {
                [
                    1u16.to_le_bytes().to_vec(),
                    16u16.to_le_bytes().to_vec(),
                    item.size.to_le_bytes().to_vec(),
                    csize.to_le_bytes().to_vec(),
                ]
                .concat()
            } else {
                vec![0xff, 0xff, 0, 0]
            };
            out.extend(0x0403_4b50u32.to_le_bytes());
            out.extend(45u16.to_le_bytes());
            out.extend(0u16.to_le_bytes());
            out.extend(item.method.to_le_bytes());
            out.extend([0u8; 4]);
            out.extend(item.crc.to_le_bytes());
            let (c32, s32) = if self.zip64 {
                (u32::MAX, u32::MAX)
            } else {
                (csize as u32, item.size as u32)
            };
            out.extend(c32.to_le_bytes());
            out.extend(s32.to_le_bytes());
            out.extend((name.len() as u16).to_le_bytes());
            out.extend((local_extra.len() as u16).to_le_bytes());
            out.extend(name);
            out.extend(&local_extra);
            out.extend(&item.stored);

            central.extend(0x0201_4b50u32.to_le_bytes());
            central.extend(45u16.to_le_bytes());
            central.extend(45u16.to_le_bytes());
            central.extend(0u16.to_le_bytes());
            central.extend(item.method.to_le_bytes());
            central.extend([0u8; 4]);
            central.extend(item.crc.to_le_bytes());
            central.extend(c32.to_le_bytes());
            central.extend(s32.to_le_bytes());
            central.extend((name.len() as u16).to_le_bytes());
            let central_extra: Vec<u8> = if self.zip64 {
                [
                    1u16.to_le_bytes().to_vec(),
                    24u16.to_le_bytes().to_vec(),
                    item.size.to_le_bytes().to_vec(),
                    csize.to_le_bytes().to_vec(),
                    offset.to_le_bytes().to_vec(),
                ]
                .concat()
            } else {
                Vec::new()
            };
            central.extend((central_extra.len() as u16).to_le_bytes());
            central.extend(0u16.to_le_bytes());
            central.extend(0u16.to_le_bytes());
            central.extend(0u16.to_le_bytes());
            central.extend(0u32.to_le_bytes());
            central.extend(if self.zip64 { u32::MAX } else { offset as u32 }.to_le_bytes());
            central.extend(name);
            central.extend(&central_extra);
        }
        let directory_offset = out.len() as u64;
        out.extend(&central);
        let count = self.items.len() as u64;
        if self.zip64 {
            let record_offset = out.len() as u64;
            out.extend(0x0606_4b50u32.to_le_bytes());
            out.extend(44u64.to_le_bytes());
            out.extend(45u16.to_le_bytes());
            out.extend(45u16.to_le_bytes());
            out.extend(0u32.to_le_bytes());
            out.extend(0u32.to_le_bytes());
            out.extend(count.to_le_bytes());
            out.extend(count.to_le_bytes());
            out.extend((central.len() as u64).to_le_bytes());
            out.extend(directory_offset.to_le_bytes());
            out.extend(0x0706_4b50u32.to_le_bytes());
            out.extend(0u32.to_le_bytes());
            out.extend(record_offset.to_le_bytes());
            out.extend(1u32.to_le_bytes());
        }
        out.extend(0x0605_4b50u32.to_le_bytes());
        out.extend([0u8; 4]);
        let (n16, size32, offset32) = if self.zip64 {
            (u16::MAX, u32::MAX, u32::MAX)
        } else {
            (count as u16, central.len() as u32, directory_offset as u32)
        };
        out.extend(n16.to_le_bytes());
        out.extend(n16.to_le_bytes());
        out.extend(size32.to_le_bytes());
        out.extend(offset32.to_le_bytes());
        out.extend((self.comment.len() as u16).to_le_bytes());
        out.extend(&self.comment);
        out
    }
}

pub const SYNTH_BLOCK: u64 = 4;

#[derive(Clone)]
pub struct SynthOp {
    raw_type: u64,
    start_block: u64,
    blocks: u64,
    plain: Vec<u8>,
    data: Vec<u8>,
    tamper_hash: bool,
}

impl SynthOp {
    fn new(raw_type: u64, start_block: u64, plain: Vec<u8>, data: Vec<u8>) -> Self {
        let blocks = (plain.len() as u64).div_ceil(SYNTH_BLOCK);
        Self {
            raw_type,
            start_block,
            blocks,
            plain,
            data,
            tamper_hash: false,
        }
    }

    pub fn replace(start_block: u64, plain: &[u8]) -> Self {
        Self::new(0, start_block, plain.to_vec(), plain.to_vec())
    }

    pub fn bz(start_block: u64) -> Self {
        Self::new(1, start_block, sample_plain(), BZ2_SAMPLE.to_vec())
    }

    pub fn xz(start_block: u64) -> Self {
        Self::new(8, start_block, sample_plain(), XZ_SAMPLE.to_vec())
    }

    pub fn xz_crc64(start_block: u64) -> Self {
        Self::new(8, start_block, sample_plain(), XZ_CRC64_SAMPLE.to_vec())
    }

    pub fn zstd(start_block: u64) -> Self {
        Self::new(14, start_block, sample_plain(), ZSTD_SAMPLE.to_vec())
    }

    pub fn zero(start_block: u64, blocks: u64) -> Self {
        let mut op = Self::new(6, start_block, Vec::new(), Vec::new());
        op.blocks = blocks;
        op
    }

    pub fn discard(start_block: u64, blocks: u64) -> Self {
        let mut op = Self::zero(start_block, blocks);
        op.raw_type = 7;
        op
    }

    pub fn raw(raw_type: u64, start_block: u64, blocks: u64) -> Self {
        let mut op = Self::zero(start_block, blocks);
        op.raw_type = raw_type;
        op
    }

    fn end_block(&self) -> u64 {
        self.start_block + self.blocks
    }
}

struct SynthPartition {
    name: String,
    ops: Vec<SynthOp>,
    tamper_hash: bool,
}

pub struct Synth {
    partitions: Vec<SynthPartition>,
    gap: usize,
    minor: u64,
}

pub struct SynthPayload {
    pub bytes: Vec<u8>,
    pub data_start: u64,
    pub images: BTreeMap<String, Vec<u8>>,
}

impl Synth {
    pub fn new() -> Self {
        Self {
            partitions: Vec::new(),
            gap: 0,
            minor: 0,
        }
    }

    pub fn partition(mut self, name: &str, ops: Vec<SynthOp>) -> Self {
        self.partitions.push(SynthPartition {
            name: name.to_string(),
            ops,
            tamper_hash: false,
        });
        self
    }

    pub fn gap(mut self, gap: usize) -> Self {
        self.gap = gap;
        self
    }

    pub fn minor(mut self, minor: u64) -> Self {
        self.minor = minor;
        self
    }

    pub fn tamper_op_hash(mut self, partition: &str, index: usize) -> Self {
        self.partitions
            .iter_mut()
            .find(|p| p.name == partition)
            .unwrap()
            .ops[index]
            .tamper_hash = true;
        self
    }

    pub fn tamper_partition_hash(mut self, partition: &str) -> Self {
        self.partitions
            .iter_mut()
            .find(|p| p.name == partition)
            .unwrap()
            .tamper_hash = true;
        self
    }

    pub fn build(&self) -> SynthPayload {
        let mut blob = Vec::new();
        let mut manifest = uint(3, SYNTH_BLOCK);
        manifest.extend(uint(12, self.minor));
        let mut images = BTreeMap::new();
        for partition in &self.partitions {
            let blocks = partition
                .ops
                .iter()
                .map(SynthOp::end_block)
                .max()
                .unwrap_or(0);
            let mut image = vec![0u8; (blocks * SYNTH_BLOCK) as usize];
            let mut encoded_ops = Vec::new();
            for op in &partition.ops {
                let at = (op.start_block * SYNTH_BLOCK) as usize;
                image[at..at + op.plain.len()].copy_from_slice(&op.plain);
                let mut encoded = uint(1, op.raw_type);
                if !op.data.is_empty() {
                    encoded.extend(uint(2, blob.len() as u64));
                    encoded.extend(uint(3, op.data.len() as u64));
                }
                encoded.extend(bytes(
                    6,
                    &[uint(1, op.start_block), uint(2, op.blocks)].concat(),
                ));
                if !op.data.is_empty() {
                    let mut digest = Sha256::digest(&op.data).to_vec();
                    if op.tamper_hash {
                        digest[0] ^= 1;
                    }
                    encoded.extend(bytes(8, &digest));
                    blob.extend(&op.data);
                }
                encoded_ops.push(bytes(8, &encoded));
            }
            blob.extend(vec![0xeeu8; self.gap]);
            let mut digest = Sha256::digest(&image).to_vec();
            if partition.tamper_hash {
                digest[0] ^= 1;
            }
            let info = [uint(1, image.len() as u64), bytes(2, &digest)].concat();
            let mut update = bytes(1, partition.name.as_bytes());
            update.extend(bytes(7, &info));
            for op in encoded_ops {
                update.extend(op);
            }
            manifest.extend(bytes(13, &update));
            images.insert(partition.name.clone(), image);
        }
        manifest.extend(uint(14, 1_700_000_000));
        let signature = 10u32;
        let mut out = b"CrAU".to_vec();
        out.extend(2u64.to_be_bytes());
        out.extend((manifest.len() as u64).to_be_bytes());
        out.extend(signature.to_be_bytes());
        out.extend(&manifest);
        out.extend(vec![0x5au8; signature as usize]);
        let data_start = out.len() as u64;
        out.extend(&blob);
        out.extend(vec![0xa5u8; 40]);
        SynthPayload {
            bytes: out,
            data_start,
            images,
        }
    }
}

pub fn synth_zip(payload: &SynthPayload, metadata: &str, zip64: bool) -> Vec<u8> {
    let mut zip = ZipBuilder::new();
    zip.zip64 = zip64;
    zip.stored("payload.bin", &payload.bytes);
    zip.stored("payload_properties.txt", b"FILE_HASH=abc\n");
    zip.deflated(
        "META-INF/com/android/metadata",
        metadata.as_bytes().to_vec(),
    );
    zip.finish()
}

fn take(counter: &AtomicU32) -> bool {
    let mut current = counter.load(Ordering::SeqCst);
    while current > 0 {
        match counter.compare_exchange(current, current - 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
    false
}

struct ServerState {
    data: Vec<u8>,
    stop: AtomicBool,
    ignore_range: AtomicBool,
    shift_range: AtomicBool,
    requests: AtomicU32,
    fail_first: AtomicU32,
    cut_next: AtomicU32,
}

pub struct TestServer {
    addr: std::net::SocketAddr,
    state: Arc<ServerState>,
}

fn serve(mut stream: TcpStream, state: &ServerState, addr: std::net::SocketAddr) {
    let mut request = Vec::new();
    let mut buf = [0u8; 1024];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => request.extend(&buf[..n]),
        }
    }
    let text = String::from_utf8_lossy(&request).into_owned();
    let path = text.split_whitespace().nth(1).unwrap_or("/").to_string();
    state.requests.fetch_add(1, Ordering::SeqCst);
    let respond = |stream: &mut TcpStream, head: &str, body: &[u8]| {
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
    };
    if path == "/missing" {
        respond(
            &mut stream,
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            b"",
        );
        return;
    }
    if path == "/redirect" {
        let head = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://{addr}/ota.zip\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        respond(&mut stream, &head, b"");
        return;
    }
    if take(&state.fail_first) {
        respond(
            &mut stream,
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            b"",
        );
        return;
    }
    let total = state.data.len();
    let range = text.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if !name.eq_ignore_ascii_case("range") {
            return None;
        }
        let (a, b) = value.trim().strip_prefix("bytes=")?.split_once('-')?;
        Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?))
    });
    let (Some((start, end)), false) = (range, state.ignore_range.load(Ordering::SeqCst)) else {
        let head =
            format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n");
        respond(&mut stream, &head, &state.data);
        return;
    };
    let end = end.min(total - 1);
    let body = &state.data[start..=end];
    let shown = if state.shift_range.load(Ordering::SeqCst) {
        start + 1
    } else {
        start
    };
    let head = format!(
        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {shown}-{}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        end + (shown - start),
        body.len()
    );
    if take(&state.cut_next) {
        respond(&mut stream, &head, &body[..body.len() / 2]);
        return;
    }
    respond(&mut stream, &head, body);
}

impl TestServer {
    pub fn start(data: Vec<u8>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(ServerState {
            data,
            stop: AtomicBool::new(false),
            ignore_range: AtomicBool::new(false),
            shift_range: AtomicBool::new(false),
            requests: AtomicU32::new(0),
            fail_first: AtomicU32::new(0),
            cut_next: AtomicU32::new(0),
        });
        let shared = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if shared.stop.load(Ordering::SeqCst) {
                    return;
                }
                if let Ok(stream) = stream {
                    let shared = Arc::clone(&shared);
                    std::thread::spawn(move || serve(stream, &shared, addr));
                }
            }
        });
        Self { addr, state }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    pub fn ignore_range(&self) {
        self.state.ignore_range.store(true, Ordering::SeqCst);
    }

    pub fn shift_range(&self) {
        self.state.shift_range.store(true, Ordering::SeqCst);
    }

    pub fn fail_next(&self, count: u32) {
        self.state.fail_first.store(count, Ordering::SeqCst);
    }

    pub fn cut_next(&self, count: u32) {
        self.state.cut_next.store(count, Ordering::SeqCst);
    }

    pub fn requests(&self) -> u32 {
        self.state.requests.load(Ordering::SeqCst)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
    }
}
