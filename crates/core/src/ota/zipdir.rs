// SPDX-License-Identifier: Apache-2.0
use std::io::Read;

use anyhow::{Context, Result, bail};
use flate2::read::DeflateDecoder;

use super::range::{RangeSource, read_range};

const EOCD_SIGNATURE: u32 = 0x0605_4b50;
const EOCD_LEN: u64 = 22;
const ZIP64_LOCATOR_SIGNATURE: u32 = 0x0706_4b50;
const ZIP64_LOCATOR_LEN: u64 = 20;
const ZIP64_EOCD_SIGNATURE: u32 = 0x0606_4b50;
const ZIP64_EOCD_LEN: u64 = 56;
const CENTRAL_SIGNATURE: u32 = 0x0201_4b50;
const CENTRAL_LEN: usize = 46;
const LOCAL_SIGNATURE: u32 = 0x0403_4b50;
const LOCAL_LEN: u64 = 30;
const ZIP64_EXTRA_ID: u16 = 0x0001;
const MAX_COMMENT: u64 = 65535;
const MAX_DIRECTORY: u64 = 64 * 1024 * 1024;
const FLAG_ENCRYPTED: u16 = 1;

pub const METHOD_STORED: u16 = 0;
pub const METHOD_DEFLATE: u16 = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZipEntry {
    pub name: String,
    pub method: u16,
    pub flags: u16,
    pub compressed_size: u64,
    pub size: u64,
    pub local_offset: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZipDirectory {
    pub entries: Vec<ZipEntry>,
    pub zip64: bool,
}

impl ZipDirectory {
    pub fn find(&self, name: &str) -> Option<&ZipEntry> {
        self.entries.iter().find(|entry| entry.name == name)
    }
}

fn u16_at(data: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(data[at..at + 2].try_into().expect("two bytes"))
}

fn u32_at(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().expect("four bytes"))
}

fn u64_at(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().expect("eight bytes"))
}

struct Eocd {
    entries: u64,
    directory_size: u64,
    directory_offset: u64,
    zip64: bool,
}

fn find_eocd(source: &dyn RangeSource) -> Result<(Eocd, u64)> {
    let size = source.size();
    if size < EOCD_LEN {
        bail!("the file is too small to be a zip archive ({size} bytes)");
    }
    let tail_len = size.min(EOCD_LEN + MAX_COMMENT + ZIP64_LOCATOR_LEN);
    let tail_start = size - tail_len;
    let tail = read_range(source, tail_start, tail_len)?;
    let last = (tail_len - EOCD_LEN) as usize;
    let position = (0..=last).rev().find(|&at| {
        u32_at(&tail, at) == EOCD_SIGNATURE
            && at as u64 + EOCD_LEN + u64::from(u16_at(&tail, at + 20)) == tail_len
    });
    let Some(at) = position else {
        bail!("no end of central directory record: this is not a zip archive");
    };
    let record = &tail[at..];
    let disk = u16_at(record, 4);
    let directory_disk = u16_at(record, 6);
    let entries = u64::from(u16_at(record, 10));
    let directory_size = u64::from(u32_at(record, 12));
    let directory_offset = u64::from(u32_at(record, 16));
    if disk != 0 && disk != 0xffff || directory_disk != 0 && directory_disk != 0xffff {
        bail!("multi-disk zip archives are not supported");
    }
    let eocd_offset = tail_start + at as u64;
    let saturated = u16_at(record, 10) == 0xffff
        || u32_at(record, 12) == 0xffff_ffff
        || u32_at(record, 16) == 0xffff_ffff;
    if !saturated {
        return Ok((
            Eocd {
                entries,
                directory_size,
                directory_offset,
                zip64: false,
            },
            eocd_offset,
        ));
    }
    if eocd_offset < ZIP64_LOCATOR_LEN {
        bail!("the zip archive needs ZIP64 but has no ZIP64 locator");
    }
    let locator = read_range(source, eocd_offset - ZIP64_LOCATOR_LEN, ZIP64_LOCATOR_LEN)?;
    if u32_at(&locator, 0) != ZIP64_LOCATOR_SIGNATURE {
        bail!("the zip archive needs ZIP64 but has no ZIP64 locator");
    }
    if u32_at(&locator, 16) > 1 {
        bail!("multi-disk zip archives are not supported");
    }
    let record_offset = u64_at(&locator, 8);
    if record_offset
        .checked_add(ZIP64_EOCD_LEN)
        .is_none_or(|end| end > size)
    {
        bail!("the ZIP64 end of central directory record is outside the file");
    }
    let record = read_range(source, record_offset, ZIP64_EOCD_LEN)?;
    if u32_at(&record, 0) != ZIP64_EOCD_SIGNATURE {
        bail!("bad ZIP64 end of central directory signature");
    }
    Ok((
        Eocd {
            entries: u64_at(&record, 32),
            directory_size: u64_at(&record, 40),
            directory_offset: u64_at(&record, 48),
            zip64: true,
        },
        eocd_offset,
    ))
}

