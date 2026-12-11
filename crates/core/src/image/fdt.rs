// SPDX-License-Identifier: Apache-2.0
//! A minimal reader for flattened device trees (FDT, the `.dtb` format) and for the AOSP `dtbo`
//! image that wraps several of them. It reads only what a module set records: the `model` of the
//! root node and every `compatible` string. Damaged input is an error, never a panic, and the
//! work and memory one image can cost are bounded.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;

use anyhow::{Context, Result, bail};
use flate2::read::ZlibDecoder;

use crate::image::compress::{self, Compression};

pub const FDT_MAGIC: u32 = 0xd00d_feed;
pub const DT_TABLE_MAGIC: u32 = 0xd7b7_ab1e;
const FDT_HEADER_SIZE: usize = 40;
const FDT_MIN_VERSION: u32 = 16;
const FDT_BEGIN_NODE: u32 = 1;
const FDT_END_NODE: u32 = 2;
const FDT_PROP: u32 = 3;
const FDT_NOP: u32 = 4;
const FDT_END: u32 = 9;
const DT_TABLE_HEADER_SIZE: usize = 32;
const DT_TABLE_ENTRY_SIZE: usize = 32;
/// Low four bits of the entry flags of a version 1 dt table: 0 none, 1 zlib, 2 gzip.
const DT_COMPRESSION_MASK: u32 = 0xf;
const DT_COMPRESSION_ZLIB: u32 = 1;
const DT_COMPRESSION_GZIP: u32 = 2;
/// Expanded size allowed for one compressed overlay.
const DT_ENTRY_LIMIT: usize = 16 << 20;
/// Bytes the compressed overlays of one dtbo image may add up to once expanded.
pub const DT_TOTAL_LIMIT: usize = 64 << 20;
/// `compatible` strings one summary may read, counting repeats (real firmware: a few thousand).
pub const MAX_STRINGS: usize = 1 << 20;
/// Bytes of distinct `compatible` strings one summary may keep.
pub const MAX_STRING_BYTES: usize = 16 << 20;
/// Device trees one summary may hold (real firmware: a few dozen).
pub const MAX_TREES: usize = 4096;

/// What a module set records of one device tree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tree {
    /// The `model` property of the root node
    pub model: Option<String>,
    /// Every string of every `compatible` property, in the order of the structure block
    pub compatible: Vec<String>,
}

fn be32(data: &[u8], offset: usize) -> Result<u32> {
    let bytes = offset
        .checked_add(4)
        .and_then(|end| data.get(offset..end))
        .with_context(|| format!("device tree is truncated at offset {offset}"))?;
    Ok(u32::from_be_bytes(bytes.try_into().expect("4 bytes")))
}

fn align4(value: usize) -> Option<usize> {
    value.checked_add(3).map(|v| v & !3)
}

fn range(data: &[u8], offset: usize, size: usize, what: &str) -> Result<std::ops::Range<usize>> {
    let end = offset
        .checked_add(size)
        .filter(|end| *end <= data.len())
        .with_context(|| {
            format!(
                "device tree {what} ({size} bytes at {offset}) lies outside its {} bytes",
                data.len()
            )
        })?;
    Ok(offset..end)
}

/// The NUL-terminated bytes at `offset`, without the NUL.
fn c_bytes<'a>(block: &'a [u8], offset: usize, what: &str) -> Result<&'a [u8]> {
    let rest = block
        .get(offset..)
        .with_context(|| format!("device tree {what} offset {offset} is outside its block"))?;
    let end = rest
        .iter()
        .position(|b| *b == 0)
        .with_context(|| format!("device tree {what} at {offset} is not terminated"))?;
    Ok(&rest[..end])
}

fn string_list(value: &[u8]) -> impl Iterator<Item = &[u8]> {
    let value = value.strip_suffix(&[0]).unwrap_or(value);
    value.split(|b| *b == 0).filter(|s| !s.is_empty())
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// One device tree as a module set records it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeSummary {
    /// Position of the tree in its image: the order in a DTB section, the entry of a dtbo table
    pub index: usize,
    /// The `model` property of the root node
    pub model: Option<String>,
    /// The `compatible` strings of all nodes, sorted, each once
    pub compatible: BTreeSet<String>,
}

