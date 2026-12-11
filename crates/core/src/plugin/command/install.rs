//! Copying, verifying and installing the output of a passing command.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Permissions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use anyhow::{Context as _, Result, bail};

use crate::build::vendor_manifest::{VENDOR_FILE, VendorManifest};
use crate::infra::error::ConfigError;
use crate::infra::report::EXIT_FAILURE;
use crate::infra::runner::is_executable_file;

use super::super::discover::check_named;
use super::super::{MANIFEST_FILE, tree, vendor};

const MAX_ENTRIES: usize = 200_000;
const MAX_DEPTH: usize = 64;
const MAX_BYTES: u64 = 4 << 30;
const STAGED_TREE: &str = "tree";

fn out_invalid(path: &Path, why: impl std::fmt::Display) -> anyhow::Error {
    ConfigError::new(format!("--out {}: {why}", path.display()))
        .with_code("command.out_invalid")
        .with_hint(
            "remove the output path or pass another directory that does not exist or is empty",
        )
        .with_next("lunar plugin list")
        .into()
}

fn output_invalid(path: &Path, why: &anyhow::Error) -> anyhow::Error {
    ConfigError::new(format!(
        "the command output tree is invalid: {why:#}. Nothing was written to {}",
        path.display()
    ))
    .with_code("command.output_invalid")
    .with_hint(
        "fix the plugin to write a valid output tree containing only directories and regular files",
    )
    .with_next("lunar plugin list")
    .with_exit_code(EXIT_FAILURE)
    .into()
}

fn check_directory(dir: &File) -> Result<()> {
    let metadata = dir.metadata()?;
    let owner = metadata.uid();
    let user = tree::euid();
    if owner != 0 && owner != user {
        bail!("owned by user {owner}, not by lunar's user {user} or root");
    }
    if metadata.mode() & 0o022 != 0 && metadata.mode() & 0o1000 == 0 {
        bail!("writable by other users and not sticky");
    }
    Ok(())
}

pub(super) struct Destination<'a> {
    given: &'a Path,
    ancestor: File,
    missing: Vec<OsString>,
    name: OsString,
}

