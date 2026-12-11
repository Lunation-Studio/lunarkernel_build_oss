// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeHash {
    pub sha256: String,
    pub files: u64,
    pub bytes: u64,
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn tree_hash(root: &Path) -> Result<TreeHash> {
    let mut found = Vec::new();
    walk(root, root, &mut found)?;
    found.sort_by(|a, b| a.relative.cmp(&b.relative));
    let digests = digest_all(&found)?;
    let bytes = found.iter().map(|f| f.len).sum();
    let mut outer = Sha256::new();
    outer.update(b"lunar-tree-v1\n");
    for (file, digest) in found.iter().zip(&digests) {
        outer.update([file.kind, 0]);
        outer.update(&file.relative);
        outer.update([0]);
        outer.update(hex(digest));
        outer.update(b"\n");
    }
    Ok(TreeHash {
        sha256: hex(&outer.finalize()),
        files: found.len() as u64,
        bytes,
    })
}

struct Found {
    path: PathBuf,
    relative: Vec<u8>,
    kind: u8,
    len: u64,
}

fn walk(root: &Path, dir: &Path, found: &mut Vec<Found>) -> Result<()> {
    let mut children: Vec<_> = fs::read_dir(dir)
        .with_context(|| format!("cannot read {}", dir.display()))?
        .collect::<std::io::Result<_>>()
        .with_context(|| format!("cannot read {}", dir.display()))?;
    children.sort_by_key(|entry| entry.file_name());
    for child in children {
        let path = child.path();
        let metadata = fs::symlink_metadata(&path)
            .with_context(|| format!("cannot stat {}", path.display()))?;
        let file_type = metadata.file_type();
        if file_type.is_dir() {
            walk(root, &path, found)?;
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .expect("walked path is below the root")
            .as_os_str()
            .as_bytes()
            .to_vec();
        let kind = if file_type.is_symlink() {
            b'l'
        } else if file_type.is_file() {
            if metadata.permissions().mode() & 0o100 != 0 {
                b'x'
            } else {
                b'f'
            }
        } else {
            bail!("unsupported file type at {}", path.display());
        };
        found.push(Found {
            path,
            relative,
            kind,
            len: if kind == b'l' { 0 } else { metadata.len() },
        });
    }
    Ok(())
}

fn digest_all(found: &[Found]) -> Result<Vec<[u8; 32]>> {
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 16);
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<[u8; 32]>>> = Mutex::new(vec![None; found.len()]);
    let failure: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(file) = found.get(index) else { break };
                    match digest_one(file) {
                        Ok(digest) => results.lock().expect("digest lock")[index] = Some(digest),
                        Err(err) => {
                            failure.lock().expect("digest lock").get_or_insert(err);
                            next.store(found.len(), Ordering::Relaxed);
                            break;
                        }
                    }
                }
            });
        }
    });
    if let Some(err) = failure.into_inner().expect("digest lock") {
        return Err(err);
    }
    Ok(results
        .into_inner()
        .expect("digest lock")
        .into_iter()
        .map(|digest| digest.expect("every file was hashed"))
        .collect())
}

fn digest_one(file: &Found) -> Result<[u8; 32]> {
    if file.kind == b'l' {
        let target = fs::read_link(&file.path)
            .with_context(|| format!("cannot read link {}", file.path.display()))?;
        Ok(Sha256::digest(target.as_os_str().as_bytes()).into())
    } else {
        file_digest(&file.path)
    }
}

pub fn sha256_file(path: &Path) -> Result<String> {
    Ok(hex(&file_digest(path)?))
}

fn file_digest(path: &Path) -> Result<[u8; 32]> {
    let mut file =
        fs::File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 256 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("cannot read {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().into())
}

pub fn dir_size(path: &Path) -> u64 {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return 0;
    };
    if metadata.is_dir() {
        fs::read_dir(path)
            .map(|entries| entries.flatten().map(|entry| dir_size(&entry.path())).sum())
            .unwrap_or(0)
    } else if metadata.is_file() {
        metadata.len()
    } else {
        0
    }
}
