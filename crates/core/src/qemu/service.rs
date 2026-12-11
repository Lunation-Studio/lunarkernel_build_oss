// SPDX-License-Identifier: Apache-2.0
//! `lunar qemu run`: the QEMU boot check with a plugin's init section, extra
//! initramfs files and kernel parameters. Its report and serial log go to a
//! directory the caller names, never to the build's `verify/` directory, whose
//! `qemu-boot.*` files the build record points to.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::{BootReport, ExtraFile, Section};
use crate::infra::error::ConfigError;
use crate::source::content;

pub const REPORT_FILE: &str = "qemu.json";
pub const LOG_FILE: &str = "qemu.log";

/// Marker prefixes the core parses from the serial log; a section must not print them.
pub const RESERVED_PREFIXES: &[&str] = &[
    "LUNAR-BOOT",
    "LUNAR-SYSFS",
    "LUNAR-EXISTS",
    "LUNAR-RESULT",
    "LUNAR-DONE",
    "LUNAR-PROBE",
    "LUNAR-BEGIN",
    "LUNAR-MEM",
    "LUNAR-REPLAY",
    "LUNAR-INSMOD",
];

#[derive(Debug, Clone, Serialize)]
pub struct SectionInfo {
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileInfo {
    pub dest: String,
    pub bytes: u64,
    pub sha256: String,
}

/// `qemu.json`: the boot report plus what the plugin added.
#[derive(Debug, Clone, Serialize)]
pub struct ServiceReport {
    #[serde(flatten)]
    pub boot: BootReport,
    pub section: SectionInfo,
    pub files: Vec<FileInfo>,
    pub cmdline_extra: Option<String>,
    /// Feature modules the boot check left for the section to load.
    pub deferred_modules: Vec<String>,
}

/// The report and serial log paths of a run with `--out <dir>`.
pub fn output_paths(out: &Path) -> (PathBuf, PathBuf) {
    (out.join(REPORT_FILE), out.join(LOG_FILE))
}

pub fn check_section(text: &str) -> Result<()> {
    let used: Vec<&str> = RESERVED_PREFIXES
        .iter()
        .copied()
        .filter(|prefix| text.contains(prefix))
        .collect();
    if !used.is_empty() {
        return Err(ConfigError::new(format!(
            "the section uses {}, which the boot check parses itself; print plugin lines with another prefix",
            used.join(", ")
        ))
        .into());
    }
    Ok(())
}

fn valid_dest(dest: &str) -> bool {
    !dest.is_empty()
        && !dest.starts_with('/')
        && !dest.contains('\0')
        && dest
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// Splits a `--file <SRC>[=<DEST>]` argument; DEST defaults to the file name of SRC.
pub fn parse_file_arg(arg: &str) -> Result<(PathBuf, String)> {
    let (src, dest) = match arg.split_once('=') {
        Some((src, dest)) => (PathBuf::from(src), dest.to_string()),
        None => {
            let src = PathBuf::from(arg);
            let name = src
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            (src, name)
        }
    };
    if !valid_dest(&dest) {
        return Err(ConfigError::new(format!(
            "--file {arg}: the destination {dest:?} must be a relative path without . or .. parts"
        ))
        .into());
    }
    Ok((src, dest))
}

/// Checks that no two files share a destination and that no destination is
/// also a directory of another one.
pub fn check_dests<'a>(dests: impl IntoIterator<Item = &'a str>) -> Result<()> {
    let dests: Vec<&str> = dests.into_iter().collect();
    let mut seen = BTreeSet::new();
    let mut dirs = BTreeSet::new();
    for dest in &dests {
        if !seen.insert(*dest) {
            return Err(ConfigError::new(format!("two --file arguments go to {dest}")).into());
        }
        let mut dir = String::new();
        let parts: Vec<&str> = dest.split('/').collect();
        for part in &parts[..parts.len() - 1] {
            if !dir.is_empty() {
                dir.push('/');
            }
            dir.push_str(part);
            dirs.insert(dir.clone());
        }
    }
    if let Some(clash) = dests.iter().find(|dest| dirs.contains(**dest)) {
        return Err(ConfigError::new(format!(
            "--file destination {clash} is also a directory of another destination"
        ))
        .into());
    }
    Ok(())
}

fn sha256(data: &[u8]) -> String {
    content::hex(&Sha256::digest(data))
}

/// Reads the section file and the `--file` arguments into a [`Section`].
pub fn prepare(
    section_path: &Path,
    file_args: &[String],
    cmdline_extra: Option<&str>,
    extra_timeout: u64,
) -> Result<(Section, SectionInfo, Vec<FileInfo>)> {
    let bytes = fs::read(section_path).map_err(|err| {
        ConfigError::new(format!("cannot read {}: {err}", section_path.display()))
    })?;
    let text = String::from_utf8(bytes.clone())
        .map_err(|_| ConfigError::new(format!("{} is not UTF-8 text", section_path.display())))?;
    check_section(&text)?;
    let parsed = file_args
        .iter()
        .map(|arg| parse_file_arg(arg))
        .collect::<Result<Vec<_>>>()?;
    check_dests(parsed.iter().map(|(_, dest)| dest.as_str()))?;
    let mut files: Vec<ExtraFile> = Vec::new();
    let mut infos = Vec::new();
    for (src, dest) in parsed {
        let metadata = fs::metadata(&src)
            .map_err(|err| ConfigError::new(format!("--file {}: {err}", src.display())))?;
        if !metadata.is_file() {
            return Err(ConfigError::new(format!("--file {} is not a file", src.display())).into());
        }
        let data = fs::read(&src).with_context(|| format!("cannot read {}", src.display()))?;
        let mode = if metadata.permissions().mode() & 0o111 != 0 {
            0o755
        } else {
            0o644
        };
        infos.push(FileInfo {
            dest: dest.clone(),
            bytes: data.len() as u64,
            sha256: sha256(&data),
        });
        files.push((dest, data, mode));
    }
    let cmdline_extra = cmdline_extra
        .map(str::trim)
        .filter(|extra| !extra.is_empty())
        .map(str::to_string);
    let info = SectionInfo {
        path: section_path.display().to_string(),
        bytes: bytes.len() as u64,
        sha256: sha256(&bytes),
    };
    Ok((
        Section {
            text,
            files,
            cmdline_extra,
            extra_timeout,
            defer_modules: Vec::new(),
        },
        info,
        infos,
    ))
}

pub fn write_report(path: &Path, report: &ServiceReport) -> Result<()> {
    fs::write(path, serde_json::to_string_pretty(report)?)
        .with_context(|| format!("cannot write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::cpio;
    use crate::qemu::{self, initramfs_nodes};

    fn is_config_error(err: &anyhow::Error) -> bool {
        err.chain().any(|cause| cause.is::<ConfigError>())
    }

    #[test]
    fn reserved_prefixes_are_refused() {
        assert!(check_section("echo \"LUNAR-ZRAM begin\"\n").is_ok());
        for prefix in RESERVED_PREFIXES {
            let err = check_section(&format!("echo \"{prefix} x=1\"\n")).unwrap_err();
            assert!(is_config_error(&err), "{prefix}");
            assert!(err.to_string().contains(prefix));
        }
    }

    #[test]
    fn file_destinations_are_checked() {
        assert_eq!(
            parse_file_arg("/tmp/x/tool.sh").unwrap(),
            (PathBuf::from("/tmp/x/tool.sh"), "tool.sh".to_string())
        );
        assert_eq!(parse_file_arg("a=b/c").unwrap().1, "b/c");
        for bad in ["a=../x", "a=b/../c", "a=/etc/x", "a=", "a=b//c", "a=./b"] {
            assert!(is_config_error(&parse_file_arg(bad).unwrap_err()), "{bad}");
        }
        assert!(check_dests(["a", "b/c"]).is_ok());
        assert!(is_config_error(&check_dests(["a/b", "a/b"]).unwrap_err()));
        assert!(is_config_error(&check_dests(["a", "a/b"]).unwrap_err()));
    }

    #[test]
    fn nested_destinations_get_directory_nodes() {
        let extra = vec![
            ("a/b/c".to_string(), b"run".to_vec(), 0o755),
            ("a/d".to_string(), b"data".to_vec(), 0o644),
        ];
        let nodes = initramfs_nodes(b"ELF", "#!/bin/busybox sh\n", &[], &extra);
        let archive = cpio::write_newc(&nodes).unwrap();
        let entries = cpio::parse_newc(&archive, &mut |_, _| true).unwrap();
        let find = |name: &str| entries.iter().find(|e| e.name == name).unwrap();
        for dir in ["plugin", "plugin/a", "plugin/a/b"] {
            assert!(find(dir).is_dir(), "{dir}");
            assert_eq!(find(dir).mode & 0o777, 0o755);
            assert_eq!(entries.iter().filter(|e| e.name == dir).count(), 1);
        }
        let file = find("plugin/a/b/c");
        assert!(file.is_file());
        assert_eq!(
            (file.data.as_slice(), file.mode & 0o777),
            (&b"run"[..], 0o755)
        );
        assert_eq!(find("plugin/a/d").mode & 0o777, 0o644);
        let plain = initramfs_nodes(b"ELF", "#!/bin/busybox sh\n", &[], &[]);
        assert!(!plain.iter().any(|n| n.path.starts_with(qemu::PLUGIN_DIR)));
    }

    #[test]
    fn the_output_stays_out_of_the_verify_directory() {
        let out = Path::new("/dist/b1/plugins/zram-stress/r1");
        let (report, log) = output_paths(out);
        assert_eq!(report, out.join("qemu.json"));
        assert_eq!(log, out.join("qemu.log"));
        let dist = Path::new("/dist/b1");
        for path in [&report, &log] {
            assert_ne!(path, &qemu::report_path(dist));
            assert_ne!(path, &qemu::log_path(dist));
            assert!(!path.components().any(|c| c.as_os_str() == "verify"));
        }
    }

    #[test]
    fn prepare_reads_the_section_and_the_files() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp/qemu-service");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("section.sh"), "echo \"LUNAR-X hi\"\n").unwrap();
        fs::write(dir.join("tool"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(dir.join("tool"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(dir.join("data"), "x").unwrap();
        let args = vec![
            dir.join("tool").display().to_string(),
            format!("{}=d/data", dir.join("data").display()),
        ];
        let (section, info, files) =
            prepare(&dir.join("section.sh"), &args, Some(" a=1 "), 30).unwrap();
        assert_eq!(section.text, "echo \"LUNAR-X hi\"\n");
        assert_eq!(info.bytes, 18);
        assert_eq!(section.cmdline_extra.as_deref(), Some("a=1"));
        assert_eq!(section.extra_timeout, 30);
        assert_eq!(section.files[0].0, "tool");
        assert_eq!(section.files[0].2, 0o755);
        assert_eq!(
            (section.files[1].0.as_str(), section.files[1].2),
            ("d/data", 0o644)
        );
        assert_eq!(files[1].dest, "d/data");
        let options = qemu::Options {
            timeout_secs: 120,
            smp: 1,
            section: Some(section),
        };
        assert_eq!(options.timeout(), 150);
        assert_eq!(options.cmdline(), format!("{} a=1", qemu::KERNEL_CMDLINE));
        fs::write(dir.join("bad.sh"), "echo LUNAR-DONE\n").unwrap();
        assert!(is_config_error(
            &prepare(&dir.join("bad.sh"), &[], None, 0).unwrap_err()
        ));
    }
}
