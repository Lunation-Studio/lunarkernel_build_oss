// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::infra::home;
use crate::infra::runner::{Mounts, RunSpec, Runner, host_search_dirs, is_executable_file};

pub const EROFS_TOOL: &str = "fsck.erofs";
pub const EXT4_TOOL: &str = "debugfs";

const EROFS_MAGIC_OFFSET: usize = 1024;
const EROFS_MAGIC: [u8; 4] = [0xe2, 0xe1, 0xf5, 0xe0];
const EXT4_MAGIC_OFFSET: usize = 1080;
const EXT4_MAGIC: [u8; 2] = [0x53, 0xef];
const SPARSE_MAGIC: [u8; 4] = [0x3a, 0xff, 0x26, 0xed];
pub const PROBE_SIZE: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsKind {
    Erofs,
    Ext4,
}

impl FsKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FsKind::Erofs => "erofs",
            FsKind::Ext4 => "ext4",
        }
    }

    pub fn tool(self) -> &'static str {
        match self {
            FsKind::Erofs => EROFS_TOOL,
            FsKind::Ext4 => EXT4_TOOL,
        }
    }
}

pub fn detect(head: &[u8]) -> Result<Option<FsKind>> {
    if head.starts_with(&SPARSE_MAGIC) {
        bail!("the image is an Android sparse image; convert it first with simg2img");
    }
    if head.get(EROFS_MAGIC_OFFSET..EROFS_MAGIC_OFFSET + 4) == Some(&EROFS_MAGIC) {
        return Ok(Some(FsKind::Erofs));
    }
    if head.get(EXT4_MAGIC_OFFSET..EXT4_MAGIC_OFFSET + 2) == Some(&EXT4_MAGIC) {
        return Ok(Some(FsKind::Ext4));
    }
    Ok(None)
}

pub fn unpack_argv(kind: FsKind, tool: &str, image: &Path, out: &Path) -> Result<Vec<String>> {
    let image = image.to_string_lossy();
    let out = out.to_string_lossy();
    match kind {
        FsKind::Erofs => Ok(vec![
            tool.to_string(),
            format!("--extract={out}"),
            image.into_owned(),
        ]),
        FsKind::Ext4 => {
            if out.contains(char::is_whitespace) || image.contains(char::is_whitespace) {
                bail!("debugfs cannot handle paths with whitespace: {image} {out}");
            }
            Ok(vec![
                tool.to_string(),
                "-R".to_string(),
                format!("rdump / {out}"),
                image.into_owned(),
            ])
        }
    }
}

fn host_tool(runner: &Runner, kind: FsKind) -> Result<String> {
    match runner {
        Runner::Container(_) => Ok(kind.tool().to_string()),
        Runner::Host(host) => host
            .search_dirs
            .iter()
            .chain(host_search_dirs().iter())
            .map(|dir| dir.join(kind.tool()))
            .find(|path| is_executable_file(path))
            .map(|path| path.to_string_lossy().into_owned())
            .with_context(|| {
                format!(
                    "{} is not in the host PATH, which the host runner needs to unpack {} images; install it or use --runner container",
                    kind.tool(),
                    kind.as_str()
                )
            }),
    }
}

pub fn unpack(runner: &Runner, kind: FsKind, image: &Path, out: &Path, log: &Path) -> Result<()> {
    let src = image
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let src = fs::canonicalize(&src).with_context(|| format!("cannot access {}", src.display()))?;
    let file_name = image
        .file_name()
        .context("the image path has no file name")?;
    fs::create_dir_all(out).with_context(|| format!("cannot create {}", out.display()))?;
    let scratch = out.with_extension("scratch");
    let mounts = Mounts {
        src,
        out: out.to_path_buf(),
        toolchains: Vec::new(),
        ccache: None,
        modules: None,
        home: scratch.join("home"),
        tmp: scratch.join("tmp"),
    };
    let view = runner.view(&mounts)?;
    let argv = unpack_argv(
        kind,
        &host_tool(runner, kind)?,
        &view.src.join(file_name),
        &view.out,
    )?;
    let result = runner.run(
        &mounts,
        &RunSpec {
            argv,
            env: Vec::new(),
            workdir: Some(view.out.clone()),
            log: Some(log.to_path_buf()),
            tee: false,
            capture: false,
            network: false,
        },
    );
    let _ = home::remove_tree(&scratch);
    let outcome = result?;
    if !outcome.success() {
        bail!(
            "{} failed on {} (exit {}):\n{}",
            kind.tool(),
            image.display(),
            outcome
                .exit_code
                .map_or_else(|| "signal".to_string(), |code| code.to_string()),
            log_tail(log)
        );
    }
    home::make_writable(out)
        .with_context(|| format!("cannot fix permissions in {}", out.display()))?;
    Ok(())
}

fn log_tail(log: &Path) -> String {
    let text = fs::read_to_string(log).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(10)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(offset: usize, magic: &[u8]) -> Vec<u8> {
        let mut data = vec![0u8; 4096];
        data[offset..offset + magic.len()].copy_from_slice(magic);
        data
    }

    #[test]
    fn filesystems_are_recognised_by_magic() {
        assert_eq!(
            detect(&image(1024, &EROFS_MAGIC)).unwrap(),
            Some(FsKind::Erofs)
        );
        assert_eq!(
            detect(&image(1080, &EXT4_MAGIC)).unwrap(),
            Some(FsKind::Ext4)
        );
        assert_eq!(detect(&vec![0u8; 4096]).unwrap(), None);
        assert_eq!(detect(&[1, 2, 3]).unwrap(), None);
        let err = detect(&image(0, &SPARSE_MAGIC)).unwrap_err().to_string();
        assert!(err.contains("simg2img"), "{err}");
    }

    #[test]
    fn commands_are_built_for_both_filesystems() {
        let argv = unpack_argv(
            FsKind::Erofs,
            "fsck.erofs",
            Path::new("/lunar/src/vendor_dlkm.img"),
            Path::new("/lunar/out"),
        )
        .unwrap();
        assert_eq!(
            argv,
            [
                "fsck.erofs",
                "--extract=/lunar/out",
                "/lunar/src/vendor_dlkm.img"
            ]
        );
        let argv = unpack_argv(
            FsKind::Ext4,
            "/usr/bin/debugfs",
            Path::new("/lunar/src/system_dlkm.img"),
            Path::new("/lunar/out"),
        )
        .unwrap();
        assert_eq!(
            argv,
            [
                "/usr/bin/debugfs",
                "-R",
                "rdump / /lunar/out",
                "/lunar/src/system_dlkm.img"
            ]
        );
        assert!(
            unpack_argv(
                FsKind::Ext4,
                "debugfs",
                Path::new("/a b/x.img"),
                Path::new("/o")
            )
            .is_err()
        );
    }
}
