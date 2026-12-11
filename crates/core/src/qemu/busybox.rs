// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::io::Read;
use std::ops::Range;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::config::Qemu;
use crate::infra::error::{ErrorDetails, ErrorExt, ResultExt, invocation_or, location};
use crate::infra::home::{self, Home};
use crate::infra::runner::{Mounts, RunSpec, Runner};
use crate::source::content;

pub const CACHE_DIR: &str = "cache/qemu";
pub const BINARY_NAME: &str = "busybox";
pub const PACKAGE_MEMBER: &str = "./usr/bin/busybox";
const DOWNLOAD_LIMIT: u64 = 64 * 1024 * 1024;
const HASH_DIR_LENGTH: usize = 12;
const AR_MAGIC: &[u8] = b"!<arch>\n";
const AR_HEADER: usize = 60;
const ELF_MAGIC: &[u8] = b"\x7fELF";
const ELF_CLASS_64: u8 = 2;
const ELF_LITTLE_ENDIAN: u8 = 1;
const EM_AARCH64: u16 = 183;
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
const PT_INTERP: u32 = 3;
const PT_DYNAMIC: u32 = 2;

#[derive(Debug, Clone, Serialize)]
pub struct Busybox {
    pub url: String,
    pub package_sha256: String,
    pub sha256: String,
    pub bytes: u64,
    pub downloaded: bool,
    pub extracted: bool,
    #[serde(skip)]
    pub path: PathBuf,
}

fn deb_relative(sha256: &str) -> PathBuf {
    Path::new(CACHE_DIR).join(format!("busybox-{}.deb", &sha256[..HASH_DIR_LENGTH]))
}

fn binary_relative(sha256: &str) -> PathBuf {
    Path::new(CACHE_DIR).join(format!("busybox-{}", &sha256[..HASH_DIR_LENGTH]))
}

pub fn ar_members(data: &[u8]) -> Result<Vec<(String, Range<usize>)>> {
    if !data.starts_with(AR_MAGIC) {
        bail!("not an ar archive (a Debian package starts with \"!<arch>\")");
    }
    let mut members = Vec::new();
    let mut pos = AR_MAGIC.len();
    while pos < data.len() {
        let header = data
            .get(pos..pos + AR_HEADER)
            .ok_or_else(|| anyhow!("ar archive is truncated in a header at offset {pos}"))?;
        if &header[58..60] != b"`\n" {
            bail!("ar archive has a bad header at offset {pos}");
        }
        let name = String::from_utf8_lossy(&header[..16])
            .trim_end()
            .trim_end_matches('/')
            .to_string();
        let size: usize = std::str::from_utf8(&header[48..58])
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .ok_or_else(|| anyhow!("ar member {name} has an invalid size"))?;
        let start = pos + AR_HEADER;
        let end = start
            .checked_add(size)
            .filter(|end| *end <= data.len())
            .ok_or_else(|| anyhow!("ar member {name} is truncated"))?;
        members.push((name, start..end));
        pos = end + (size & 1);
    }
    Ok(members)
}

pub fn data_member(package: &[u8]) -> Result<(String, Range<usize>)> {
    ar_members(package)?
        .into_iter()
        .find(|(name, _)| name.starts_with("data.tar"))
        .ok_or_else(|| anyhow!("the package has no data.tar member"))
}

