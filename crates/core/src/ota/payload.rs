// SPDX-License-Identifier: Apache-2.0
use anyhow::{Context, Result, bail};
use serde::Serialize;

use super::proto::{Reader, Value, expect_bytes, expect_varint};
use super::range::{RangeSource, read_range};

pub const MAGIC: &[u8; 4] = b"CrAU";
pub const HEADER_LEN: u64 = 24;
const SUPPORTED_VERSION: u64 = 2;
const MAX_MANIFEST: u64 = 256 * 1024 * 1024;
const DEFAULT_BLOCK_SIZE: u32 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OpKind {
    Replace,
    ReplaceBz,
    ReplaceXz,
    ReplaceZstd,
    Zero,
    Discard,
}

impl OpKind {
    pub fn from_raw(raw: u64) -> Option<Self> {
        match raw {
            0 => Some(OpKind::Replace),
            1 => Some(OpKind::ReplaceBz),
            6 => Some(OpKind::Zero),
            7 => Some(OpKind::Discard),
            8 => Some(OpKind::ReplaceXz),
            14 => Some(OpKind::ReplaceZstd),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            OpKind::Replace => "replace",
            OpKind::ReplaceBz => "bz",
            OpKind::ReplaceXz => "xz",
            OpKind::ReplaceZstd => "zstd",
            OpKind::Zero => "zero",
            OpKind::Discard => "discard",
        }
    }

    pub fn has_data(self) -> bool {
        !matches!(self, OpKind::Zero | OpKind::Discard)
    }
}

