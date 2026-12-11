// SPDX-License-Identifier: Apache-2.0
//! Rust plugins of vendors: `[entry] cargo = "<package>"` of plugin.toml
//! names a package whose binary of the same name lunar builds with the
//! Rust toolchain of the host (the `cargo` and `rustc` of `rustc --print
//! sysroot`). The package is the plugin directory itself (`Cargo.toml` and
//! `Cargo.lock` there), built with its own Cargo files below
//! `$LUNAR_HOME/plugin-cache/vendor/<key>/_cargo`: the binary is kept by
//! the SHA-256 of the plugin directory's files and the fetch stamp by the
//! SHA-256 of its Cargo.lock, so that a locked commit and a vendor working
//! tree (`--vendor-dir`) with the same files share them.
//!
//! `lunar plugin fetch` fetches the dependencies (`cargo fetch --locked`)
//! into the vendor's Cargo home, `_cargo/home`. A plugin of `lunar`
//! fetches on the host when its permission is host (a private git
//! dependency needs the user's credentials, and such a plugin runs on the
//! host anyway), else in the network sandbox. Every Rust plugin of a
//! vendor without features, a sandbox one too, fetches on the host when
//! the vendor has a host Rust plugin that the project does not override
//! and that lunar.lock locks as declared (its dependencies are resolved
//! with the user's credentials), else in the network sandbox. The first `lunar plugin run` of a plugin builds it
//! offline (`--locked --offline`) with the isolation it runs with: a host
//! plugin on the host, a sandbox or network plugin in bubblewrap without
//! network, which reads the toolchain, the Cargo home and the extracted
//! plugin directory and writes only the plugin's own target directory.
//! The binary is kept by content key and plugin
//! (`_cargo/bin/<key>/<plugin>/<package>`), so later runs start it
//! directly.
//!
//! cargo runs in `/` with `--manifest-path`: it takes its configuration
//! from the working directory's ancestors and the Cargo home, so neither
//! the plugin's `.cargo/config.toml` (which could name programs for
//! cargo to run) nor the project's or the user's is read, and lunar
//! removes configuration and credential files from the Cargo home before
//! every run. The Cargo directory `_cargo` is lunar's user's alone (0700).

use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Read as _, Write};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result, bail};

use super::sandbox::{self, Bwrap};
use super::{Origin, Plugin, ResolvedEntry, tree};
use crate::infra::error::{ConfigError, ErrorDetails, ErrorExt};
use crate::infra::home::{Home, remove_tree};
use crate::infra::report::display_text;

/// The directory of a repository's Cargo files below its plugin caches. A
/// plugin's name has no `_`, so no plugin's cache is called that.
pub const CARGO_DIR: &str = "_cargo";
/// The most of a built binary that lunar copies.
const BINARY_LIMIT: u64 = 256 << 20;
/// The most of cargo's error output that a failure keeps.
const STDERR_TAIL: usize = 64 * 1024;
/// The files of a Cargo home that configure cargo or hold credentials:
/// removed before every run, so that what one run left cannot steer the
/// next.
const HOME_CONFIG: &[&str] = &["config", "config.toml", "credentials", "credentials.toml"];

/// The Rust toolchain that builds plugins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toolchain {
    pub sysroot: PathBuf,
    pub cargo: PathBuf,
    pub rustc: PathBuf,
}

fn build_unavailable(subject: &str, reason: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "lunar builds {subject} with cargo, and this host has no Rust toolchain: {reason}"
    )
    .coded(
        ErrorDetails::new("plugin.build_unavailable")
            .why("lunar builds a vendor's Rust plugin with the cargo and rustc of `rustc --print sysroot`")
            .hint("install Rust (https://rustup.rs) so that rustc is in PATH")
            .next("rustc --print sysroot"),
    )
}

/// The toolchain of `rustc --print sysroot` of PATH, run in `/` so that no
/// `rust-toolchain.toml` picks another; `plugin.build_unavailable` without
/// one.
pub fn toolchain(subject: &str) -> Result<Toolchain> {
    let output = Command::new("rustc")
        .args(["--print", "sysroot"])
        .current_dir("/")
        .stdin(Stdio::null())
        .output();
    let output = match output {
        Ok(output) if output.status.success() => output,
        Ok(output) => {
            return Err(build_unavailable(
                subject,
                &format!(
                    "`rustc --print sysroot` failed: {}",
                    display_text(String::from_utf8_lossy(&output.stderr).trim())
                ),
            ));
        }
        Err(err) => {
            return Err(build_unavailable(
                subject,
                &format!("cannot run rustc: {err}"),
            ));
        }
    };
    let sysroot = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    if !sysroot.is_absolute() {
        return Err(build_unavailable(
            subject,
            "rustc printed no absolute sysroot",
        ));
    }
    let cargo = sysroot.join("bin/cargo");
    let rustc = sysroot.join("bin/rustc");
    for program in [&cargo, &rustc] {
        if !crate::infra::runner::is_executable_file(program) {
            return Err(build_unavailable(
                subject,
                &format!("{} is not an executable file", program.display()),
            ));
        }
    }
    Ok(Toolchain {
        sysroot,
        cargo,
        rustc,
    })
}

/// The shared libraries of the sysroot's lib/ that rustc loads.
const RUSTC_LIBRARIES: &[&str] = &["librustc_driver", "libLLVM", "libstd-"];

/// What a sandbox mounts of `toolchain`, read-only: nothing for a sysroot
/// under /usr (the sandbox has /usr), otherwise cargo, rustc, lib/rustlib
/// and the shared libraries rustc loads, never the rest of the sysroot (a
/// sysroot of ~/.local would bring the user's files into the sandbox).
fn toolchain_binds(toolchain: &Toolchain) -> Vec<PathBuf> {
    if toolchain.sysroot.starts_with("/usr") {
        return Vec::new();
    }
    let lib = toolchain.sysroot.join("lib");
    let mut binds = vec![
        toolchain.cargo.clone(),
        toolchain.rustc.clone(),
        lib.join("rustlib"),
    ];
    let mut libraries: Vec<PathBuf> = fs::read_dir(&lib)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name())
        .filter(|name| {
            let name = name.to_string_lossy();
            name.contains(".so") && RUSTC_LIBRARIES.iter().any(|p| name.starts_with(p))
        })
        .map(|name| lib.join(name))
        .collect();
    libraries.sort();
    binds.extend(libraries);
    binds
}

