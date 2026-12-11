// SPDX-License-Identifier: Apache-2.0
use anyhow::{Result, bail};

const HEADER_SIZE: usize = 110;
const MAGIC_NEWC: &[u8] = b"070701";
const MAGIC_CRC: &[u8] = b"070702";
const TRAILER: &str = "TRAILER!!!";
const S_IFMT: u32 = 0o170000;
const S_IFREG: u32 = 0o100000;
const S_IFDIR: u32 = 0o040000;
const S_IFLNK: u32 = 0o120000;
const S_IFCHR: u32 = 0o020000;
const PERMISSION_MASK: u32 = 0o7777;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime: u32,
    pub ino: u32,
    pub nlink: u32,
    pub rdev_major: u32,
    pub rdev_minor: u32,
    pub data: Vec<u8>,
}

impl Entry {
    pub fn is_file(&self) -> bool {
        self.mode & S_IFMT == S_IFREG
    }

    pub fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }

    pub fn is_symlink(&self) -> bool {
        self.mode & S_IFMT == S_IFLNK
    }

    pub fn is_char_device(&self) -> bool {
        self.mode & S_IFMT == S_IFCHR
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    File(Vec<u8>),
    Dir,
    Symlink(String),
    CharDevice { major: u32, minor: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub path: String,
    pub permissions: u32,
    pub content: Content,
}

impl Node {
    pub fn file(path: impl Into<String>, permissions: u32, data: impl Into<Vec<u8>>) -> Self {
        Self {
            path: path.into(),
            permissions,
            content: Content::File(data.into()),
        }
    }

    pub fn dir(path: impl Into<String>, permissions: u32) -> Self {
        Self {
            path: path.into(),
            permissions,
            content: Content::Dir,
        }
    }

    pub fn symlink(path: impl Into<String>, target: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            permissions: 0o777,
            content: Content::Symlink(target.into()),
        }
    }

    pub fn char_device(path: impl Into<String>, permissions: u32, major: u32, minor: u32) -> Self {
        Self {
            path: path.into(),
            permissions,
            content: Content::CharDevice { major, minor },
        }
    }

    fn type_bits(&self) -> u32 {
        match self.content {
            Content::File(_) => S_IFREG,
            Content::Dir => S_IFDIR,
            Content::Symlink(_) => S_IFLNK,
            Content::CharDevice { .. } => S_IFCHR,
        }
    }
}

fn align4(value: usize) -> usize {
    (value + 3) & !3
}

fn field(header: &[u8], index: usize) -> Result<usize> {
    let start = 6 + index * 8;
    let text = std::str::from_utf8(&header[start..start + 8])?;
    Ok(usize::from_str_radix(text, 16)?)
}

pub fn parse_newc(data: &[u8], keep: &mut dyn FnMut(&str, u32) -> bool) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    let mut pos = 0usize;
    loop {
        while data.get(pos..pos + 4) == Some(&[0, 0, 0, 0]) {
            pos += 4;
        }
        if pos >= data.len() {
            break;
        }
        let Some(header) = data.get(pos..pos + HEADER_SIZE) else {
            bail!("cpio archive is truncated in the header at offset {pos}");
        };
        if !header.starts_with(MAGIC_NEWC) && !header.starts_with(MAGIC_CRC) {
            bail!(
                "cpio archive has a bad magic at offset {pos}; only the newc format is supported"
            );
        }
        let mode = field(header, 1)? as u32;
        let size = field(header, 6)?;
        let (rdev_major, rdev_minor) = (field(header, 9)? as u32, field(header, 10)? as u32);
        let name_size = field(header, 11)?;
        let name_start = pos + HEADER_SIZE;
        let Some(raw_name) = data.get(name_start..name_start.saturating_add(name_size)) else {
            bail!("cpio archive is truncated in a name at offset {name_start}");
        };
        let name = String::from_utf8_lossy(raw_name.strip_suffix(&[0]).unwrap_or(raw_name));
        let data_start = align4(name_start + name_size);
        if name == TRAILER {
            pos = data_start;
            continue;
        }
        let Some(content) = data.get(data_start..data_start.saturating_add(size)) else {
            bail!("cpio entry {name} is truncated");
        };
        if keep(&name, mode) {
            entries.push(Entry {
                name: name.into_owned(),
                mode,
                uid: field(header, 2)? as u32,
                gid: field(header, 3)? as u32,
                mtime: field(header, 5)? as u32,
                ino: field(header, 0)? as u32,
                nlink: field(header, 4)? as u32,
                rdev_major,
                rdev_minor,
                data: content.to_vec(),
            });
        }
        pos = align4(data_start + size);
    }
    Ok(entries)
}