pub fn raw_op_name(raw: u64) -> String {
    match raw {
        2 => "MOVE".to_string(),
        3 => "BSDIFF".to_string(),
        4 => "SOURCE_COPY".to_string(),
        5 => "SOURCE_BSDIFF".to_string(),
        9 => "PUFFDIFF".to_string(),
        10 => "BROTLI_BSDIFF".to_string(),
        11 => "ZUCCHINI".to_string(),
        12 => "LZ4DIFF_BSDIFF".to_string(),
        13 => "LZ4DIFF_PUFFDIFF".to_string(),
        other => format!("operation type {other}"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    pub start_block: u64,
    pub num_blocks: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operation {
    pub raw_type: u64,
    pub data_offset: u64,
    pub data_length: u64,
    pub dst_extents: Vec<Extent>,
    pub data_sha256: Vec<u8>,
}

impl Operation {
    pub fn kind(&self) -> Option<OpKind> {
        OpKind::from_raw(self.raw_type)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionUpdate {
    pub name: String,
    pub size: Option<u64>,
    pub hash: Vec<u8>,
    pub version: Option<String>,
    pub operations: Vec<Operation>,
}

impl PartitionUpdate {
    pub fn unsupported_operations(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .operations
            .iter()
            .filter(|op| op.kind().is_none())
            .map(|op| raw_op_name(op.raw_type))
            .collect();
        names.sort();
        names.dedup();
        names
    }

    pub fn data_bytes(&self) -> u64 {
        self.operations
            .iter()
            .filter(|op| op.kind().is_none_or(OpKind::has_data))
            .map(|op| op.data_length)
            .sum()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub block_size: u32,
    pub minor_version: u32,
    pub partial_update: bool,
    pub max_timestamp: Option<i64>,
    pub security_patch_level: Option<String>,
    pub partitions: Vec<PartitionUpdate>,
}

impl Manifest {
    pub fn partition(&self, name: &str) -> Option<&PartitionUpdate> {
        self.partitions.iter().find(|p| p.name == name)
    }
}

fn string(value: Value<'_>, field: &str) -> Result<String> {
    String::from_utf8(expect_bytes(value, field)?.to_vec())
        .map_err(|_| anyhow::anyhow!("protobuf: {field} is not UTF-8"))
}

fn parse_extent(data: &[u8]) -> Result<Extent> {
    let mut extent = Extent {
        start_block: 0,
        num_blocks: 0,
    };
    let mut reader = Reader::new(data);
    while let Some((number, value)) = reader.next_field()? {
        match number {
            1 => extent.start_block = expect_varint(value, "Extent.start_block")?,
            2 => extent.num_blocks = expect_varint(value, "Extent.num_blocks")?,
            _ => {}
        }
    }
    Ok(extent)
}

fn parse_operation(data: &[u8]) -> Result<Operation> {
    let mut raw_type = None;
    let mut op = Operation {
        raw_type: 0,
        data_offset: 0,
        data_length: 0,
        dst_extents: Vec::new(),
        data_sha256: Vec::new(),
    };
    let mut reader = Reader::new(data);
    while let Some((number, value)) = reader.next_field()? {
        match number {
            1 => raw_type = Some(expect_varint(value, "InstallOperation.type")?),
            2 => op.data_offset = expect_varint(value, "InstallOperation.data_offset")?,
            3 => op.data_length = expect_varint(value, "InstallOperation.data_length")?,
            6 => op.dst_extents.push(parse_extent(expect_bytes(
                value,
                "InstallOperation.dst_extents",
            )?)?),
            8 => {
                op.data_sha256 = expect_bytes(value, "InstallOperation.data_sha256_hash")?.to_vec()
            }
            _ => {}
        }
    }
    op.raw_type = raw_type.context("an install operation has no type")?;
    Ok(op)
}

fn parse_partition_info(data: &[u8]) -> Result<(Option<u64>, Vec<u8>)> {
    let mut size = None;
    let mut hash = Vec::new();
    let mut reader = Reader::new(data);
    while let Some((number, value)) = reader.next_field()? {
        match number {
            1 => size = Some(expect_varint(value, "PartitionInfo.size")?),
            2 => hash = expect_bytes(value, "PartitionInfo.hash")?.to_vec(),
            _ => {}
        }
    }
    Ok((size, hash))
}

fn parse_partition(data: &[u8]) -> Result<PartitionUpdate> {
    let mut name = None;
    let mut update = PartitionUpdate {
        name: String::new(),
        size: None,
        hash: Vec::new(),
        version: None,
        operations: Vec::new(),
    };
    let mut reader = Reader::new(data);
    while let Some((number, value)) = reader.next_field()? {
        match number {
            1 => name = Some(string(value, "PartitionUpdate.partition_name")?),
            7 => {
                (update.size, update.hash) = parse_partition_info(expect_bytes(
                    value,
                    "PartitionUpdate.new_partition_info",
                )?)?
            }
            8 => update.operations.push(parse_operation(expect_bytes(
                value,
                "PartitionUpdate.operations",
            )?)?),
            17 => update.version = Some(string(value, "PartitionUpdate.version")?),
            _ => {}
        }
    }
    update.name = name.context("a partition update has no name")?;
    Ok(update)
}

pub fn parse_manifest(data: &[u8]) -> Result<Manifest> {
    let mut manifest = Manifest {
        block_size: DEFAULT_BLOCK_SIZE,
        minor_version: 0,
        partial_update: false,
        max_timestamp: None,
        security_patch_level: None,
        partitions: Vec::new(),
    };
    let mut reader = Reader::new(data);
    while let Some((number, value)) = reader.next_field()? {
        match number {
            3 => {
                manifest.block_size = u32::try_from(expect_varint(value, "block_size")?)
                    .context("block_size is too large")?
            }
            12 => {
                manifest.minor_version = u32::try_from(expect_varint(value, "minor_version")?)
                    .context("minor_version is too large")?
            }
            13 => manifest
                .partitions
                .push(parse_partition(expect_bytes(value, "partitions")?)?),
            14 => manifest.max_timestamp = Some(expect_varint(value, "max_timestamp")? as i64),
            16 => manifest.partial_update = expect_varint(value, "partial_update")? != 0,
            18 => manifest.security_patch_level = Some(string(value, "security_patch_level")?),
            _ => {}
        }
    }
    if manifest.block_size == 0 || !manifest.block_size.is_power_of_two() {
        bail!(
            "the manifest has an invalid block size {}",
            manifest.block_size
        );
    }
    if manifest.partitions.is_empty() {
        bail!("the manifest lists no partitions");
    }
    Ok(manifest)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PayloadHeader {
    pub manifest_size: u64,
    pub metadata_signature_size: u32,
}

impl PayloadHeader {
    pub fn data_start(&self) -> u64 {
        HEADER_LEN + self.manifest_size + u64::from(self.metadata_signature_size)
    }
}

pub fn parse_header(data: &[u8]) -> Result<PayloadHeader> {
    if data.len() < HEADER_LEN as usize || &data[..4] != MAGIC {
        bail!("payload.bin does not start with the CrAU magic");
    }
    let version = u64::from_be_bytes(data[4..12].try_into().expect("eight bytes"));
    if version != SUPPORTED_VERSION {
        bail!("unsupported payload version {version} (only version {SUPPORTED_VERSION})");
    }
    let manifest_size = u64::from_be_bytes(data[12..20].try_into().expect("eight bytes"));
    let metadata_signature_size = u32::from_be_bytes(data[20..24].try_into().expect("four bytes"));
    if manifest_size == 0 || manifest_size > MAX_MANIFEST {
        bail!("implausible manifest size {manifest_size}");
    }
    Ok(PayloadHeader {
        manifest_size,
        metadata_signature_size,
    })
}

pub struct Payload {
    pub header: PayloadHeader,
    pub manifest: Manifest,
    pub manifest_bytes: Vec<u8>,
}

pub fn read_payload(
    source: &dyn RangeSource,
    payload_offset: u64,
    payload_size: u64,
) -> Result<Payload> {
    if payload_size < HEADER_LEN {
        bail!("payload.bin is too small ({payload_size} bytes)");
    }
    let header = parse_header(&read_range(source, payload_offset, HEADER_LEN)?)?;
    if header.data_start() > payload_size {
        bail!("the payload header claims more metadata than the file has");
    }
    let manifest_bytes = read_range(source, payload_offset + HEADER_LEN, header.manifest_size)?;
    let manifest = parse_manifest(&manifest_bytes)?;
    Ok(Payload {
        header,
        manifest,
        manifest_bytes,
    })
}

pub fn extents_bytes(extents: &[Extent], block_size: u32) -> Result<u64> {
    extents.iter().try_fold(0u64, |total, extent| {
        extent
            .num_blocks
            .checked_mul(u64::from(block_size))
            .and_then(|bytes| total.checked_add(bytes))
            .context("extent size overflows")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ota::testutil::{Synth, SynthOp};

    #[test]
    fn manifest_round_trip() {
        let synth = Synth::new()
            .partition("boot", vec![SynthOp::replace(0, b"abcd")])
            .partition(
                "vendor_dlkm",
                vec![SynthOp::zero(0, 2), SynthOp::replace(2, b"efgh")],
            );
        let payload = synth.build();
        let header = parse_header(&payload.bytes).unwrap();
        assert_eq!(header.data_start(), payload.data_start);
        let manifest = parse_manifest(
            &payload.bytes[HEADER_LEN as usize..(HEADER_LEN + header.manifest_size) as usize],
        )
        .unwrap();
        assert_eq!(manifest.block_size, 4);
        assert_eq!(manifest.partitions.len(), 2);
        let boot = manifest.partition("boot").unwrap();
        assert_eq!(boot.operations.len(), 1);
        assert_eq!(boot.operations[0].kind(), Some(OpKind::Replace));
        assert_eq!(boot.operations[0].data_length, 4);
        assert_eq!(boot.operations[0].data_sha256.len(), 32);
        assert_eq!(boot.size, Some(4));
        assert_eq!(boot.hash.len(), 32);
        let vendor = manifest.partition("vendor_dlkm").unwrap();
        assert_eq!(vendor.data_bytes(), 4);
        assert_eq!(vendor.operations[0].kind(), Some(OpKind::Zero));
        assert!(vendor.unsupported_operations().is_empty());
    }

    #[test]
    fn incremental_operations_are_named() {
        let synth = Synth::new().partition(
            "system",
            vec![
                SynthOp::raw(4, 0, 1),
                SynthOp::raw(5, 1, 1),
                SynthOp::raw(9, 2, 1),
            ],
        );
        let payload = synth.build();
        let header = parse_header(&payload.bytes).unwrap();
        let manifest = parse_manifest(
            &payload.bytes[HEADER_LEN as usize..(HEADER_LEN + header.manifest_size) as usize],
        )
        .unwrap();
        assert_eq!(
            manifest
                .partition("system")
                .unwrap()
                .unsupported_operations(),
            vec!["PUFFDIFF", "SOURCE_BSDIFF", "SOURCE_COPY"]
        );
    }

    #[test]
    fn header_checks() {
        let payload = Synth::new()
            .partition("boot", vec![SynthOp::replace(0, b"abcd")])
            .build();
        let mut bad = payload.bytes.clone();
        bad[0] = b'X';
        assert!(parse_header(&bad).is_err());
        let mut bad = payload.bytes.clone();
        bad[11] = 1;
        assert!(
            parse_header(&bad)
                .unwrap_err()
                .to_string()
                .contains("version")
        );
        assert!(parse_header(&payload.bytes[..10]).is_err());
        let mut bad = payload.bytes.clone();
        bad[12..20].copy_from_slice(&u64::MAX.to_be_bytes());
        assert!(parse_header(&bad).is_err());
    }

    #[test]
    fn manifest_without_partitions_is_rejected() {
        assert!(parse_manifest(&crate::ota::proto::encode::uint(3, 4096)).is_err());
        assert!(parse_manifest(&[]).is_err());
    }
}