/// Device trees read one at a time, each kept only as its root `model` and its distinct
/// `compatible` strings. The strings read, the bytes kept and the trees are bounded.
#[derive(Debug, Clone)]
pub struct Summary {
    pub trees: Vec<TreeSummary>,
    read: usize,
    kept: usize,
    max_strings: usize,
    max_bytes: usize,
    total_limit: usize,
}

impl Default for Summary {
    fn default() -> Self {
        Self::with_limits(MAX_STRINGS, MAX_STRING_BYTES, DT_TOTAL_LIMIT)
    }
}

impl Summary {
    pub fn with_limits(max_strings: usize, max_bytes: usize, total_limit: usize) -> Self {
        Self {
            trees: Vec::new(),
            read: 0,
            kept: 0,
            max_strings,
            max_bytes,
            total_limit,
        }
    }

    /// Reads one FDT, recorded at `index`.
    pub fn add_tree(&mut self, data: &[u8], index: usize) -> Result<()> {
        if self.trees.len() >= MAX_TREES {
            bail!("the images hold more than {MAX_TREES} device trees");
        }
        let mut compatible = BTreeSet::new();
        let (read, kept) = (&mut self.read, &mut self.kept);
        let (max_strings, max_bytes) = (self.max_strings, self.max_bytes);
        let model = parse_with(data, &mut |bytes| {
            *read += 1;
            if *read > max_strings {
                bail!("the device trees hold more than {max_strings} compatible strings");
            }
            let value = text(bytes);
            if !compatible.contains(&value) {
                *kept += value.len();
                if *kept > max_bytes {
                    bail!("the compatible strings of the device trees exceed {max_bytes} bytes");
                }
                compatible.insert(value);
            }
            Ok(())
        })?;
        self.trees.push(TreeSummary {
            index,
            model,
            compatible,
        });
        Ok(())
    }

    /// Reads the DTB section of a vendor boot image: FDTs written back to back (indexed in that
    /// order), or an AOSP dtbo image (indexed by entry); both layouts are in use.
    pub fn add_section(&mut self, data: &[u8]) -> Result<()> {
        if data.starts_with(&DT_TABLE_MAGIC.to_be_bytes()) {
            return self.add_dtbo(data);
        }
        for (index, tree) in split_concatenated(data)?.into_iter().enumerate() {
            self.add_tree(tree, index)
                .with_context(|| format!("cannot read device tree {index}"))?;
        }
        Ok(())
    }

    /// Reads every overlay of an AOSP dtbo image, indexed by entry.
    pub fn add_dtbo(&mut self, data: &[u8]) -> Result<()> {
        let limit = self.total_limit;
        for_each_dtbo_entry(data, limit, &mut |index, entry| {
            self.add_tree(entry, index)
                .with_context(|| format!("cannot read dtbo entry {index}"))
        })
    }
}

/// The size of the FDT at the start of `data`, from its header.
pub fn total_size(data: &[u8]) -> Result<usize> {
    let magic = be32(data, 0)?;
    if magic != FDT_MAGIC {
        bail!("not a device tree (magic {magic:#010x}, expected {FDT_MAGIC:#010x})");
    }
    let size = be32(data, 4)? as usize;
    if size < FDT_HEADER_SIZE || size > data.len() {
        bail!(
            "device tree total size {size} does not fit the {} bytes available",
            data.len()
        );
    }
    Ok(size)
}

/// Reads the root `model` and every `compatible` string of one FDT, in the order of the tree.
pub fn parse(data: &[u8]) -> Result<Tree> {
    let mut compatible = Vec::new();
    let model = parse_with(data, &mut |bytes| {
        compatible.push(text(bytes));
        Ok(())
    })?;
    Ok(Tree { model, compatible })
}