fn pad4(out: &mut Vec<u8>) {
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

fn append_header(out: &mut Vec<u8>, fields: [usize; 13], name: &str, data: &[u8]) {
    out.extend(MAGIC_NEWC);
    for value in fields {
        out.extend(format!("{value:08X}").bytes());
    }
    out.extend(name.bytes());
    out.push(0);
    pad4(out);
    out.extend(data);
    pad4(out);
}

/// Writes an uncompressed newc archive that depends only on `nodes`: entries
/// sorted by path, inode numbers 1.., uid and gid 0, mtime 0.
pub fn write_newc(nodes: &[Node]) -> Result<Vec<u8>> {
    let mut sorted: Vec<&Node> = nodes.iter().collect();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));
    let mut dirs: Vec<&str> = Vec::new();
    for (index, node) in sorted.iter().enumerate() {
        let path = node.path.as_str();
        if path.is_empty()
            || path.starts_with('/')
            || path.ends_with('/')
            || path
                .split('/')
                .any(|part| part.is_empty() || part == "." || part == "..")
            || path.contains('\0')
        {
            bail!("invalid cpio path {path:?}");
        }
        if index > 0 && sorted[index - 1].path == node.path {
            bail!("duplicate cpio path {path:?}");
        }
        if let Some((parent, _)) = path.rsplit_once('/')
            && !dirs.contains(&parent)
        {
            bail!("cpio entry {path:?} has no parent directory entry before it");
        }
        if node.content == Content::Dir {
            dirs.push(path);
        }
    }
    let mut out = Vec::new();
    for (index, node) in sorted.iter().enumerate() {
        let mode = node.type_bits() | (node.permissions & PERMISSION_MASK);
        let (data, nlink, major, minor): (&[u8], usize, u32, u32) = match &node.content {
            Content::File(data) => (data, 1, 0, 0),
            Content::Dir => (&[], 2, 0, 0),
            Content::Symlink(target) => (target.as_bytes(), 1, 0, 0),
            Content::CharDevice { major, minor } => (&[], 1, *major, *minor),
        };
        append_header(
            &mut out,
            [
                index + 1,
                mode as usize,
                0,
                0,
                nlink,
                0,
                data.len(),
                0,
                0,
                major as usize,
                minor as usize,
                node.path.len() + 1,
                0,
            ],
            &node.path,
            data,
        );
    }
    append_header(
        &mut out,
        [0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, TRAILER.len() + 1, 0],
        TRAILER,
        &[],
    );
    Ok(out)
}