/// Where the Cargo files of a vendor repository and one of its plugins are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// `_cargo` of the vendor repository.
    pub base: PathBuf,
    /// The Cargo home: the dependencies.
    pub home: PathBuf,
    /// The stamp that `lunar plugin fetch` writes for a commit once its
    /// dependencies are in the Cargo home.
    pub fetched: PathBuf,
    /// The plugin's own target directory at the commit.
    pub target: PathBuf,
    /// The built binary.
    pub binary: PathBuf,
    /// Whether the directories are lunar's user's alone (0700) and their
    /// files opened level by level ([`global_file`]): a global plugin's.
    pub private: bool,
}

/// The paths of a vendor's plugin `plugin` whose directory has the
/// content key `content` ([`content_key`]) and whose Cargo.lock the key
/// `lock`, for its entry `package`, in the Cargo directory of the vendor
/// repository `url`.
pub fn vendor_paths(
    home: &Home,
    url: &str,
    content: &str,
    lock: &str,
    plugin: &str,
    package: &str,
) -> Result<Paths> {
    let normalized = crate::config::trust::normalize(url).unwrap_or_else(|_| url.to_string());
    let base = home.join(super::run::cache_relative(
        &Origin::Vendor {
            id: String::new(),
            owner: String::new(),
            url: normalized,
            path: String::new(),
            commit: String::new(),
        },
        CARGO_DIR,
        Path::new("/"),
    ))?;
    Ok(Paths {
        home: base.join("home"),
        fetched: base.join("fetched").join(lock),
        target: base.join("target").join(content).join(plugin),
        binary: base.join("bin").join(content).join(plugin).join(package),
        base,
        private: false,
    })
}

/// The paths of a global plugin `plugin` ([`vendor_paths`]) in the cache
/// of the global plugins `cache`, which discovery checked: below
/// `<cache>/<key of the normalized URL>/_cargo`, whichever project lunar
/// runs in, so that dependencies fetched outside a project build inside
/// one.
pub fn global_paths(
    cache: &Path,
    url: &str,
    content: &str,
    lock: &str,
    plugin: &str,
    package: &str,
) -> Paths {
    use sha2::{Digest, Sha256};
    let normalized = crate::config::trust::normalize(url).unwrap_or_else(|_| url.to_string());
    let key = crate::source::content::hex(&Sha256::digest(normalized.as_bytes()))[..16].to_string();
    let base = cache.join(key).join(CARGO_DIR);
    Paths {
        home: base.join("home"),
        fetched: base.join("fetched").join(lock),
        target: base.join("target").join(content).join(plugin),
        binary: base.join("bin").join(content).join(plugin).join(package),
        base,
        private: true,
    }
}

/// The top-level directories a vendor plugin's content key leaves out:
/// what a developer's `cargo build` leaves in a working tree. The build
/// and the hook sandboxes hide them ([`key_skipped`]), so that nothing
/// the key leaves out is an input.
const KEY_SKIPS: &[&str] = &["target", ".git"];

/// The directories of [`KEY_SKIPS`] at the top of `dir` (directories, not
/// links to one), which [`content_key`] leaves out: a sandbox that shows
/// `dir` hides each under an empty read-only tmpfs.
pub fn key_skipped(dir: &Path) -> Vec<&'static str> {
    KEY_SKIPS
        .iter()
        .copied()
        .filter(|name| fs::symlink_metadata(dir.join(name)).is_ok_and(|meta| meta.is_dir()))
        .collect()
}

/// Appends the bubblewrap arguments that hide the [`key_skipped`]
/// directories of `dir`, shown at `inside` in the sandbox, under an empty
/// read-only tmpfs.
pub(crate) fn hide_key_skipped(args: &mut Vec<OsString>, dir: &Path, inside: &Path) {
    for name in key_skipped(dir) {
        let path = inside.join(name);
        for op in ["--tmpfs", "--remount-ro"] {
            args.push(op.into());
            args.push(path.clone().into_os_string());
        }
    }
}

/// The most of a vendor plugin directory that its content key reads.
const KEY_LIMIT: u64 = 256 << 20;