pub fn check_elf(data: &[u8]) -> Result<()> {
    if data.len() < 64 || !data.starts_with(ELF_MAGIC) {
        bail!("not an ELF file");
    }
    if data[4] != ELF_CLASS_64 || data[5] != ELF_LITTLE_ENDIAN {
        bail!("not a 64-bit little-endian ELF file");
    }
    let u16_at = |at: usize| u16::from_le_bytes([data[at], data[at + 1]]);
    let u32_at =
        |at: usize| u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
    let machine = u16_at(18);
    if machine != EM_AARCH64 {
        bail!("ELF machine {machine} is not aarch64 (183)");
    }
    let kind = u16_at(16);
    if kind != ET_EXEC && kind != ET_DYN {
        bail!("ELF type {kind} is not an executable");
    }
    let phoff = u64::from_le_bytes(data[32..40].try_into().expect("8 bytes")) as usize;
    let phentsize = u16_at(54) as usize;
    let phnum = u16_at(56) as usize;
    for index in 0..phnum {
        let at = phoff + index * phentsize;
        if data.len() < at + 4 {
            bail!("ELF program headers are truncated");
        }
        match u32_at(at) {
            PT_INTERP => bail!("the ELF file needs a dynamic loader; it is not statically linked"),
            PT_DYNAMIC if kind == ET_EXEC => {
                bail!("the ELF file is dynamically linked; it is not statically linked")
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn extract_argv(archive: &Path, out: &Path) -> Vec<String> {
    vec![
        "tar".to_string(),
        "-xf".to_string(),
        archive.to_string_lossy().into_owned(),
        "-C".to_string(),
        out.to_string_lossy().into_owned(),
        "--no-same-owner".to_string(),
        PACKAGE_MEMBER.to_string(),
    ]
}

/// The network error of a busybox download: `status` is the HTTP status,
/// `None` when the host could not be reached or the body was cut. It names
/// the configured URL and runs the failed command again.
fn download_error_details(status: Option<u16>) -> ErrorDetails {
    let (code, hint) = match status {
        Some(404) => (
            "network.not_found",
            "check qemu.busybox_url in lunar.toml, then retry",
        ),
        Some(_) => (
            "network.unreachable",
            "check qemu.busybox_url in lunar.toml and access to it, then retry",
        ),
        None => (
            "network.unreachable",
            "check network access to the host of qemu.busybox_url, then retry",
        ),
    };
    ErrorDetails::new(code)
        .at(location("lunar.toml", None, Some("qemu.busybox_url")))
        .hint(hint)
        .next(invocation_or(|| "lunar verify qemu --help".to_string()))
}

fn download(url: &str) -> Result<Vec<u8>> {
    download_via(url, ureq::Proxy::try_from_env())
}

/// [`download`] through `proxy` (the proxy of the environment, or none).
fn download_via(url: &str, proxy: Option<ureq::Proxy>) -> Result<Vec<u8>> {
    crate::infra::progress::step(
        crate::infra::progress::Verb::Fetching,
        "busybox package",
        |step| {
            let agent: ureq::Agent = ureq::Agent::config_builder()
                .timeout_connect(Some(Duration::from_secs(30)))
                .timeout_global(Some(Duration::from_secs(300)))
                .http_status_as_error(false)
                .user_agent(concat!("lunar/", env!("CARGO_PKG_VERSION")))
                .proxy(proxy)
                .build()
                .into();
            crate::infra::progress::detail(&format!("busybox: GET {url}"));
            let response = agent.get(url).call().map_err(|err| {
                anyhow!("cannot reach {url}: {err}").coded(download_error_details(None))
            })?;
            let code = response.status().as_u16();
            if code != 200 {
                return Err(anyhow!("{url}: HTTP {code}").coded(download_error_details(Some(code))));
            }
            let total = response
                .headers()
                .get("content-length")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse().ok());
            let mut reader = response
                .into_body()
                .into_with_config()
                .limit(DOWNLOAD_LIMIT)
                .reader();
            let mut bytes = Vec::new();
            let mut buffer = [0u8; 65536];
            loop {
                let n = match reader.read(&mut buffer) {
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    result => result
                        .with_context(|| format!("download of {url} was interrupted"))
                        .coded(download_error_details(None))?,
                };
                if n == 0 {
                    break;
                }
                bytes.extend_from_slice(&buffer[..n]);
                step.transfer(bytes.len() as u64, total);
            }
            Ok(bytes)
        },
    )
}

fn sha256_hex(data: &[u8]) -> String {
    content::hex(&Sha256::digest(data))
}

fn package_bytes(home: &Home, config: &Qemu) -> Result<(Vec<u8>, bool)> {
    let relative = deb_relative(&config.busybox_sha256);
    let path = home.join(&relative)?;
    if let Ok(bytes) = fs::read(&path) {
        if sha256_hex(&bytes) == config.busybox_sha256 {
            return Ok((bytes, false));
        }
        crate::infra::progress::note(&format!(
            "busybox: {} does not match qemu.busybox_sha256; downloading it again",
            path.display()
        ));
        home.remove_tree(&relative)?;
    }
    let bytes = download(&config.busybox_url)?;
    let actual = sha256_hex(&bytes);
    if actual != config.busybox_sha256 {
        bail!(
            "{} has sha256 {actual} but qemu.busybox_sha256 is {}",
            config.busybox_url,
            config.busybox_sha256
        );
    }
    let stage = format!("{}.part-{}", relative.display(), std::process::id());
    home.write(&stage, &bytes)?;
    home.rename(&stage, &relative)?;
    Ok((bytes, true))
}

fn cached_binary(home: &Home, config: &Qemu) -> Result<Option<(PathBuf, Vec<u8>)>> {
    let dir = home.join(binary_relative(&config.busybox_sha256))?;
    let path = dir.join(BINARY_NAME);
    let (Ok(bytes), Ok(recorded)) = (
        fs::read(&path),
        fs::read_to_string(dir.join(format!("{BINARY_NAME}.sha256"))),
    ) else {
        return Ok(None);
    };
    if sha256_hex(&bytes) != recorded.trim() || check_elf(&bytes).is_err() {
        return Ok(None);
    }
    Ok(Some((path, bytes)))
}

fn scratch_name() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    )
}

fn unpack(home: &Home, runner: &Runner, package: &[u8]) -> Result<Vec<u8>> {
    crate::infra::progress::step(
        crate::infra::progress::Verb::Staging,
        "busybox package",
        |_| {
            let (member, range) = data_member(package)?;
            let stage_relative = format!("{CACHE_DIR}/.stage-{}", scratch_name());
            let stage = home.join(&stage_relative)?;
            let outcome = (|| -> Result<Vec<u8>> {
                let src = stage.join("src");
                let out = stage.join("out");
                fs::create_dir_all(&src)
                    .with_context(|| format!("cannot create {}", src.display()))?;
                fs::create_dir_all(&out)
                    .with_context(|| format!("cannot create {}", out.display()))?;
                fs::write(src.join(&member), &package[range])
                    .with_context(|| format!("cannot write {}", src.join(&member).display()))?;
                let mounts = Mounts {
                    src,
                    out,
                    toolchains: Vec::new(),
                    ccache: None,
                    modules: None,
                    home: stage.join("home"),
                    tmp: stage.join("tmp"),
                };
                let view = runner.view(&mounts)?;
                let log = stage.join("extract.log");
                crate::infra::progress::detail(&format!(
                    "busybox: extracting {PACKAGE_MEMBER} from {member}"
                ));
                let result = runner.run(
                    &mounts,
                    &RunSpec {
                        argv: extract_argv(&view.src.join(&member), &view.out),
                        workdir: Some(view.out.clone()),
                        log: Some(log.clone()),
                        ..RunSpec::default()
                    },
                )?;
                if !result.success() {
                    bail!(
                        "tar failed on {member} (exit {}):\n{}",
                        result
                            .exit_code
                            .map_or_else(|| "signal".to_string(), |code| code.to_string()),
                        fs::read_to_string(&log).unwrap_or_default().trim_end()
                    );
                }
                let extracted = mounts.out.join(PACKAGE_MEMBER);
                fs::read(&extracted).with_context(|| format!("the package has no {PACKAGE_MEMBER}"))
            })();
            let _ = home::remove_tree(&stage);
            outcome
        },
    )
}

pub fn ensure(home: &Home, runner: &Runner, config: &Qemu) -> Result<Busybox> {
    let summary = |path: PathBuf, bytes: &[u8], downloaded: bool, extracted: bool| Busybox {
        url: config.busybox_url.clone(),
        package_sha256: config.busybox_sha256.clone(),
        sha256: sha256_hex(bytes),
        bytes: bytes.len() as u64,
        downloaded,
        extracted,
        path,
    };
    if let Some((path, bytes)) = cached_binary(home, config)? {
        return Ok(summary(path, &bytes, false, false));
    }
    let (package, downloaded) = package_bytes(home, config)?;
    let binary = unpack(home, runner, &package)?;
    check_elf(&binary).context("the busybox of the package is not usable in the guest")?;
    let relative = binary_relative(&config.busybox_sha256);
    let stage = format!("{}.part-{}", relative.display(), scratch_name());
    let stage_dir = home.join(&stage)?;
    fs::create_dir_all(&stage_dir)
        .with_context(|| format!("cannot create {}", stage_dir.display()))?;
    let staged = stage_dir.join(BINARY_NAME);
    fs::write(&staged, &binary).with_context(|| format!("cannot write {}", staged.display()))?;
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))?;
    fs::write(
        stage_dir.join(format!("{BINARY_NAME}.sha256")),
        format!("{}\n", sha256_hex(&binary)),
    )?;
    home.remove_tree(&relative)?;
    home.rename(&stage, &relative)?;
    let path = home.join(&relative)?.join(BINARY_NAME);
    Ok(summary(path, &binary, downloaded, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The URL of a local server that answers one request with `response`
    /// and closes the connection.
    fn serve_once(response: &'static [u8]) -> String {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut request = Vec::new();
            let mut buffer = [0u8; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => request.extend_from_slice(&buffer[..n]),
                }
            }
            let _ = stream.write_all(response);
        });
        format!("http://{addr}/busybox.deb")
    }

    #[test]
    fn download_errors_distinguish_missing_packages_from_unreachable_hosts() {
        for (url, code) in [
            (
                serve_once(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
                "network.not_found",
            ),
            (
                serve_once(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
                "network.unreachable",
            ),
            // The body ends before its Content-Length.
            (
                serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nConnection: close\r\n\r\npartial"),
                "network.unreachable",
            ),
            // The connection closes without a response.
            (serve_once(b""), "network.unreachable"),
        ] {
            // Without the proxy of the environment: the server is local.
            let err = download_via(&url, None).unwrap_err();
            let report = crate::infra::error::error_report(&err);
            assert_eq!(report.code, code, "{url}: {err:#}");
            assert_eq!(report.exit_code, crate::infra::report::EXIT_FAILURE);
            assert_eq!(report.at.as_deref(), Some("lunar.toml: qemu.busybox_url"));
            assert!(report.hint.is_some_and(|hint| !hint.is_empty()));
            assert_eq!(report.next, ["lunar verify qemu --help"]);
        }
    }

    fn ar(members: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = AR_MAGIC.to_vec();
        for (name, data) in members {
            out.extend(
                format!(
                    "{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
                    0,
                    0,
                    0,
                    "100644",
                    data.len()
                )
                .bytes(),
            );
            out.extend(*data);
            if data.len() % 2 == 1 {
                out.push(b'\n');
            }
        }
        out
    }

    fn elf(machine: u16, kind: u16, program_headers: &[u32]) -> Vec<u8> {
        let mut data = vec![0u8; 64 + program_headers.len() * 56];
        data[..4].copy_from_slice(ELF_MAGIC);
        data[4] = ELF_CLASS_64;
        data[5] = ELF_LITTLE_ENDIAN;
        data[16..18].copy_from_slice(&kind.to_le_bytes());
        data[18..20].copy_from_slice(&machine.to_le_bytes());
        data[32..40].copy_from_slice(&64u64.to_le_bytes());
        data[54..56].copy_from_slice(&56u16.to_le_bytes());
        data[56..58].copy_from_slice(&(program_headers.len() as u16).to_le_bytes());
        for (index, kind) in program_headers.iter().enumerate() {
            let at = 64 + index * 56;
            data[at..at + 4].copy_from_slice(&kind.to_le_bytes());
        }
        data
    }

    #[test]
    fn debian_packages_are_split_into_members() {
        let package = ar(&[
            ("debian-binary", b"2.0\n"),
            ("control.tar.xz", b"abc"),
            ("data.tar.xz", b"payload"),
        ]);
        let members = ar_members(&package).unwrap();
        let names: Vec<&str> = members.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["debian-binary", "control.tar.xz", "data.tar.xz"]);
        let (name, range) = data_member(&package).unwrap();
        assert_eq!(name, "data.tar.xz");
        assert_eq!(&package[range], b"payload");
    }

    #[test]
    fn damaged_packages_are_rejected() {
        assert!(ar_members(b"not an archive").is_err());
        let package = ar(&[("data.tar.xz", b"payload")]);
        assert!(ar_members(&package[..package.len() - 3]).is_err());
        assert!(ar_members(&package[..20]).is_err());
        assert!(data_member(&ar(&[("debian-binary", b"2.0\n")])).is_err());
    }

    #[test]
    fn only_static_aarch64_executables_pass() {
        assert!(check_elf(&elf(EM_AARCH64, ET_EXEC, &[1, 1])).is_ok());
        assert!(check_elf(&elf(EM_AARCH64, ET_DYN, &[1, PT_DYNAMIC])).is_ok());
        assert!(
            check_elf(&elf(62, ET_EXEC, &[1]))
                .unwrap_err()
                .to_string()
                .contains("not aarch64")
        );
        assert!(check_elf(&elf(EM_AARCH64, ET_DYN, &[1, PT_INTERP])).is_err());
        assert!(check_elf(&elf(EM_AARCH64, ET_EXEC, &[PT_DYNAMIC])).is_err());
        assert!(check_elf(&elf(EM_AARCH64, 1, &[])).is_err());
        assert!(check_elf(b"#!/bin/sh\n").is_err());
        assert!(check_elf(&[]).is_err());
    }

    #[test]
    fn extraction_command_is_built() {
        assert_eq!(
            extract_argv(Path::new("/lunar/src/data.tar.xz"), Path::new("/lunar/out")),
            [
                "tar",
                "-xf",
                "/lunar/src/data.tar.xz",
                "-C",
                "/lunar/out",
                "--no-same-owner",
                "./usr/bin/busybox"
            ]
        );
    }

    #[test]
    fn cache_paths_use_the_pinned_hash() {
        let hash = "c833be48abfa16bc19c4966ec93e289ff1ce5d2f1476cad3a57bd105378cd15c";
        assert_eq!(
            deb_relative(hash),
            Path::new("cache/qemu/busybox-c833be48abfa.deb")
        );
        assert_eq!(
            binary_relative(hash),
            Path::new("cache/qemu/busybox-c833be48abfa")
        );
    }
}