#[cfg(test)]
pub(crate) fn newc(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut write = |name: &str, mode: u32, data: &[u8]| {
        let name_size = name.len() + 1;
        out.extend(b"070701");
        for value in [
            1,
            mode as usize,
            0,
            0,
            1,
            0,
            data.len(),
            0,
            0,
            0,
            0,
            name_size,
            0,
        ] {
            out.extend(format!("{value:08X}").bytes());
        }
        out.extend(name.bytes());
        out.push(0);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        out.extend(data);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    };
    for (name, mode, data) in entries {
        write(name, *mode, data);
    }
    write(TRAILER, 0, &[]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: u32 = 0o100644;
    const DIR: u32 = 0o040755;

    fn all(_: &str, _: u32) -> bool {
        true
    }

    #[test]
    fn entries_are_parsed_with_alignment() {
        let archive = newc(&[
            (".", DIR, b""),
            ("lib/modules/a.ko", FILE, b"abcde"),
            ("lib/modules/modules.load", FILE, b"a.ko\n"),
            ("x", FILE, b""),
        ]);
        let entries = parse_newc(&archive, &mut all).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            [".", "lib/modules/a.ko", "lib/modules/modules.load", "x"]
        );
        assert!(!entries[0].is_file());
        assert_eq!(entries[1].data, b"abcde");
        assert_eq!(entries[2].data, b"a.ko\n");
        assert!(entries[3].is_file() && entries[3].data.is_empty());
    }

    #[test]
    fn filter_and_concatenated_archives() {
        let mut archive = newc(&[("keep.ko", FILE, b"1"), ("drop.txt", FILE, b"2")]);
        archive.extend([0u8; 8]);
        archive.extend(newc(&[("second.ko", FILE, b"3")]));
        let entries = parse_newc(&archive, &mut |name, _| name.ends_with(".ko")).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["keep.ko", "second.ko"]);
    }

    fn sample() -> Vec<Node> {
        vec![
            Node::file("init", 0o755, b"#!/bin/busybox sh\n".to_vec()),
            Node::dir("dev", 0o755),
            Node::char_device("dev/console", 0o600, 5, 1),
            Node::char_device("dev/ttyAMA0", 0o620, 204, 64),
            Node::dir("bin", 0o755),
            Node::file("bin/busybox", 0o755, vec![0x7f, b'E', b'L', b'F', 1]),
            Node::symlink("bin/sh", "busybox"),
        ]
    }

    #[test]
    fn written_archives_read_back() {
        let archive = write_newc(&sample()).unwrap();
        assert_eq!(archive.len() % 4, 0);
        let entries = parse_newc(&archive, &mut all).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "bin",
                "bin/busybox",
                "bin/sh",
                "dev",
                "dev/console",
                "dev/ttyAMA0",
                "init"
            ]
        );
        assert!(entries[0].is_dir() && entries[0].mode & 0o7777 == 0o755);
        assert!(entries[1].is_file() && entries[1].data == [0x7f, b'E', b'L', b'F', 1]);
        assert!(entries[2].is_symlink() && entries[2].data == b"busybox");
        assert!(entries[4].is_char_device());
        assert_eq!((entries[4].rdev_major, entries[4].rdev_minor), (5, 1));
        assert_eq!(entries[4].mode & 0o7777, 0o600);
        assert_eq!((entries[5].rdev_major, entries[5].rdev_minor), (204, 64));
        assert!(entries[6].is_file() && entries[6].mode & 0o7777 == 0o755);
        for (index, entry) in entries.iter().enumerate() {
            assert_eq!(entry.ino as usize, index + 1);
            assert_eq!((entry.uid, entry.gid, entry.mtime), (0, 0, 0));
        }
    }

    #[test]
    fn written_archives_do_not_depend_on_input_order() {
        let mut shuffled = sample();
        shuffled.reverse();
        shuffled.swap(1, 4);
        assert_eq!(
            write_newc(&sample()).unwrap(),
            write_newc(&shuffled).unwrap()
        );
        assert_eq!(
            write_newc(&sample()).unwrap(),
            write_newc(&sample()).unwrap()
        );
    }

    #[test]
    fn written_archives_reject_bad_nodes() {
        let missing_parent = [Node::file("a/b", 0o644, b"x".to_vec())];
        assert!(write_newc(&missing_parent).is_err());
        let duplicate = [Node::dir("a", 0o755), Node::dir("a", 0o755)];
        assert!(write_newc(&duplicate).is_err());
        for bad in ["", "/abs", "a/", "a//b", "../x", "a/./b"] {
            assert!(write_newc(&[Node::dir(bad, 0o755)]).is_err(), "{bad}");
        }
        let file_parent = [
            Node::file("a", 0o644, b"x".to_vec()),
            Node::file("a/b", 0o644, b"y".to_vec()),
        ];
        assert!(write_newc(&file_parent).is_err());
    }

    #[test]
    fn damaged_archives_are_rejected() {
        let archive = newc(&[("a.ko", FILE, b"0123456789")]);
        assert!(parse_newc(&archive[..archive.len() - 130], &mut all).is_err());
        assert!(parse_newc(&archive[..60], &mut all).is_err());
        assert!(
            parse_newc(
                b"not a cpio archive, not even close to one, really no, hm",
                &mut all
            )
            .is_err()
        );
        assert!(parse_newc(&[], &mut all).unwrap().is_empty());
    }
}