/// The SHA-256 (hex) of the files of the directory `dir`: each relative
/// path in sorted order, then its permission bits, length and contents (a symbolic link's
/// target, never followed). The top-level directories `target` and `.git`
/// are left out (a file or a link of that name counts); the sandboxes
/// that build or run the plugin hide them ([`hide_key_skipped`]). A FIFO,
/// a socket or a device is an error, never opened, and no read goes past
/// [`KEY_LIMIT`].
pub fn content_key(dir: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    fn walk(root: &Path, relative: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
        let dir = root.join(relative);
        let mut entries: Vec<_> = fs::read_dir(&dir)
            .with_context(|| format!("cannot read {}", dir.display()))?
            .collect::<std::io::Result<_>>()
            .with_context(|| format!("cannot read {}", dir.display()))?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name();
            let is_dir = entry.file_type()?.is_dir();
            if is_dir
                && relative.as_os_str().is_empty()
                && KEY_SKIPS
                    .iter()
                    .any(|skip| name == std::ffi::OsStr::new(skip))
            {
                continue;
            }
            let path = relative.join(&name);
            if is_dir {
                walk(root, &path, out)?;
            } else {
                out.push(path);
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    walk(dir, Path::new(""), &mut files)?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    for file in &files {
        let path = dir.join(file);
        let meta = fs::symlink_metadata(&path)
            .with_context(|| format!("cannot inspect {}", path.display()))?;
        let bytes = if meta.file_type().is_symlink() {
            fs::read_link(&path)
                .with_context(|| format!("cannot read {}", path.display()))?
                .into_os_string()
                .into_encoded_bytes()
        } else if !meta.is_file() {
            // A FIFO would block the read, a device would never end it.
            bail!(
                "{} is not a regular file, a directory or a link (a FIFO, a socket or a device), which lunar does not read in a plugin directory",
                path.display()
            );
        } else {
            let opened = fs::OpenOptions::new()
                .read(true)
                .custom_flags(tree::no_follow())
                .open(&path)
                .with_context(|| format!("cannot read {}", path.display()))?;
            if !opened
                .metadata()
                .with_context(|| format!("cannot inspect {}", path.display()))?
                .is_file()
            {
                bail!("{} changed while lunar read it", path.display());
            }
            // Never more than the key may still take, plus one byte to
            // tell that it is too much.
            let mut bytes = Vec::new();
            opened
                .take(KEY_LIMIT - total + 1)
                .read_to_end(&mut bytes)
                .with_context(|| format!("cannot read {}", path.display()))?;
            bytes
        };
        total += bytes.len() as u64;
        if total > KEY_LIMIT {
            bail!(
                "{} holds more than {} MiB, which lunar does not build",
                dir.display(),
                KEY_LIMIT >> 20
            );
        }
        hasher.update(file.as_os_str().as_encoded_bytes());
        hasher.update([0]);
        // The permission bits: an executable build script or a file the
        // build cannot read is another input.
        hasher.update((meta.permissions().mode() & 0o7777).to_le_bytes());
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    Ok(crate::source::content::hex(&hasher.finalize()))
}

/// The SHA-256 (hex) of `bytes`.
fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    crate::source::content::hex(&Sha256::digest(bytes))
}

/// What lunar builds for `plugin` (with a `cargo` entry): the root of its
/// Cargo package or workspace, the package, and the Cargo paths; `None`
/// for a plugin without a `cargo` entry or of the project. A vendor's or
/// a global plugin's directory without `Cargo.toml` or `Cargo.lock` is an
/// error. A global plugin's paths are in the cache of the global plugins
/// ([`global_paths`]), not in `home`.
pub fn package_of(home: &Home, plugin: &Plugin) -> Result<Option<(PathBuf, String, Paths)>> {
    let Some(package) = plugin.manifest.entry.cargo.as_deref() else {
        return Ok(None);
    };
    let url = match &plugin.origin {
        Origin::Project => return Ok(None),
        Origin::Vendor { url, .. } | Origin::Global { url, .. } => url,
    };
    let root = plugin.dir.clone();
    let lock = match tree::read_below(&root, Path::new("Cargo.lock"), BINARY_LIMIT) {
        Ok(bytes) if root.join("Cargo.toml").is_file() => bytes,
        _ => {
            return Err(ConfigError::new(format!(
                "plugin {} of {}: its entry is the Cargo package {package}, and a vendor's Rust plugin is a Cargo package of its own: its directory needs Cargo.toml and Cargo.lock",
                plugin.name,
                plugin.origin.label()
            ))
            .with_code("config.invalid")
            .with_hint("commit Cargo.toml and Cargo.lock in the plugin directory of the vendor repository, then lock the vendor again")
            .with_next(match &plugin.origin {
                Origin::Global { id, .. } => format!("lunar vendor update --global {id}"),
                _ => "lunar vendor lock".to_string(),
            })
            .into());
        }
    };
    let content = content_key(&root)?;
    let lock = sha256(&lock);
    let paths = match &plugin.origin {
        Origin::Global { cache, .. } => {
            global_paths(cache, url, &content, &lock, &plugin.name, package)
        }
        _ => vendor_paths(home, url, &content, &lock, &plugin.name, package)?,
    };
    Ok(Some((root, package.to_string(), paths)))
}

/// The paths of `plugin`, a vendor's plugin with a
/// `cargo` entry; `None` for any other plugin.
pub fn plugin_paths(home: &Home, plugin: &Plugin) -> Option<Paths> {
    package_of(home, plugin)
        .ok()
        .flatten()
        .map(|(_, _, paths)| paths)
}

/// The built binary of `plugin`, when there is one.
pub fn built(home: &Home, plugin: &Plugin) -> Option<PathBuf> {
    let paths = plugin_paths(home, plugin)?;
    present(plugin, &paths.binary, true)
        .ok()?
        .then_some(paths.binary)
}

fn is_binary(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Whether the file `path` of the Cargo paths of `plugin` is there, an
/// executable one for `executable`. For a global plugin it is opened from
/// the checked cache ([`global_file`]); an error when something other than
/// lunar's user's own files is in the way.
fn present(plugin: &Plugin, path: &Path, executable: bool) -> Result<bool> {
    if let Origin::Global { cache, .. } = &plugin.origin {
        return global_file(cache, path, executable);
    }
    Ok(if executable {
        is_binary(path)
    } else {
        path.is_file()
    })
}

/// Whether the file `path` below the cache of the global plugins `cache`
/// is there: opened from the cache down through directories only, none a
/// link and each, with the file, lunar's user's alone
/// ([`tree::open_own_below`]), so that only lunar's user can have put it
/// there. The cache itself was checked when the plugin was found (outside
/// the project, safe ancestors) and must still be lunar's user's alone.
fn global_file(cache: &Path, path: &Path, executable: bool) -> Result<bool> {
    let rules = crate::global::CACHE_RULES;
    let Some(dir) = rules.own_dir(cache)? else {
        return Ok(false);
    };
    let Ok(relative) = path.strip_prefix(cache) else {
        bail!(
            "{} is not in the cache of the global plugins {}",
            path.display(),
            cache.display()
        );
    };
    match tree::open_own_below(&dir, relative) {
        Ok(file) => {
            let mode = file
                .metadata()
                .with_context(|| format!("cannot inspect {}", path.display()))?
                .permissions()
                .mode();
            Ok(!executable || mode & 0o111 != 0)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(rules
            .unusable(
                format!(
                    "cannot use {} of {} (lunar opens it level by level, follows no link and takes only its user's own files): {err}",
                    relative.display(),
                    cache.display()
                ),
                path,
            )
            .into()),
    }
}

/// Makes the directory `dir` and what is missing above it: lunar's user's
/// alone (0700) when `private`, for a global plugin, whose files are
/// opened level by level ([`global_file`]).
fn make_dir(dir: &Path, private: bool) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    if private {
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .with_context(|| format!("cannot create {}", dir.display()))
}

/// Removes the configuration and credential files of the Cargo home
/// `dir` ([`HOME_CONFIG`]).
fn clean_home(dir: &Path) -> Result<()> {
    for name in HOME_CONFIG {
        let path = dir.join(name);
        match fs::symlink_metadata(&path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("cannot inspect {}", path.display()));
            }
            Ok(metadata) if metadata.is_dir() => remove_tree(&path)?,
            Ok(_) => fs::remove_file(&path)
                .with_context(|| format!("cannot remove {}", path.display()))?,
        }
    }
    Ok(())
}

/// The whole environment of cargo in a sandbox or without lunar's: `PATH`
/// and `LANG` of lunar's environment, then `own`.
fn clean_env(own: &[(&str, &Path)]) -> Vec<(String, OsString)> {
    let mut env: Vec<(String, OsString)> = std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value)))
        .filter(|(key, _)| key == "PATH" || key == "LANG")
        .collect();
    env.sort();
    env.extend(
        own.iter()
            .map(|(key, value)| (key.to_string(), value.as_os_str().to_os_string())),
    );
    env.push(("CARGO_TERM_COLOR".to_string(), "never".into()));
    env
}