fn zip64_extra(extra: &[u8]) -> Option<&[u8]> {
    let mut rest = extra;
    while rest.len() >= 4 {
        let id = u16_at(rest, 0);
        let len = usize::from(u16_at(rest, 2));
        let body = rest.get(4..4 + len)?;
        if id == ZIP64_EXTRA_ID {
            return Some(body);
        }
        rest = &rest[4 + len..];
    }
    None
}

pub fn read_directory(source: &dyn RangeSource) -> Result<ZipDirectory> {
    let (eocd, eocd_offset) = find_eocd(source)?;
    if eocd.directory_size > MAX_DIRECTORY {
        bail!(
            "the central directory is implausibly large ({} bytes)",
            eocd.directory_size
        );
    }
    if eocd
        .directory_offset
        .checked_add(eocd.directory_size)
        .is_none_or(|end| end > eocd_offset)
    {
        bail!("the central directory is outside the file");
    }
    let data = read_range(source, eocd.directory_offset, eocd.directory_size)?;
    let mut entries = Vec::new();
    let mut at = 0usize;
    for _ in 0..eocd.entries {
        let header = data
            .get(at..at + CENTRAL_LEN)
            .context("the central directory is truncated")?;
        if u32_at(header, 0) != CENTRAL_SIGNATURE {
            bail!("bad central directory entry signature");
        }
        let flags = u16_at(header, 8);
        let method = u16_at(header, 10);
        let mut compressed_size = u64::from(u32_at(header, 20));
        let mut size = u64::from(u32_at(header, 24));
        let name_len = usize::from(u16_at(header, 28));
        let extra_len = usize::from(u16_at(header, 30));
        let comment_len = usize::from(u16_at(header, 32));
        let mut local_offset = u64::from(u32_at(header, 42));
        let name_at = at + CENTRAL_LEN;
        let extra_at = name_at + name_len;
        let end = extra_at + extra_len + comment_len;
        let variable = data
            .get(name_at..end)
            .context("the central directory is truncated")?;
        let name = String::from_utf8_lossy(&variable[..name_len]).into_owned();
        let extra = &variable[name_len..name_len + extra_len];
        let needs_zip64 =
            size == 0xffff_ffff || compressed_size == 0xffff_ffff || local_offset == 0xffff_ffff;
        if needs_zip64 {
            let mut body = zip64_extra(extra).with_context(|| {
                format!("{name}: sizes are saturated but there is no ZIP64 extra field")
            })?;
            let mut take = |field: &mut u64, saturated: bool| -> Result<()> {
                if saturated {
                    let value = body
                        .get(..8)
                        .with_context(|| format!("{name}: the ZIP64 extra field is too short"))?;
                    *field = u64::from_le_bytes(value.try_into().expect("eight bytes"));
                    body = &body[8..];
                }
                Ok(())
            };
            let (size_saturated, compressed_saturated, offset_saturated) = (
                size == 0xffff_ffff,
                compressed_size == 0xffff_ffff,
                local_offset == 0xffff_ffff,
            );
            take(&mut size, size_saturated)?;
            take(&mut compressed_size, compressed_saturated)?;
            take(&mut local_offset, offset_saturated)?;
        }
        entries.push(ZipEntry {
            name,
            method,
            flags,
            compressed_size,
            size,
            local_offset,
        });
        at = end;
    }
    Ok(ZipDirectory {
        entries,
        zip64: eocd.zip64,
    })
}