/// Walks one FDT, giving every `compatible` string to `sink`; returns the root `model`.
fn parse_with(data: &[u8], sink: &mut dyn FnMut(&[u8]) -> Result<()>) -> Result<Option<String>> {
    let size = total_size(data)?;
    let data = &data[..size];
    let off_struct = be32(data, 8)? as usize;
    let off_strings = be32(data, 12)? as usize;
    let version = be32(data, 20)?;
    if version < FDT_MIN_VERSION {
        bail!("device tree version {version} is not supported (only {FDT_MIN_VERSION} and later)");
    }
    let (size_strings, size_struct) = if version >= 17 {
        (be32(data, 32)? as usize, be32(data, 36)? as usize)
    } else {
        (
            size.saturating_sub(off_strings),
            size.saturating_sub(off_struct),
        )
    };
    if off_struct < FDT_HEADER_SIZE || off_strings < FDT_HEADER_SIZE {
        bail!("device tree blocks overlap its header");
    }
    let strings = &data[range(data, off_strings, size_strings, "strings block")?];
    let structure = &data[range(data, off_struct, size_struct, "structure block")?];
    walk(structure, strings, sink)
}

fn walk(
    structure: &[u8],
    strings: &[u8],
    sink: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<Option<String>> {
    let mut model = None;
    let mut depth = 0usize;
    let mut offset = 0usize;
    loop {
        let token =
            be32(structure, offset).context("device tree structure block ends before FDT_END")?;
        offset += 4;
        match token {
            FDT_BEGIN_NODE => {
                let name = c_bytes(structure, offset, "node name")?;
                offset = align4(offset + name.len() + 1).context("device tree is too large")?;
                depth += 1;
            }
            FDT_END_NODE => {
                depth = depth
                    .checked_sub(1)
                    .context("device tree closes more nodes than it opens")?;
            }
            FDT_PROP => {
                if depth == 0 {
                    bail!("device tree has a property outside any node");
                }
                let len = be32(structure, offset)? as usize;
                let name_offset = be32(structure, offset + 4)? as usize;
                offset += 8;
                let value = offset
                    .checked_add(len)
                    .and_then(|end| structure.get(offset..end))
                    .with_context(|| {
                        format!("device tree property value ({len} bytes at {offset}) lies outside the structure block")
                    })?;
                let name = c_bytes(strings, name_offset, "property name")?;
                if name == b"compatible" {
                    for string in string_list(value) {
                        sink(string)?;
                    }
                } else if name == b"model" && depth == 1 && model.is_none() {
                    model = string_list(value).next().map(text);
                }
                offset = align4(offset + len).context("device tree is too large")?;
            }
            FDT_NOP => {}
            FDT_END => {
                if depth != 0 {
                    bail!("device tree ends with {depth} nodes still open");
                }
                return Ok(model);
            }
            other => bail!(
                "device tree has unknown token {other:#x} at offset {}",
                offset - 4
            ),
        }
    }
}

/// Splits the DTB section of a vendor boot image, several FDTs written back to back, into its
/// trees. Zero padding between and after them is skipped.
pub fn split_concatenated(data: &[u8]) -> Result<Vec<&[u8]>> {
    let mut trees = Vec::new();
    let mut offset = 0;
    while offset < data.len() {
        if data[offset] == 0 {
            offset += 1;
            continue;
        }
        let size = total_size(&data[offset..])
            .with_context(|| format!("cannot read the device tree at offset {offset}"))?;
        trees.push(&data[offset..offset + size]);
        offset += size;
    }
    Ok(trees)
}

/// Gives each overlay of an AOSP dtbo image (a `dt_table_header` and its entries) to `f`, one at a
/// time. Version 1 entries compressed with zlib or gzip are expanded, up to `total_limit` bytes
/// for the whole image. Entries with the same range are given once; entries whose ranges overlap
/// otherwise are an error, so that the bytes of the image are read at most once.
fn for_each_dtbo_entry(
    data: &[u8],
    total_limit: usize,
    f: &mut dyn FnMut(usize, &[u8]) -> Result<()>,
) -> Result<()> {
    let magic = be32(data, 0)?;
    if magic != DT_TABLE_MAGIC {
        bail!("not a dtbo image (magic {magic:#010x}, expected {DT_TABLE_MAGIC:#010x})");
    }
    let total = be32(data, 4)? as usize;
    let header_size = be32(data, 8)? as usize;
    let entry_size = be32(data, 12)? as usize;
    let count = be32(data, 16)? as usize;
    let entries_offset = be32(data, 20)? as usize;
    let version = be32(data, 28)?;
    if total > data.len() {
        bail!(
            "dtbo total size {total} is larger than the {} bytes of the image",
            data.len()
        );
    }
    let data = &data[..total];
    if header_size < DT_TABLE_HEADER_SIZE {
        bail!("dtbo header size {header_size} is too small");
    }
    if count > 0 && entry_size < DT_TABLE_ENTRY_SIZE {
        bail!("dtbo entry size {entry_size} is too small");
    }
    let table = count
        .checked_mul(entry_size)
        .context("dtbo entry table is too large")?;
    let table = &data[range(data, entries_offset, table, "dtbo entry table")?];
    // start -> end of the ranges read so far
    let mut ranges: BTreeMap<usize, usize> = BTreeMap::new();
    let mut expanded = 0usize;
    for index in 0..count {
        let entry = &table[index * entry_size..(index + 1) * entry_size];
        let size = be32(entry, 0)? as usize;
        let offset = be32(entry, 4)? as usize;
        let flags = if version >= 1 { be32(entry, 16)? } else { 0 };
        let end = offset
            .checked_add(size)
            .filter(|end| *end <= data.len())
            .with_context(|| {
                format!("dtbo entry {index} ({size} bytes at {offset}) lies outside the image")
            })?;
        let raw = &data[offset..end];
        if ranges.get(&offset) == Some(&end) {
            continue;
        }
        let before = ranges.range(..=offset).next_back();
        let after = ranges.range(offset..).next();
        if before.is_some_and(|(_, e)| *e > offset) || after.is_some_and(|(s, _)| *s < end) {
            bail!("dtbo entry {index} ({size} bytes at {offset}) overlaps another entry");
        }
        ranges.insert(offset, end);
        let owned;
        let plain: &[u8] = match flags & DT_COMPRESSION_MASK {
            0 => raw,
            compression @ (DT_COMPRESSION_ZLIB | DT_COMPRESSION_GZIP) => {
                let room = DT_ENTRY_LIMIT.min(total_limit.saturating_sub(expanded));
                owned = if compression == DT_COMPRESSION_ZLIB {
                    inflate_zlib(raw, room)
                } else {
                    inflate_gzip(raw, room)
                }
                .with_context(|| format!("cannot unpack dtbo entry {index}"))?;
                expanded += owned.len();
                &owned
            }
            other => bail!("dtbo entry {index} uses compression {other}, which is not supported"),
        };
        total_size(plain).with_context(|| format!("dtbo entry {index} is not a device tree"))?;
        f(index, plain)?;
    }
    Ok(())
}

/// `room` is what the entry may expand to: the entry limit, or less once the image's compressed
/// overlays come close to their total limit.
fn inflate_gzip(raw: &[u8], room: usize) -> Result<Vec<u8>> {
    if compress::detect(raw)? != Compression::Gzip {
        bail!("the entry is marked gzip but is not gzip data");
    }
    compress::decompress(raw, room)
        .map(|(_, plain)| plain)
        .context("the compressed overlays of the dtbo image expand too far")
}

fn inflate_zlib(raw: &[u8], room: usize) -> Result<Vec<u8>> {
    let mut plain = Vec::new();
    ZlibDecoder::new(raw)
        .take(room as u64 + 1)
        .read_to_end(&mut plain)
        .context("cannot decompress zlib data")?;
    if plain.len() > room {
        bail!("the compressed overlays of the dtbo image expand beyond {room} more bytes");
    }
    Ok(plain)
}

/// The overlays of a dtbo image, copied.
#[cfg(test)]
pub fn dtbo_entries(data: &[u8]) -> Result<Vec<Vec<u8>>> {
    let mut entries = Vec::new();
    for_each_dtbo_entry(data, DT_TOTAL_LIMIT, &mut |_, entry| {
        entries.push(entry.to_vec());
        Ok(())
    })?;
    Ok(entries)
}

#[cfg(test)]
pub(crate) mod synth {
    use super::*;

    pub struct Node<'a> {
        pub name: &'a str,
        pub props: Vec<(&'a str, Vec<u8>)>,
        pub children: Vec<Node<'a>>,
    }

    pub fn strings(values: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for value in values {
            out.extend(value.as_bytes());
            out.push(0);
        }
        out
    }

    fn pad(block: &mut Vec<u8>) {
        block.resize(block.len().div_ceil(4) * 4, 0);
    }

    fn emit(node: &Node, structure: &mut Vec<u8>, names: &mut Vec<u8>) {
        structure.extend(FDT_BEGIN_NODE.to_be_bytes());
        structure.extend(node.name.as_bytes());
        structure.push(0);
        pad(structure);
        for (name, value) in &node.props {
            let offset = match names
                .windows(name.len() + 1)
                .position(|w| w[..name.len()] == *name.as_bytes() && w[name.len()] == 0)
            {
                Some(found) => found,
                None => {
                    let at = names.len();
                    names.extend(name.as_bytes());
                    names.push(0);
                    at
                }
            };
            structure.extend(FDT_PROP.to_be_bytes());
            structure.extend((value.len() as u32).to_be_bytes());
            structure.extend((offset as u32).to_be_bytes());
            structure.extend(value);
            pad(structure);
        }
        for child in &node.children {
            emit(child, structure, names);
        }
        structure.extend(FDT_END_NODE.to_be_bytes());
    }

    /// A version 17 FDT of the given root node.
    pub fn dtb(root: &Node) -> Vec<u8> {
        let mut structure = Vec::new();
        let mut names = Vec::new();
        emit(root, &mut structure, &mut names);
        structure.extend(FDT_END.to_be_bytes());
        let rsvmap = FDT_HEADER_SIZE;
        let off_struct = rsvmap + 16;
        let off_strings = off_struct + structure.len();
        let total = off_strings + names.len();
        let mut out = Vec::new();
        for value in [
            FDT_MAGIC,
            total as u32,
            off_struct as u32,
            off_strings as u32,
            rsvmap as u32,
            17,
            16,
            0,
            names.len() as u32,
            structure.len() as u32,
        ] {
            out.extend(value.to_be_bytes());
        }
        out.extend([0u8; 16]);
        out.extend(structure);
        out.extend(names);
        out
    }

    /// A version 0 dtbo image holding the given overlays.
    pub fn dtbo(overlays: &[Vec<u8>]) -> Vec<u8> {
        let entries_offset = DT_TABLE_HEADER_SIZE;
        let mut offset = entries_offset + overlays.len() * DT_TABLE_ENTRY_SIZE;
        let mut table = Vec::new();
        for overlay in overlays {
            for value in [overlay.len() as u32, offset as u32, 0, 0, 0, 0, 0, 0] {
                table.extend(value.to_be_bytes());
            }
            offset += overlay.len();
        }
        let mut out = Vec::new();
        for value in [
            DT_TABLE_MAGIC,
            offset as u32,
            DT_TABLE_HEADER_SIZE as u32,
            DT_TABLE_ENTRY_SIZE as u32,
            overlays.len() as u32,
            entries_offset as u32,
            4096,
            0,
        ] {
            out.extend(value.to_be_bytes());
        }
        out.extend(table);
        for overlay in overlays {
            out.extend(overlay);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::synth::*;
    use super::*;
    use crate::image::compress::gzip;

    fn sample() -> Vec<u8> {
        dtb(&Node {
            name: "",
            props: vec![
                ("model", strings(&["Test Board"])),
                ("compatible", strings(&["vendor,board", "vendor,soc"])),
            ],
            children: vec![Node {
                name: "soc",
                props: vec![("model", strings(&["not the root"]))],
                children: vec![Node {
                    name: "cpufreq@17d91000",
                    props: vec![
                        ("reg", vec![0, 0, 0, 1]),
                        ("compatible", strings(&["qcom,cpufreq-epss"])),
                    ],
                    children: Vec::new(),
                }],
            }],
        })
    }

    #[test]
    fn root_model_and_every_compatible_are_read() {
        let tree = parse(&sample()).unwrap();
        assert_eq!(tree.model.as_deref(), Some("Test Board"));
        assert_eq!(
            tree.compatible,
            ["vendor,board", "vendor,soc", "qcom,cpufreq-epss"]
        );
    }

    #[test]
    fn concatenated_trees_are_split_and_padding_is_skipped() {
        let one = sample();
        let mut section = one.clone();
        section.extend([0u8; 7]);
        section.extend(&one);
        section.extend([0u8; 100]);
        let trees = split_concatenated(&section).unwrap();
        assert_eq!(trees.len(), 2);
        assert_eq!(trees[1], one.as_slice());
        assert!(split_concatenated(&[0u8; 16]).unwrap().is_empty());
        let mut junk = one.clone();
        junk.extend(b"junk");
        assert!(split_concatenated(&junk).is_err());
    }

    #[test]
    fn dtbo_entries_are_unwrapped() {
        let overlay = dtb(&Node {
            name: "",
            props: Vec::new(),
            children: vec![Node {
                name: "fragment@0",
                props: vec![("compatible", strings(&["vendor,panel"]))],
                children: Vec::new(),
            }],
        });
        let image = dtbo(&[sample(), overlay.clone()]);
        let entries = dtbo_entries(&image).unwrap();
        assert_eq!(entries, [sample(), overlay]);
        assert_eq!(parse(&entries[1]).unwrap().compatible, ["vendor,panel"]);

        // version 1: the low bits of the entry flags name the compression
        let packed = |flags: u32, data: Vec<u8>| {
            let mut image = dtbo(&[data]);
            image[28..32].copy_from_slice(&1u32.to_be_bytes());
            let entry = DT_TABLE_HEADER_SIZE;
            image[entry + 16..entry + 20].copy_from_slice(&flags.to_be_bytes());
            image
        };
        let zlib = {
            use std::io::Write;
            let mut encoder =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
            encoder.write_all(&sample()).unwrap();
            encoder.finish().unwrap()
        };
        assert_eq!(dtbo_entries(&packed(1, zlib)).unwrap(), [sample()]);
        let gzip = crate::image::compress::gzip(&sample());
        assert_eq!(dtbo_entries(&packed(2, gzip)).unwrap(), [sample()]);
        assert!(dtbo_entries(&packed(3, sample())).is_err());
        assert!(dtbo_entries(&packed(1, sample())).is_err());
        let err = format!("{:#}", dtbo_entries(&packed(2, sample())).unwrap_err());
        assert!(err.contains("not gzip"), "{err}");

        // version 0 has no flags: the same word is custom[0] and means nothing
        let mut v0 = dtbo(&[sample()]);
        let entry = DT_TABLE_HEADER_SIZE;
        v0[entry + 16..entry + 20].copy_from_slice(&2u32.to_be_bytes());
        assert_eq!(dtbo_entries(&v0).unwrap(), [sample()]);
    }

    #[test]
    fn dtbo_entries_at_one_offset_are_read_once() {
        let mut image = dtbo(&[sample(), sample(), sample()]);
        let first = DT_TABLE_HEADER_SIZE + 4;
        let offset: [u8; 4] = image[first..first + 4].try_into().unwrap();
        for index in 1..3 {
            let at = first + index * DT_TABLE_ENTRY_SIZE;
            image[at..at + 4].copy_from_slice(&offset);
        }
        let entries = dtbo_entries(&image).unwrap();
        assert_eq!(entries.len(), 1);

        // ranges that overlap without being equal are refused
        let mut overlap = dtbo(&[sample(), sample()]);
        let second = DT_TABLE_HEADER_SIZE + DT_TABLE_ENTRY_SIZE + 4;
        let start = u32::from_be_bytes(overlap[second..second + 4].try_into().unwrap());
        overlap[second..second + 4].copy_from_slice(&(start - 4).to_be_bytes());
        let err = format!("{:#}", dtbo_entries(&overlap).unwrap_err());
        assert!(err.contains("overlaps another entry"), "{err}");
    }

    fn zlib(data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    /// A version 1 dtbo image whose entries hold the given bytes with the given compression.
    fn packed_dtbo(entries: &[(u32, Vec<u8>)]) -> Vec<u8> {
        let blobs: Vec<Vec<u8>> = entries.iter().map(|(_, data)| data.clone()).collect();
        let mut image = dtbo(&blobs);
        image[28..32].copy_from_slice(&1u32.to_be_bytes());
        for (index, (flags, _)) in entries.iter().enumerate() {
            let at = DT_TABLE_HEADER_SIZE + index * DT_TABLE_ENTRY_SIZE + 16;
            image[at..at + 4].copy_from_slice(&flags.to_be_bytes());
        }
        image
    }

    #[test]
    fn compressed_overlays_share_one_expansion_limit() {
        let one = sample().len();
        let image = packed_dtbo(&[
            (1, zlib(&sample())),
            (2, gzip(&sample())),
            (1, zlib(&sample())),
        ]);
        let count = |limit| {
            let mut seen = 0;
            for_each_dtbo_entry(&image, limit, &mut |_, _| {
                seen += 1;
                Ok(())
            })
            .map(|()| seen)
        };
        assert_eq!(count(3 * one).unwrap(), 3);
        let err = format!("{:#}", count(3 * one - 1).unwrap_err());
        assert!(err.contains("entry 2") && err.contains("expand"), "{err}");
        assert!(count(one - 1).is_err());
        // uncompressed entries are bytes of the image and do not count
        let plain = dtbo(&[sample(), sample()]);
        assert!(for_each_dtbo_entry(&plain, 0, &mut |_, _| Ok(())).is_ok());
        let mut summary = Summary::with_limits(MAX_STRINGS, MAX_STRING_BYTES, one);
        assert!(summary.add_dtbo(&image).is_err());
    }

    #[test]
    fn a_summary_keeps_each_tree_with_its_strings_once_and_is_bounded() {
        let child_model = dtb(&Node {
            name: "",
            props: vec![("compatible", strings(&["vendor,other", "vendor,other"]))],
            children: Vec::new(),
        });
        let mut summary = Summary::default();
        summary.add_tree(&sample(), 7).unwrap();
        summary.add_dtbo(&dtbo(&[child_model, sample()])).unwrap();
        let trees: Vec<(usize, Option<&str>, Vec<&str>)> = summary
            .trees
            .iter()
            .map(|t| {
                (
                    t.index,
                    t.model.as_deref(),
                    t.compatible.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            trees,
            [
                (
                    7,
                    Some("Test Board"),
                    vec!["qcom,cpufreq-epss", "vendor,board", "vendor,soc"]
                ),
                (0, None, vec!["vendor,other"]),
                (
                    1,
                    Some("Test Board"),
                    vec!["qcom,cpufreq-epss", "vendor,board", "vendor,soc"]
                ),
            ]
        );

        // three strings per tree: the fourth string read is one too many, repeats included
        let mut few = Summary::with_limits(3, MAX_STRING_BYTES, DT_TOTAL_LIMIT);
        few.add_tree(&sample(), 0).unwrap();
        let err = format!("{:#}", few.add_tree(&sample(), 1).unwrap_err());
        assert!(err.contains("more than 3 compatible strings"), "{err}");
        let mut short = Summary::with_limits(MAX_STRINGS, 20, DT_TOTAL_LIMIT);
        let err = format!("{:#}", short.add_tree(&sample(), 0).unwrap_err());
        assert!(err.contains("exceed 20 bytes"), "{err}");
        // the same string in two trees is kept twice and counts twice
        let mut twice = Summary::with_limits(MAX_STRINGS, 50, DT_TOTAL_LIMIT);
        twice.add_tree(&sample(), 0).unwrap();
        assert!(twice.add_tree(&sample(), 1).is_err());
    }

    #[test]
    fn a_summary_holds_a_bounded_number_of_trees() {
        let mut summary = Summary::default();
        let mut section = Vec::new();
        for _ in 0..=MAX_TREES {
            section.extend(dtb(&Node {
                name: "",
                props: Vec::new(),
                children: Vec::new(),
            }));
        }
        let err = format!("{:#}", summary.add_section(&section).unwrap_err());
        assert!(
            err.contains(&format!("more than {MAX_TREES} device trees")),
            "{err}"
        );
        assert_eq!(summary.trees.len(), MAX_TREES);
    }

    #[test]
    fn only_the_root_node_gives_the_model() {
        let tree = dtb(&Node {
            name: "",
            props: vec![("compatible", strings(&["vendor,board"]))],
            children: vec![Node {
                name: "sound",
                props: vec![("model", strings(&["a sound card"]))],
                children: Vec::new(),
            }],
        });
        let tree = parse(&tree).unwrap();
        assert_eq!(tree.model, None);
        assert_eq!(tree.compatible, ["vendor,board"]);
    }

    #[test]
    fn node_names_need_not_be_utf8() {
        let mut data = sample();
        let at = find(&data, b"soc\0");
        data[at] = 0xff;
        let tree = parse(&data).unwrap();
        assert_eq!(tree.model.as_deref(), Some("Test Board"));
        assert_eq!(tree.compatible.len(), 3);
    }

    #[test]
    fn a_dtb_section_may_be_a_dtbo_image() {
        let section_trees = |data: &[u8]| {
            let mut summary = Summary::default();
            summary.add_section(data).map(|()| summary.trees.len())
        };
        assert_eq!(section_trees(&dtbo(&[sample(), sample()])).unwrap(), 2);
        let mut section = sample();
        section.extend(sample());
        assert_eq!(section_trees(&section).unwrap(), 2);
        assert!(section_trees(b"junk").is_err());
    }

    fn find(data: &[u8], needle: &[u8]) -> usize {
        data.windows(needle.len())
            .position(|w| w == needle)
            .unwrap()
    }

    #[test]
    fn damaged_trees_are_errors() {
        let good = sample();
        for cut in [0, 3, 39, 40, good.len() - 1] {
            assert!(parse(&good[..cut]).is_err(), "cut at {cut}");
        }
        let mut magic = good.clone();
        magic[0] = 0;
        assert!(
            parse(&magic)
                .unwrap_err()
                .to_string()
                .contains("not a device tree")
        );
        // the strings block claims more bytes than the tree has
        let mut strings = good.clone();
        strings[32..36].copy_from_slice(&(good.len() as u32).to_be_bytes());
        assert!(parse(&strings).is_err());
        // a property name offset beyond the strings block
        let mut name = good.clone();
        let size_strings = u32::from_be_bytes(good[32..36].try_into().unwrap());
        let first_prop = find_prop(&good);
        name[first_prop + 8..first_prop + 12].copy_from_slice(&(size_strings + 5).to_be_bytes());
        assert!(
            parse(&name)
                .unwrap_err()
                .to_string()
                .contains("property name")
        );
        // a property value longer than the structure block
        let mut value = good.clone();
        value[first_prop + 4..first_prop + 8].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(parse(&value).is_err());
        // the structure block loses its FDT_END token
        let mut end = good.clone();
        let size_struct = u32::from_be_bytes(good[36..40].try_into().unwrap()) - 4;
        end[36..40].copy_from_slice(&size_struct.to_be_bytes());
        assert!(parse(&end).is_err());
        // an unknown token
        let mut token = good.clone();
        token[first_prop..first_prop + 4].copy_from_slice(&7u32.to_be_bytes());
        assert!(parse(&token).is_err());
        // a total size larger than the data
        let mut total = good.clone();
        total[4..8].copy_from_slice(&(good.len() as u32 + 1).to_be_bytes());
        assert!(parse(&total).is_err());
    }

    fn find_prop(data: &[u8]) -> usize {
        let off_struct = u32::from_be_bytes(data[8..12].try_into().unwrap()) as usize;
        (off_struct..data.len())
            .step_by(4)
            .find(|at| data[*at..*at + 4] == FDT_PROP.to_be_bytes())
            .unwrap()
    }

    #[test]
    fn damaged_dtbo_images_are_errors() {
        let good = dtbo(&[sample()]);
        for cut in [0, 10, 31, 40, good.len() - 1] {
            assert!(dtbo_entries(&good[..cut]).is_err(), "cut at {cut}");
        }
        let mut magic = good.clone();
        magic[0] = 0;
        assert!(
            dtbo_entries(&magic)
                .unwrap_err()
                .to_string()
                .contains("not a dtbo")
        );
        let mut count = good.clone();
        count[16..20].copy_from_slice(&1000u32.to_be_bytes());
        assert!(dtbo_entries(&count).is_err());
        let mut offset = good.clone();
        offset[DT_TABLE_HEADER_SIZE + 4..DT_TABLE_HEADER_SIZE + 8]
            .copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(dtbo_entries(&offset).is_err());
        let mut inner = good.clone();
        inner[DT_TABLE_HEADER_SIZE + DT_TABLE_ENTRY_SIZE] = 0;
        assert!(
            dtbo_entries(&inner)
                .unwrap_err()
                .to_string()
                .contains("entry 0")
        );
    }
}