/// Runs `command` (cargo), reporting its stderr as step messages; on failure, the error keeps the last [`STDERR_TAIL`] bytes.
pub(crate) fn run_cargo(mut command: Command, what: &str, object: &str) -> Result<(), String> {
    crate::infra::progress::step(
        if what == "cargo fetch" {
            crate::infra::progress::Verb::Fetching
        } else {
            crate::infra::progress::Verb::Compiling
        },
        object,
        |step| {
            let mut child = command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|err| format!("cannot start cargo: {err}"))?;
            let mut tail: Vec<u8> = Vec::new();
            if let Some(stderr) = child.stderr.take() {
                let mut reader = BufReader::new(stderr);
                let mut line = Vec::new();
                loop {
                    line.clear();
                    match reader
                        .by_ref()
                        .take(STDERR_TAIL as u64)
                        .read_until(b'\n', &mut line)
                    {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    let text = String::from_utf8_lossy(&line);
                    step.message(&display_text(text.trim_end()));
                    tail.extend_from_slice(&line);
                    if tail.len() > STDERR_TAIL {
                        tail.drain(..tail.len() - STDERR_TAIL);
                    }
                }
            }
            let status = child
                .wait()
                .map_err(|err| format!("cannot wait for cargo: {err}"))?;
            if status.success() {
                return Ok(());
            }
            Err(format!(
                "{what} failed ({status}): {}",
                display_text(String::from_utf8_lossy(&tail).trim())
            ))
        },
    )
}

/// How `lunar plugin fetch` runs `cargo fetch` for a vendor plugin.
#[derive(Debug, Clone)]
pub enum FetchIsolation {
    /// In bubblewrap with the host's network.
    Sandbox(Bwrap),
    /// On the host, with lunar's environment.
    Host,
}

/// Makes the Cargo directory of `paths` lunar's user's alone (0700): a
/// build that lunar does not finish may leave what a build script made,
/// set-id files included, before the sweep after the build.
fn close_base(paths: &Paths) -> Result<()> {
    fs::set_permissions(&paths.base, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("cannot set the mode of {}", paths.base.display()))
}

/// Fetches the dependencies of the vendor plugin `plugin` (with a `cargo`
/// entry), whose directory is its Cargo package, into the vendor's Cargo
/// home, then writes the stamp of its Cargo.lock.
pub fn fetch_vendor(home: &Home, plugin: &Plugin, isolation: &FetchIsolation) -> Result<()> {
    let Some((root, _, paths)) = package_of(home, plugin)? else {
        bail!("plugin {} has no Cargo package to fetch for", plugin.name);
    };
    fetch_into(
        home,
        &paths,
        &root,
        plugin.extracted_part(&root),
        &format!("plugin {} of {}", plugin.name, plugin.origin.label()),
        &format!("plugin {}", plugin.name),
        isolation,
    )
}