pub fn data_start(source: &dyn RangeSource, entry: &ZipEntry) -> Result<u64> {
    if entry.flags & FLAG_ENCRYPTED != 0 {
        bail!("{} is encrypted", entry.name);
    }
    let header = read_range(source, entry.local_offset, LOCAL_LEN)
        .with_context(|| format!("cannot read the local header of {}", entry.name))?;
    if u32_at(&header, 0) != LOCAL_SIGNATURE {
        bail!("bad local file header signature for {}", entry.name);
    }
    let start = entry.local_offset
        + LOCAL_LEN
        + u64::from(u16_at(&header, 26))
        + u64::from(u16_at(&header, 28));
    if start
        .checked_add(entry.compressed_size)
        .is_none_or(|end| end > source.size())
    {
        bail!(
            "the data of {} reaches past the end of the file",
            entry.name
        );
    }
    Ok(start)
}

pub fn read_entry(source: &dyn RangeSource, entry: &ZipEntry, limit: u64) -> Result<Vec<u8>> {
    if entry.size > limit {
        bail!("{} is too large ({} bytes)", entry.name, entry.size);
    }
    let start = data_start(source, entry)?;
    let raw = read_range(source, start, entry.compressed_size)?;
    match entry.method {
        METHOD_STORED => Ok(raw),
        METHOD_DEFLATE => {
            let mut out = Vec::new();
            DeflateDecoder::new(raw.as_slice())
                .take(entry.size + 1)
                .read_to_end(&mut out)
                .with_context(|| format!("cannot inflate {}", entry.name))?;
            if out.len() as u64 != entry.size {
                bail!("{} inflated to an unexpected size", entry.name);
            }
            Ok(out)
        }
        method => bail!(
            "{} uses unsupported compression method {method}",
            entry.name
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ota::range::MemorySource;
    use crate::ota::testutil::ZipBuilder;

    #[test]
    fn finds_stored_and_deflated_entries() {
        let mut builder = ZipBuilder::new();
        builder.stored("payload.bin", b"0123456789");
        builder.deflated(
            "META-INF/com/android/metadata",
            b"pre-device=aurora\n".repeat(20),
        );
        let bytes = builder.finish();
        let source = MemorySource::new(bytes.clone());
        let directory = read_directory(&source).unwrap();
        assert!(!directory.zip64);
        assert_eq!(directory.entries.len(), 2);
        let payload = directory.find("payload.bin").unwrap();
        assert_eq!(payload.method, METHOD_STORED);
        let start = data_start(&source, payload).unwrap();
        assert_eq!(&bytes[start as usize..start as usize + 10], b"0123456789");
        let meta = directory.find("META-INF/com/android/metadata").unwrap();
        assert_eq!(meta.method, METHOD_DEFLATE);
        assert_eq!(
            read_entry(&source, meta, 1 << 20).unwrap(),
            b"pre-device=aurora\n".repeat(20)
        );
    }

    #[test]
    fn zip64_archives_are_read() {
        let mut builder = ZipBuilder::new();
        builder.zip64 = true;
        builder.stored("a.txt", b"hello");
        builder.stored("payload.bin", &[7u8; 5000]);
        builder.comment = b"a comment".to_vec();
        let bytes = builder.finish();
        let source = MemorySource::new(bytes.clone());
        let directory = read_directory(&source).unwrap();
        assert!(directory.zip64);
        let payload = directory.find("payload.bin").unwrap();
        assert_eq!(payload.size, 5000);
        let start = data_start(&source, payload).unwrap() as usize;
        assert_eq!(&bytes[start..start + 5000], &[7u8; 5000][..]);
        assert_eq!(
            read_entry(&source, directory.find("a.txt").unwrap(), 100).unwrap(),
            b"hello"
        );
    }

    #[test]
    fn archives_with_a_prefix_comment_and_long_names() {
        let mut builder = ZipBuilder::new();
        builder.comment = vec![b'z'; 3000];
        builder.stored(&"d/".repeat(40), b"");
        builder.stored("payload.bin", b"abc");
        let source = MemorySource::new(builder.finish());
        let directory = read_directory(&source).unwrap();
        assert_eq!(directory.entries.len(), 2);
    }

    #[test]
    fn garbage_is_rejected() {
        let source = MemorySource::new(vec![0u8; 100]);
        assert!(read_directory(&source).is_err());
        let source = MemorySource::new(vec![0u8; 10]);
        assert!(read_directory(&source).is_err());
        let mut builder = ZipBuilder::new();
        builder.stored("payload.bin", b"abc");
        let mut bytes = builder.finish();
        let len = bytes.len();
        bytes[len - 6..len - 2].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(read_directory(&MemorySource::new(bytes)).is_err());
    }
}