impl<'a> Destination<'a> {
    /// Validates the destination before the plugin runs, without creating anything.
    pub fn check(path: &'a Path) -> Result<Self> {
        let name = path
            .file_name()
            .ok_or_else(|| out_invalid(path, "needs a directory name"))?;
        let mut parent = path.parent().unwrap_or(Path::new(""));
        let mut missing = Vec::new();
        let ancestor = loop {
            let candidate = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            match tree::open_dir_following_links(candidate) {
                Ok(dir) => {
                    check_directory(&dir).map_err(|error| {
                        out_invalid(path, format!("{}: {error}", candidate.display()))
                    })?;
                    break dir;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let component = parent
                        .file_name()
                        .ok_or_else(|| out_invalid(path, &error))?;
                    missing.push(component.to_os_string());
                    parent = parent.parent().ok_or_else(|| out_invalid(path, error))?;
                }
                Err(error) => {
                    return Err(out_invalid(
                        path,
                        format!("{}: {error}", candidate.display()),
                    ));
                }
            }
        };
        if missing.is_empty() {
            match tree::open_child(&ancestor, name, true) {
                Ok(dir) => {
                    check_directory(&dir).map_err(|error| out_invalid(path, error))?;
                    if fs::read_dir(tree::descriptor_path(&dir))
                        .map_err(|error| out_invalid(path, error))?
                        .next()
                        .is_some()
                    {
                        return Err(out_invalid(path, "the directory is not empty"));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(out_invalid(path, error)),
            }
        }
        Ok(Self {
            given: path,
            ancestor,
            missing,
            name: name.to_os_string(),
        })
    }

    /// Installs a verified copy of the sandbox's output, replacing only an empty directory.
    /// `indexes` checks that an exported repository with features indexes.
    pub fn install(self, run: &File, indexes: &dyn Fn(&Path) -> Result<()>) -> Result<()> {
        let staging = self
            .stage(run, indexes)
            .map_err(|error| output_invalid(self.given, &error))?;
        self.publish(staging)
    }

    fn stage(&self, run: &File, indexes: &dyn Fn(&Path) -> Result<()>) -> Result<Staging> {
        let source = tree::open_child(run, OsStr::new("out"), true)
            .context("the sandbox out directory is missing or is not a directory")?;
        let mut parent = self.ancestor.try_clone()?;
        for component in self.missing.iter().rev() {
            if let Err(error) = tree::mkdir_child(&parent, component, 0o755)
                && error.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(error).with_context(|| {
                    format!("cannot create output parent component {component:?}")
                });
            }
            let context = || format!("cannot use output parent component {component:?}");
            parent = tree::open_child(&parent, component, true).with_context(context)?;
            check_directory(&parent).with_context(context)?;
        }
        let mut staging = Staging::new(parent)?;
        let name = OsStr::new(STAGED_TREE);
        tree::mkdir_child(&staging.dir, name, 0o700)?;
        staging.tree_created = true;
        let staged = tree::open_private_child(&staging.dir, name)?;
        copy_directory(&source, &staged, Path::new(""), 0, &mut Size::default())?;
        verify(&tree::descriptor_path(&staged), indexes)?;
        staged.set_permissions(Permissions::from_mode(default_dir_mode()?))?;
        Ok(staging)
    }

    fn publish(&self, mut staging: Staging) -> Result<()> {
        match tree::rename_child(
            &staging.dir,
            OsStr::new(STAGED_TREE),
            &staging.parent,
            &self.name,
        ) {
            Ok(()) => {
                staging.tree_created = false;
                Ok(())
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::DirectoryNotEmpty
                        | io::ErrorKind::AlreadyExists
                        | io::ErrorKind::NotADirectory
                ) =>
            {
                Err(out_invalid(self.given, error))
            }
            Err(error) => Err(output_invalid(
                self.given,
                &anyhow::Error::new(error).context("cannot install the staged tree"),
            )),
        }
    }
}

struct Staging {
    parent: File,
    dir: File,
    name: OsString,
    tree_created: bool,
}

impl Staging {
    fn new(parent: File) -> Result<Self> {
        let random = fs::read_to_string("/proc/sys/kernel/random/uuid")
            .context("cannot generate a staging name")?;
        let name = OsString::from(format!(".lunar-staging-{}", random.trim()));
        tree::mkdir_child(&parent, &name, 0o700)
            .context("cannot create a private staging directory")?;
        let dir = match tree::open_private_child(&parent, &name) {
            Ok(dir) => dir,
            Err(error) => {
                let _ = fs::remove_dir(tree::child_path(&parent, &name));
                return Err(error).context("cannot open the private staging directory");
            }
        };
        Ok(Self {
            dir,
            parent,
            name,
            tree_created: false,
        })
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if self.tree_created {
            let path = tree::child_path(&self.dir, STAGED_TREE);
            if fs::remove_dir_all(&path).is_err() {
                let _ = crate::infra::home::remove_tree(&path);
            }
        }
        let _ = fs::remove_dir(tree::child_path(&self.parent, &self.name));
    }
}

fn default_dir_mode() -> Result<u32> {
    let status =
        fs::read_to_string("/proc/self/status").context("cannot read the process umask")?;
    let umask = status
        .lines()
        .find_map(|line| line.strip_prefix("Umask:"))
        .context("the process umask is missing")?;
    Ok(0o777 & !u32::from_str_radix(umask.trim(), 8).context("invalid process umask")?)
}

#[derive(Default)]
struct Size {
    entries: usize,
    bytes: u64,
}

fn copy_directory(
    source: &File,
    dest: &File,
    prefix: &Path,
    depth: usize,
    size: &mut Size,
) -> Result<()> {
    for entry in fs::read_dir(tree::descriptor_path(source))? {
        let entry = entry?;
        let name = entry.file_name();
        let relative = prefix.join(&name);
        size.entries += 1;
        if size.entries > MAX_ENTRIES || depth >= MAX_DEPTH {
            bail!(
                "{}: output exceeds {MAX_ENTRIES} entries or {MAX_DEPTH} levels",
                relative.display()
            );
        }
        if entry.file_type()?.is_dir() {
            let child = tree::open_child(source, &name, true)
                .with_context(|| format!("cannot open {}", relative.display()))?;
            tree::mkdir_child(dest, &name, 0o777)
                .with_context(|| format!("cannot stage {}", relative.display()))?;
            let staged = tree::open_child(dest, &name, true)?;
            copy_directory(&child, &staged, &relative, depth + 1, size)?;
        } else {
            copy_file(source, dest, &name, size)
                .with_context(|| format!("cannot stage {}", relative.display()))?;
        }
    }
    Ok(())
}

fn copy_file(source: &File, dest: &File, name: &OsStr, size: &mut Size) -> Result<()> {
    let input = tree::open_regular(source, name)?;
    let metadata = input.metadata()?;
    let left = MAX_BYTES - size.bytes;
    if metadata.len() > left {
        bail!("output exceeds {MAX_BYTES} bytes");
    }
    let mut output = File::options()
        .create_new(true)
        .write(true)
        .open(tree::child_path(dest, name))?;
    let copied = io::copy(&mut input.take(left + 1), &mut output)?;
    if copied > left {
        bail!("output exceeds {MAX_BYTES} bytes");
    }
    size.bytes += copied;
    if metadata.permissions().mode() & 0o100 != 0 {
        let mode = output.metadata()?.permissions().mode();
        output.set_permissions(Permissions::from_mode(mode | ((mode & 0o444) >> 2)))?;
    }
    Ok(())
}

fn verify(staged: &Path, indexes: &dyn Fn(&Path) -> Result<()>) -> Result<()> {
    let vendor = staged.join(VENDOR_FILE);
    if !vendor.try_exists()? {
        return Ok(());
    }
    if !vendor.is_file() {
        bail!("{VENDOR_FILE} must be a regular file in the exported tree");
    }
    let root = File::open(staged)?;
    let text = tree::read_child(&root, OsStr::new(VENDOR_FILE), vendor::TREE_FILE_LIMIT)?;
    let manifest = VendorManifest::parse(&String::from_utf8_lossy(&text)).map_err(|problems| {
        anyhow::anyhow!(
            "the exported vendor tree does not index: {VENDOR_FILE}: {}",
            problems.join("; ")
        )
    })?;
    if manifest.has_features() {
        indexes(staged).context("the exported vendor tree does not index")?;
        return Ok(());
    }
    // A vendor without features: each plugin it lists is a valid plugin,
    // with an exec entry that runs, and no name is declared twice.
    let mut declared = Vec::new();
    for path in &manifest.plugins {
        let dir = staged.join(path);
        let text = tree::read_below(
            staged,
            &Path::new(path).join(MANIFEST_FILE),
            vendor::TREE_FILE_LIMIT,
        )
        .with_context(|| format!("cannot read {path}/{MANIFEST_FILE}"))?;
        let name = path.rsplit('/').next().unwrap_or(path);
        let plugin = check_named(&dir, name, std::str::from_utf8(&text)?)?;
        if let Some(exec) = &plugin.entry.exec
            && !is_executable_file(&dir.join(&exec[0]))
        {
            bail!(
                "{path}/{}: the exec entry must be an executable regular file in the exported tree",
                exec[0]
            );
        }
        declared.push(vendor::Declared {
            from: format!("vendor:{}", manifest.id),
            vendor: manifest.id.clone(),
            path: path.clone(),
            commit: "staged".to_string(),
            manifest: plugin,
            text: String::new(),
        });
    }
    vendor::lock_entries(&declared)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::command::tests::{scratch, write};

    #[test]
    fn publication_uses_the_verified_tree_after_the_staging_name_changes() {
        let run = scratch("install-staging-identity");
        write(&run.path, "out/file", "verified");
        let dest = run.parent.join("dest");
        let destination = Destination::check(&dest).unwrap();
        let staging = destination.stage(&run.fd, &|_| Ok(())).unwrap();
        let path = run.parent.join(&staging.name);
        let moved = run.parent.join("moved");
        fs::rename(&path, &moved).unwrap();
        write(&path, "tree/file", "replacement");
        destination.publish(staging).unwrap();
        assert_eq!(fs::read_to_string(dest.join("file")).unwrap(), "verified");
        assert_eq!(
            fs::read_to_string(path.join("tree/file")).unwrap(),
            "replacement"
        );
        assert!(!moved.join("tree").exists());
    }
}