/// Fetches the dependencies of the Cargo package or workspace at `root`
/// into the Cargo home of `paths` and writes its fetch stamp; `subject`
/// and `normalized` name what is fetched in messages. `extracted` is
/// `root` again when lunar extracted it into the scratch directory: only
/// then may the sandbox bind it from there.
fn fetch_into(
    home: &Home,
    paths: &Paths,
    root: &Path,
    extracted: Option<&Path>,
    subject: &str,
    normalized: &str,
    isolation: &FetchIsolation,
) -> Result<()> {
    let global = paths.private;
    let toolchain = toolchain(&format!("the Rust plugins of {normalized}"))?;
    make_dir(&paths.home, global)?;
    close_base(paths)?;
    clean_home(&paths.home)?;
    let manifest = root.join("Cargo.toml");
    let mut command;
    match isolation {
        FetchIsolation::Host => {
            crate::infra::progress::detail(&format!(
                "plugins: fetching the Cargo dependencies of {normalized} on the host"
            ));
            command = Command::new(&toolchain.cargo);
            command
                .env("CARGO_HOME", &paths.home)
                .env("RUSTC", &toolchain.rustc)
                .env("CARGO_TERM_COLOR", "never")
                .current_dir("/");
        }
        FetchIsolation::Sandbox(bwrap) => {
            crate::infra::progress::detail(&format!(
                "plugins: fetching the Cargo dependencies of {normalized} in the network sandbox"
            ));
            let env = clean_env(&[
                ("CARGO_HOME", &paths.home),
                ("RUSTC", &toolchain.rustc),
                ("HOME", &paths.home),
            ]);
            let mut args = sandbox::system_args(true, bwrap.disable_userns, &env);
            for path in toolchain_binds(&toolchain) {
                sandbox::bind_path(&mut args, &path, false);
            }
            sandbox::bind_path(&mut args, root, false);
            sandbox::bind_path(&mut args, &paths.home, true);
            args.extend(["--chdir".into(), "/".into()]);
            let mut reach = sandbox::Reach::new(home, format!("the Cargo fetch of {subject}"));
            if let Some(extracted) = extracted {
                reach = reach.own(extracted, false);
            }
            command = sandbox::command(bwrap, args, &reach)?;
            command.arg(&toolchain.cargo).current_dir("/");
            close_descriptors(&mut command)?;
        }
    }
    command
        .arg("fetch")
        .arg("--locked")
        .arg("--manifest-path")
        .arg(&manifest);
    run_cargo(command, "cargo fetch", &format!("Cargo dependencies of {normalized}")).map_err(|reason| {
        anyhow::anyhow!("cannot fetch the Cargo dependencies of {subject}: {reason}")
            .coded(
                ErrorDetails::new("plugin.build_failed")
                    .why("lunar fetches the dependencies that Cargo.lock pins, so that the build needs no network")
                    .hint("check the network, and that Cargo.lock is up to date with Cargo.toml")
                    .next(if global {
                        "lunar plugin fetch --global"
                    } else {
                        "lunar plugin fetch"
                    }),
            )
    })?;
    if let Some(parent) = paths.fetched.parent() {
        make_dir(parent, global)?;
    }
    if global {
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(tree::no_follow())
            .open(&paths.fetched)
            .with_context(|| format!("cannot write {}", paths.fetched.display()))?;
    } else {
        fs::write(&paths.fetched, b"")
            .with_context(|| format!("cannot write {}", paths.fetched.display()))?;
    }
    Ok(())
}

/// Marks lunar's inherited descriptors close-on-exec in the child that
/// `command` starts (see [`super::run`]).
fn close_descriptors(command: &mut Command) -> Result<()> {
    let highest = super::run::highest_fd()?;
    // SAFETY: the closure only calls fcntl, which is async-signal-safe,
    // and allocates nothing.
    unsafe {
        command.pre_exec(move || super::run::close_on_exec_from_3(highest, -1));
    }
    Ok(())
}

/// How a Rust plugin is built: as it runs.
#[derive(Debug, Clone, Copy)]
pub enum BuildIsolation<'a> {
    /// In bubblewrap without network (a `sandbox` or `network` plugin).
    Sandbox(&'a Bwrap),
    /// On the host with lunar's environment (a `host` plugin).
    Host,
    /// On the host with the sandbox's environment and none of lunar's
    /// descriptors: a `sandbox` or `network` plugin that `--no-sandbox`
    /// runs on the host.
    Unisolated,
}

fn build_failed(plugin: &str, reason: &str) -> anyhow::Error {
    anyhow::anyhow!("cannot build the entry of plugin {plugin}: {reason}").coded(
        ErrorDetails::new("plugin.build_failed")
            .why("lunar builds a Rust plugin offline from the dependencies that `lunar plugin fetch` fetched")
            .hint("fetch the dependencies again, or fix the plugin in its repository and lock the fixed commit")
            .next("lunar plugin fetch"),
    )
}

/// The `plugin.not_fetched` error for a Rust plugin whose dependencies are
/// not fetched for its commit, or for its working tree.
fn not_fetched(plugin: &Plugin) -> ConfigError {
    let error = ConfigError::new(format!(
        "plugin {} of {} cannot be built: its Cargo dependencies are not fetched",
        plugin.name,
        plugin.origin.label()
    ))
    .with_code("plugin.not_fetched")
    .with_why(
        "lunar builds a Rust plugin without network, from the dependencies that only `lunar plugin fetch` downloads",
    );
    match &plugin.origin {
        super::Origin::Vendor { commit, .. } if commit.is_empty() => error
            .with_hint("fetch the Cargo dependencies of the vendor working tree's plugins")
            .with_next("lunar plugin fetch --vendor-dir <vendor working tree>"),
        super::Origin::Global { .. } => error
            .with_hint(
                "fetch the Cargo dependencies of the global plugins, in a project or outside one",
            )
            .with_next("lunar plugin fetch --global"),
        _ => error
            .with_hint("fetch the Cargo dependencies of the locked vendor plugins")
            .with_next("lunar plugin fetch"),
    }
}

/// That the Cargo dependencies of `plugin` are fetched, when it is a
/// vendor's plugin with a `cargo` entry: a hook that must not run without
/// a fetch checks it before it takes a built binary.
pub(crate) fn require_fetched(home: &Home, plugin: &Plugin) -> Result<()> {
    match package_of(home, plugin)? {
        Some((_, _, paths)) if !present(plugin, &paths.fetched, false)? => {
            Err(not_fetched(plugin).into())
        }
        _ => Ok(()),
    }
}

/// The entry of `plugin` (a vendor's plugin with a `cargo`
/// entry): its built binary, which is built first when there is none,
/// with `isolation`.
pub fn build(home: &Home, plugin: &Plugin, isolation: BuildIsolation) -> Result<ResolvedEntry> {
    let Some((root, package, paths)) = package_of(home, plugin)? else {
        bail!(
            "plugin {}: only a vendor's plugin has a cargo entry",
            plugin.name
        );
    };
    let package = package.as_str();
    let entry = |program: PathBuf| ResolvedEntry {
        program,
        args: Vec::new(),
    };
    if present(plugin, &paths.binary, true)? {
        return Ok(entry(paths.binary));
    }
    if !present(plugin, &paths.fetched, false)? {
        return Err(not_fetched(plugin).into());
    }
    let toolchain = toolchain(&format!(
        "plugin {} (its entry is a Cargo package)",
        plugin.name
    ))?;
    let global = paths.private;
    make_dir(&paths.target, global)?;
    close_base(&paths)?;
    // One build of the plugin at a time; the first one leaves the binary
    // for the others.
    let target = tree::open_dir(&paths.target)
        .with_context(|| format!("cannot open {}", paths.target.display()))?;
    target
        .lock()
        .with_context(|| format!("cannot lock {}", paths.target.display()))?;
    if present(plugin, &paths.binary, true)? {
        return Ok(entry(paths.binary));
    }
    clean_home(&paths.home)?;
    let manifest = root.join("Cargo.toml");
    let cargo_args: Vec<OsString> = vec![
        "build".into(),
        "--release".into(),
        "--locked".into(),
        "--offline".into(),
        "--manifest-path".into(),
        manifest.into(),
        "-p".into(),
        package.into(),
        "--bin".into(),
        package.into(),
        "--target-dir".into(),
        paths.target.clone().into(),
    ];
    let own: [(&str, &Path); 3] = [
        ("CARGO_HOME", &paths.home),
        ("RUSTC", &toolchain.rustc),
        ("HOME", &paths.target),
    ];
    let mut command;
    match isolation {
        BuildIsolation::Sandbox(bwrap) => {
            crate::infra::progress::detail(&format!(
                "plugin {}: building the Cargo package {package} in the sandbox without network",
                plugin.name
            ));
            let mut env = clean_env(&own);
            env.push(("CARGO_NET_OFFLINE".to_string(), "true".into()));
            let mut args = sandbox::system_args(false, bwrap.disable_userns, &env);
            for path in toolchain_binds(&toolchain) {
                sandbox::bind_path(&mut args, &path, false);
            }
            sandbox::bind_path(&mut args, &paths.home, false);
            sandbox::bind_path(&mut args, &root, false);
            hide_key_skipped(&mut args, &root, &root);
            sandbox::bind_path(&mut args, &paths.target, true);
            args.extend(["--chdir".into(), "/".into()]);
            let reach =
                sandbox::Reach::new(home, format!("the Cargo build of plugin {}", plugin.name))
                    .extracted(plugin, &root);
            command = sandbox::command(bwrap, args, &reach)?;
            command.arg(&toolchain.cargo);
            close_descriptors(&mut command)?;
        }
        BuildIsolation::Host => {
            crate::infra::progress::detail(&format!(
                "plugin {}: building the Cargo package {package} on the host",
                plugin.name
            ));
            command = Command::new(&toolchain.cargo);
            command
                .env("CARGO_HOME", &paths.home)
                .env("RUSTC", &toolchain.rustc)
                .env("CARGO_TERM_COLOR", "never")
                .env_remove("CARGO_BUILD_TARGET");
        }
        BuildIsolation::Unisolated => {
            crate::infra::progress::detail(&format!(
                "plugin {}: building the Cargo package {package} on the host, unisolated (--no-sandbox)",
                plugin.name
            ));
            let mut env = clean_env(&own);
            env.push(("CARGO_NET_OFFLINE".to_string(), "true".into()));
            command = Command::new(&toolchain.cargo);
            command.env_clear().envs(env);
            close_descriptors(&mut command)?;
        }
    }
    command.args(&cargo_args).current_dir("/");
    let location = match isolation {
        BuildIsolation::Sandbox(_) => "in the sandbox without network",
        BuildIsolation::Host => "on the host",
        BuildIsolation::Unisolated => "on the host, unisolated (--no-sandbox)",
    };
    let built = run_cargo(
        command,
        "cargo build",
        &format!("plugin {} Cargo package {package} {location}", plugin.name),
    );
    // What a sandboxed build made it owns as lunar's user on the host: no
    // setuid or setgid bit stays, else the target directory is closed.
    if let BuildIsolation::Sandbox(_) = isolation {
        let problems = tree::clear_set_id(&target);
        if !problems.is_empty() {
            let closed = target.set_permissions(fs::Permissions::from_mode(0o700));
            return Err(build_failed(
                &plugin.name,
                &format!(
                    "lunar could not clear the setuid and setgid bits of everything the build left, so it made {} 0700{}: {}",
                    paths.target.display(),
                    closed
                        .err()
                        .map_or(String::new(), |e| format!(" (which failed: {e})")),
                    display_text(&problems.join("; "))
                ),
            ));
        }
    }
    built.map_err(|reason| build_failed(&plugin.name, &reason))?;
    let relative = Path::new("release").join(package);
    let bytes = tree::read_below(&paths.target, &relative, BINARY_LIMIT).map_err(|err| {
        build_failed(
            &plugin.name,
            &format!(
                "cannot read {}: {err}",
                paths.target.join(&relative).display()
            ),
        )
    })?;
    let dir = paths
        .binary
        .parent()
        .context("the binary has no directory")?;
    make_dir(dir, global)?;
    let staging = dir.join(format!(".{package}.{}", std::process::id()));
    let _ = fs::remove_file(&staging);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o755)
        .open(&staging)
        .with_context(|| format!("cannot create {}", staging.display()))?;
    file.write_all(&bytes)
        .and_then(|()| file.sync_all())
        .with_context(|| format!("cannot write {}", staging.display()))?;
    drop(file);
    fs::set_permissions(&staging, fs::Permissions::from_mode(0o755))
        .with_context(|| format!("cannot make {} executable", staging.display()))?;
    fs::rename(&staging, &paths.binary)
        .with_context(|| format!("cannot replace {}", paths.binary.display()))?;
    drop(target);
    Ok(entry(paths.binary))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vendor_plugin_is_kept_by_its_files_and_fetched_by_its_lock() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp/plugin-key");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("Cargo.toml"), "[package]\n").unwrap();
        fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        let first = content_key(&dir).unwrap();
        // What a developer's build leaves does not count.
        fs::create_dir_all(dir.join("target/debug")).unwrap();
        fs::write(dir.join("target/debug/x"), "x").unwrap();
        assert_eq!(content_key(&dir).unwrap(), first);
        assert_eq!(key_skipped(&dir), ["target"]);
        fs::write(dir.join("src/main.rs"), "fn main() { }\n").unwrap();
        assert_ne!(content_key(&dir).unwrap(), first);
        let home = Home::new("/lunar-home");
        let one = vendor_paths(&home, "https://github.com/o/v", "c1", "l1", "p", "pkg").unwrap();
        let two = vendor_paths(&home, "https://github.com/o/v", "c2", "l1", "p", "pkg").unwrap();
        // One Cargo home per vendor repository.
        assert_eq!(one.home, two.home);
        assert_eq!(one.fetched, two.fetched);
        assert!(one.base.starts_with("/lunar-home/plugin-cache/vendor"));
        assert!(one.base.ends_with(CARGO_DIR));
        assert_ne!(one.binary, two.binary);
        // No plugin's cache (`plugin-cache/vendor/<key>/<name>`) is the
        // Cargo directory: a plugin name has no `_`.
        assert!(!super::super::discover::valid_name(CARGO_DIR));
    }

    #[test]
    fn only_the_directories_target_and_git_are_left_out_of_the_key() {
        let dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp/plugin-key-skips");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Cargo.toml"), "[package]\n").unwrap();
        let first = content_key(&dir).unwrap();
        // A file named target is an input the build reads.
        fs::write(dir.join("target"), "x").unwrap();
        let with_file = content_key(&dir).unwrap();
        assert_ne!(with_file, first);
        assert!(key_skipped(&dir).is_empty());
        // So is a link named .git, by its target.
        std::os::unix::fs::symlink("elsewhere", dir.join(".git")).unwrap();
        assert_ne!(content_key(&dir).unwrap(), with_file);
        assert!(key_skipped(&dir).is_empty());
        // A directory of either name is left out, and hidden.
        fs::remove_file(dir.join("target")).unwrap();
        fs::remove_file(dir.join(".git")).unwrap();
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::write(dir.join(".git/HEAD"), "x").unwrap();
        assert_eq!(content_key(&dir).unwrap(), first);
        assert_eq!(key_skipped(&dir), [".git"]);
        let mut args = Vec::new();
        hide_key_skipped(&mut args, &dir, Path::new("/lunar/plugin"));
        assert_eq!(
            args,
            [
                "--tmpfs",
                "/lunar/plugin/.git",
                "--remount-ro",
                "/lunar/plugin/.git"
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_special_file_in_a_plugin_directory_is_an_error_never_opened() {
        let dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp/plugin-key-fifo");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Cargo.toml"), "[package]\n").unwrap();
        let fifo = dir.join("pipe");
        assert!(
            Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        // Reading the FIFO would block until a writer comes: the key must
        // answer without one.
        let walked = dir.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(content_key(&walked).map_err(|err| format!("{err:#}")));
        });
        let err = receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("content_key blocked on a FIFO")
            .unwrap_err();
        assert!(err.contains("pipe is not a regular file"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cargo_sandbox_that_would_see_a_protected_tree_does_not_start() {
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp/plugin-unsafe");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let dir = base.canonicalize().unwrap().join("unsafe");
        // A vendor plugin directory (its Cargo package), with LUNAR_HOME
        // inside it: every sandbox binds the package.
        fs::create_dir_all(dir.join("src")).unwrap();
        let text =
            "name = \"unsafe\"\nschema = 1\nversion = \"1\"\n\n[entry]\ncargo = \"unsafe\"\n";
        fs::write(dir.join("plugin.toml"), text).unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"unsafe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .unwrap();
        fs::write(dir.join("Cargo.lock"), "version = 4\n").unwrap();
        fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        let home = Home::new(dir.join("home"));
        let plugin = super::super::discover::parse(
            &dir,
            text.to_string(),
            Origin::Vendor {
                id: "lunar".to_string(),
                owner: "lunar".to_string(),
                url: "https://example.com/v.git".to_string(),
                path: "plugins/unsafe".to_string(),
                commit: "0".repeat(40),
            },
        )
        .unwrap();
        // No bubblewrap is started: there is none at this path.
        let bwrap = Bwrap {
            program: "/nonexistent/bwrap".into(),
            disable_userns: true,
        };
        // Not there yet: it counts all the same.
        let keys = dir.join("home/keys");
        let refused = |result: Result<()>, what: &str| {
            let err = result.unwrap_err();
            let text = format!("{err:#}");
            assert_eq!(
                crate::infra::error::explicit_code(&err),
                Some("plugin.sandbox_unsafe"),
                "{what}: {text}"
            );
            assert_eq!(
                crate::infra::error::error_report(&err).exit_code,
                crate::infra::report::EXIT_CONFIG
            );
            let wanted = format!(
                "the sandbox of {what} would bind {}, which contains {}",
                dir.display(),
                keys.display()
            );
            assert!(text.contains(&wanted), "{text}\n{wanted}");
        };
        // The fetch of a vendor plugin, in the network sandbox.
        refused(
            fetch_vendor(&home, &plugin, &FetchIsolation::Sandbox(bwrap.clone())),
            "the Cargo fetch of plugin unsafe of vendor:lunar",
        );
        // The offline build, once the dependencies count as fetched.
        let paths = plugin_paths(&home, &plugin).unwrap();
        fs::create_dir_all(paths.fetched.parent().unwrap()).unwrap();
        fs::write(&paths.fetched, "").unwrap();
        refused(
            build(&home, &plugin, BuildIsolation::Sandbox(&bwrap)).map(|_| ()),
            "the Cargo build of plugin unsafe",
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn only_a_plugin_that_lunar_extracted_is_bound_from_the_scratch_directory() {
        let base =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp/plugin-in-place");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let base = base.canonicalize().unwrap();
        let home = Home::new(base.join("home"));
        // A vendor plugin (its Cargo package) of a working tree that lies
        // in the scratch directory, read in place.
        let tree = base.join("home/tmp/vendor");
        let dir = tree.join("plugins/inplace");
        fs::create_dir_all(dir.join("src")).unwrap();
        let text =
            "name = \"inplace\"\nschema = 1\nversion = \"1\"\n\n[entry]\ncargo = \"inplace\"\n";
        fs::write(dir.join("plugin.toml"), text).unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"inplace\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .unwrap();
        fs::write(dir.join("Cargo.lock"), "version = 4\n").unwrap();
        fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        let in_place = super::super::discover::parse(
            &dir,
            text.to_string(),
            Origin::Vendor {
                id: "lunar".to_string(),
                owner: "lunar".to_string(),
                url: "https://example.com/v.git".to_string(),
                path: "plugins/inplace".to_string(),
                commit: String::new(),
            },
        )
        .unwrap();
        assert_eq!(in_place.extracted, None);
        // No bubblewrap is started: there is none at this path.
        let bwrap = Bwrap {
            program: "/nonexistent/bwrap".into(),
            disable_userns: true,
        };
        let refused = |result: Result<()>, what: &str| {
            let err = result.unwrap_err();
            let text = format!("{err:#}");
            assert_eq!(
                crate::infra::error::explicit_code(&err),
                Some("plugin.sandbox_unsafe"),
                "{what}: {text}"
            );
            let wanted = format!(
                "the sandbox of {what} would bind {}, which lies inside {}, the scratch directory",
                dir.display(),
                base.join("home/tmp").display()
            );
            assert!(text.contains(&wanted), "{text}\n{wanted}");
        };
        let fetch_of = "the Cargo fetch of plugin inplace of vendor:lunar";
        let build_of = "the Cargo build of plugin inplace";
        let sandbox = FetchIsolation::Sandbox(bwrap.clone());
        refused(fetch_vendor(&home, &in_place, &sandbox), fetch_of);
        let paths = plugin_paths(&home, &in_place).unwrap();
        fs::create_dir_all(paths.fetched.parent().unwrap()).unwrap();
        fs::write(&paths.fetched, "").unwrap();
        refused(
            build(&home, &in_place, BuildIsolation::Sandbox(&bwrap)).map(|_| ()),
            build_of,
        );
        // The same directory as one that lunar extracted passes the check:
        // only starting the missing bubblewrap fails.
        let extracted = Plugin {
            extracted: Some(tree.clone()),
            ..in_place.clone()
        };
        let started = |result: Result<()>, what: &str| {
            let err = result.unwrap_err();
            let text = format!("{err:#}");
            assert_ne!(
                crate::infra::error::explicit_code(&err),
                Some("plugin.sandbox_unsafe"),
                "{what}: {text}"
            );
            assert!(!text.contains("would bind"), "{what}: {text}");
        };
        started(fetch_vendor(&home, &extracted, &sandbox), fetch_of);
        started(
            build(&home, &extracted, BuildIsolation::Sandbox(&bwrap)).map(|_| ()),
            build_of,
        );
        // A directory that `..` leads out of the extraction is not in it.
        let outside = Plugin {
            dir: tree.join("plugins/../../vendor/plugins/inplace"),
            ..extracted.clone()
        };
        assert_eq!(outside.extracted_part(&outside.dir), None);
        assert_eq!(extracted.extracted_part(&dir), Some(dir.as_path()));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_sandbox_mounts_the_toolchain_and_not_the_rest_of_its_prefix() {
        let dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp/plugin-toolchain");
        let _ = fs::remove_dir_all(&dir);
        let sysroot = dir.join("local");
        for file in [
            "bin/cargo",
            "bin/rustc",
            "bin/other",
            "lib/rustlib/x/lib/libstd.rlib",
            "lib/librustc_driver-1.so",
            "lib/libLLVM.so.22",
            "lib/libother.so",
            "share/keyrings/secret",
        ] {
            let path = sysroot.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        let toolchain = Toolchain {
            cargo: sysroot.join("bin/cargo"),
            rustc: sysroot.join("bin/rustc"),
            sysroot: sysroot.clone(),
        };
        assert_eq!(
            toolchain_binds(&toolchain),
            [
                "bin/cargo",
                "bin/rustc",
                "lib/rustlib",
                "lib/libLLVM.so.22",
                "lib/librustc_driver-1.so",
            ]
            .map(|p| sysroot.join(p))
        );
        let system = Toolchain {
            cargo: "/usr/bin/cargo".into(),
            rustc: "/usr/bin/rustc".into(),
            sysroot: "/usr".into(),
        };
        assert!(toolchain_binds(&system).is_empty());
    }

    #[test]
    fn configuration_and_credentials_leave_the_cargo_home() {
        let dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp/plugin-cargo-home");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("config.toml")).unwrap();
        fs::create_dir_all(dir.join("registry")).unwrap();
        for name in ["config", "credentials", "credentials.toml", "registry/keep"] {
            fs::write(dir.join(name), "x").unwrap();
        }
        clean_home(&dir).unwrap();
        for name in HOME_CONFIG {
            assert!(fs::symlink_metadata(dir.join(name)).is_err(), "{name}");
        }
        assert!(dir.join("registry/keep").is_file());
        // Nothing to remove is fine.
        clean_home(&dir).unwrap();
    }

    #[test]
    fn the_clean_environment_has_only_path_lang_and_lunars_variables() {
        let env = clean_env(&[("CARGO_HOME", Path::new("/h"))]);
        for (key, _) in &env {
            assert!(
                ["PATH", "LANG", "CARGO_HOME", "CARGO_TERM_COLOR"].contains(&key.as_str()),
                "{key}"
            );
        }
        assert!(env.iter().any(|(k, v)| k == "CARGO_HOME" && v == "/h"));
    }
}
