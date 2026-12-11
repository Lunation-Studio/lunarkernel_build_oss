// SPDX-License-Identifier: Apache-2.0
//! The input of an `inspect` hook: copies of the objects of the built
//! units, of the image and the DWARF text lunar printed for the copies,
//! below `in/` of the run's private parent, which the sandbox shows
//! read-only at [`lunar_plugin_api::inspect::INSPECT_INPUT_DIR`].
//!
//! lunar copies, it never binds a build tree: the directory the build
//! wrote (`out` or the module directory, lunar's own) is opened once,
//! links allowed, and every directory below it is opened `O_NOFOLLOW`
//! under the descriptor of its parent. Every object is looked at through
//! an `O_PATH|O_NOFOLLOW` descriptor and the same inode reopened for
//! reading ([`tree::input_entry`], [`tree::reopen_input`]); a link, a
//! special file, a file with more than one link (a hard link could reach a
//! key outside the tree), an object over [`FILE_LIMIT`] or one that cannot
//! be read is an error that names it, never skipped. [`list_objects`]
//! finds the objects of a unit the same way, and [`read_object`] reads one
//! for lunar's own checks of the units that are not copied.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

use super::tree::{self, InputEntry};

/// The most bytes lunar copies of one file: a linked image with its DWARF
/// is several hundred MiB.
pub const FILE_LIMIT: u64 = 2 << 30;
/// The most bytes lunar copies and writes for one inspect run, the image
/// and the DWARF text included.
pub const TOTAL_LIMIT: u64 = 8 << 30;
/// The directory of the copies of the units below the input directory.
pub const UNITS: &str = "units";
/// The directory of the copy of the image.
pub const KERNEL: &str = "kernel";
/// The directory of the DWARF text.
pub const DWARF: &str = "dwarf";

/// Whether `name` is the name of an object of a unit: `.o` or `.ko`.
pub fn is_object(name: &[u8]) -> bool {
    name.ends_with(b".o") || name.ends_with(b".ko")
}

/// The plain parts of `relative`: no root, `..` or empty path.
fn parts(relative: &Path) -> Result<Vec<&OsStr>> {
    let mut out = Vec::new();
    for part in relative.components() {
        match part {
            Component::Normal(name) => out.push(name),
            Component::CurDir => {}
            _ => bail!(
                "{} is not a relative path below the build directory",
                relative.display()
            ),
        }
    }
    Ok(out)
}

/// Opens the directory `relative` below `base` (opened following links,
/// it is lunar's own) without following a link below it; `None` when a
/// part is missing.
fn open_below(base: &Path, relative: &Path) -> Result<Option<File>> {
    let mut dir = tree::open_dir_following_links(base)
        .with_context(|| format!("cannot open {}", base.display()))?;
    let mut at = base.to_path_buf();
    for name in parts(relative)? {
        at.push(name);
        match tree::input_entry(&dir, name) {
            Ok(InputEntry::Dir(next)) => dir = next,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Ok(InputEntry::Unlistable(err)) | Err(err) => {
                return Err(anyhow!(err)).with_context(|| format!("cannot open {}", at.display()));
            }
            Ok(other) => bail!(
                "{}: lunar reads objects only below directories, but this is {}",
                at.display(),
                other.why().unwrap_or_else(|| "a file".to_string())
            ),
        }
    }
    Ok(Some(dir))
}

/// The objects (`.o`, `.ko`) below the directory `relative` of `base`,
/// relative to it, in path order; `None` when the directory does not
/// exist. Directories are walked without following links; an object that
/// is not a regular file with one link, or a directory that cannot be
/// listed, is an error. Other names are not looked at further: a link
/// to a directory is not walked.
pub fn list_objects(base: &Path, relative: &Path) -> Result<Option<Vec<String>>> {
    let Some(dir) = open_below(base, relative)? else {
        return Ok(None);
    };
    let mut found = Vec::new();
    walk(&dir, &base.join(relative), "", &mut found)?;
    Ok(Some(found))
}

fn walk(dir: &File, host: &Path, prefix: &str, found: &mut Vec<String>) -> Result<()> {
    let mut names: Vec<std::ffi::OsString> = std::fs::read_dir(tree::descriptor_path(dir))
        .and_then(|entries| entries.map(|e| e.map(|e| e.file_name())).collect())
        .with_context(|| format!("cannot list {}", host.display()))?;
    names.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    for name in names {
        let path = host.join(&name);
        let object = is_object(name.as_bytes());
        let entry = tree::input_entry(dir, &name)
            .with_context(|| format!("cannot look at {}", path.display()))?;
        let Some(text) = name.to_str() else {
            if object || matches!(entry, InputEntry::Dir(_)) {
                bail!("{}: the name is not UTF-8", path.display());
            }
            continue;
        };
        let relative = if prefix.is_empty() {
            text.to_string()
        } else {
            format!("{prefix}/{text}")
        };
        match entry {
            InputEntry::Dir(sub) => walk(&sub, &path, &relative, found)?,
            InputEntry::Unlistable(err) => {
                return Err(anyhow!(err))
                    .with_context(|| format!("cannot list {}", path.display()));
            }
            InputEntry::File(_) if object => found.push(relative),
            other if object => bail!(
                "{}: lunar reads only objects that are regular files with one link, but this is {}",
                path.display(),
                other.why().unwrap_or_default()
            ),
            _ => {}
        }
    }
    Ok(())
}

/// Opens the object `object` (relative to the unit) below the open unit
/// directory `dir`, whose path in the build is `host`, for reading.
fn open_object(dir: &File, host: &Path, object: &str) -> Result<(File, PathBuf)> {
    let path = host.join(object);
    let names = parts(Path::new(object))?;
    let Some((last, dirs)) = names.split_last() else {
        bail!("{object:?} is not an object of the unit {}", host.display());
    };
    let mut at = None::<File>;
    for name in dirs {
        let parent = at.as_ref().unwrap_or(dir);
        match tree::input_entry(parent, name) {
            Ok(InputEntry::Dir(next)) => at = Some(next),
            Ok(other) => bail!(
                "{}: lunar reads objects only below directories, but {} is {}",
                path.display(),
                name.to_string_lossy(),
                other.why().unwrap_or_else(|| "a file".to_string())
            ),
            Err(err) => return Err(err).with_context(|| format!("cannot read {}", path.display())),
        }
    }
    let parent = at.as_ref().unwrap_or(dir);
    let opened = match tree::input_entry(parent, last)
        .with_context(|| format!("cannot read {}", path.display()))?
    {
        InputEntry::File(handle) => tree::reopen_input(&handle, FILE_LIMIT)
            .with_context(|| format!("cannot read {}", path.display()))?,
        InputEntry::Dir(_) | InputEntry::Unlistable(_) => Err("a directory".to_string()),
        other => Err(other.why().unwrap_or_default()),
    };
    match opened {
        Ok(file) => Ok((file, path)),
        Err(why) => bail!(
            "{}: lunar reads only objects that are regular files with one link, but this is {why}",
            path.display()
        ),
    }
}

/// The bytes of the object `object` of the unit directory `relative` of
/// `base`, read as [`InspectInput`] copies it: for lunar's own checks of a
/// unit that it does not copy.
pub fn read_object(base: &Path, relative: &Path, object: &str) -> Result<Vec<u8>> {
    let host = base.join(relative);
    let dir = open_below(base, relative)?
        .with_context(|| format!("cannot read {}: no such directory", host.display()))?;
    let (file, path) = open_object(&dir, &host, object)?;
    let mut bytes = Vec::new();
    file.take(FILE_LIMIT + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("cannot read {}", path.display()))?;
    if bytes.len() as u64 > FILE_LIMIT {
        bail!(
            "{}: more than the {FILE_LIMIT} bytes lunar reads of one object",
            path.display()
        );
    }
    Ok(bytes)
}

/// The copied input of one inspect run, below its `in/` directory.
pub struct InspectInput {
    dest: PathBuf,
    dir: File,
    bytes: u64,
    limit: u64,
}

impl InspectInput {
    /// The new directory `dest` (mode 0700) for the input.
    pub fn create(dest: &Path) -> Result<InspectInput> {
        InspectInput::with_limit(dest, TOTAL_LIMIT)
    }

    /// [`InspectInput::create`] with at most `limit` bytes copied.
    pub fn with_limit(dest: &Path, limit: u64) -> Result<InspectInput> {
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(dest)
            .with_context(|| format!("cannot create {}", dest.display()))?;
        let dir =
            tree::open_dir(dest).with_context(|| format!("cannot open {}", dest.display()))?;
        Ok(InspectInput {
            dest: dest.to_path_buf(),
            dir,
            bytes: 0,
            limit,
        })
    }

    /// The input directory.
    pub fn dir(&self) -> &Path {
        &self.dest
    }

    /// The path in the build host of `relative` below the input directory.
    pub fn path(&self, relative: &str) -> PathBuf {
        self.dest.join(relative)
    }

    /// The bytes copied and written so far.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Copies the objects `objects` (relative to it) of the unit directory
    /// `relative` of `base` to `units/<n>/`; returns that directory,
    /// relative to the input directory.
    pub fn add_unit(
        &mut self,
        n: usize,
        base: &Path,
        relative: &Path,
        objects: &[String],
    ) -> Result<String> {
        let dir = format!("{UNITS}/{n}");
        let into = self.make_dirs(&dir)?;
        if objects.is_empty() {
            return Ok(dir);
        }
        let host = base.join(relative);
        let unit = open_below(base, relative)?
            .with_context(|| format!("cannot read {}: no such directory", host.display()))?;
        for object in objects {
            let (file, path) = open_object(&unit, &host, object)?;
            let (parent, name) = match object.rsplit_once('/') {
                Some((sub, name)) => (Some(self.make_dirs_at(&into, sub)?), name),
                None => (None, object.as_str()),
            };
            self.copy(file, &path, parent.as_ref().unwrap_or(&into), name)?;
        }
        Ok(dir)
    }

    /// Copies the image `name` of the directory `base` to `kernel/<name>`;
    /// returns that path, relative to the input directory.
    pub fn add_kernel(&mut self, base: &Path, name: &str) -> Result<String> {
        let into = self.make_dirs(KERNEL)?;
        let dir = open_below(base, Path::new(""))?
            .with_context(|| format!("cannot open {}", base.display()))?;
        let (file, path) = open_object(&dir, base, name)?;
        self.copy(file, &path, &into, name)?;
        Ok(format!("{KERNEL}/{name}"))
    }

    /// Writes `bytes` to the new file `relative` below the input directory
    /// (its directories made as needed).
    pub fn add_text(&mut self, relative: &str, bytes: &[u8]) -> Result<()> {
        let (sub, name) = relative
            .rsplit_once('/')
            .with_context(|| format!("{relative} is not below a directory of the input"))?;
        let into = self.make_dirs(sub)?;
        self.count(bytes.len() as u64)?;
        let mut file = tree::create_new_at(&into, OsStr::new(name), 0o600)
            .with_context(|| format!("cannot create {}", self.path(relative).display()))?;
        file.write_all(bytes)
            .with_context(|| format!("cannot write {}", self.path(relative).display()))
    }

    fn count(&mut self, bytes: u64) -> Result<()> {
        self.bytes += bytes;
        if self.bytes > self.limit {
            bail!(
                "the objects of the inspect stage are more than the {} bytes lunar copies for one run",
                self.limit
            );
        }
        Ok(())
    }

    /// Copies the opened `file` (at `path` in the build) to the new file
    /// `name` of the open input directory `into`.
    fn copy(&mut self, file: File, path: &Path, into: &File, name: &str) -> Result<()> {
        let size = file
            .metadata()
            .with_context(|| format!("cannot read {}", path.display()))?
            .len();
        self.count(size)?;
        let mut out = tree::create_new_at(into, OsStr::new(name), 0o600)
            .with_context(|| format!("cannot copy {}", path.display()))?;
        let copied = std::io::copy(&mut file.take(size.saturating_add(1)), &mut out)
            .with_context(|| format!("cannot copy {}", path.display()))?;
        if copied != size {
            bail!(
                "{}: changed while lunar copied it ({size} bytes, then {copied})",
                path.display()
            );
        }
        Ok(())
    }

    /// Makes the directories of `relative` below the input directory, each
    /// once, and opens the last.
    fn make_dirs(&self, relative: &str) -> Result<File> {
        let root = self.dir.try_clone()?;
        self.make_dirs_at(&root, relative)
    }

    fn make_dirs_at(&self, from: &File, relative: &str) -> Result<File> {
        let mut dir = from.try_clone()?;
        for name in parts(Path::new(relative))? {
            match tree::make_dir_at(&dir, name, 0o700) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("cannot create {} below {}", relative, self.dest.display())
                    });
                }
            }
            dir = tree::open_child(&dir, name, true).with_context(|| {
                format!("cannot open {} below {}", relative, self.dest.display())
            })?;
        }
        Ok(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn scratch(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/inspect-input")
            .join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(root: &Path, path: &str, bytes: &[u8]) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn all_bytes(dir: &Path) -> Vec<u8> {
        let mut out = Vec::new();
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                out.extend(all_bytes(&path));
            } else {
                out.extend(fs::read(path).unwrap());
            }
        }
        out
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    #[test]
    fn objects_are_listed_in_path_order_and_copied() {
        let root = scratch("copied");
        let out = root.join("out");
        write(&out, "lunar/demo/x/b.o", b"b");
        write(&out, "lunar/demo/a.o", b"a");
        write(&out, "lunar/demo/x/m.ko", b"m");
        write(&out, "lunar/demo/x/m.mod.c", b"c");
        write(&out, "lunar/demo/.a.o.cmd", b"cmd");
        write(&out, "vmlinux", b"image");
        let objects = list_objects(&out, Path::new("lunar/demo"))
            .unwrap()
            .unwrap();
        assert_eq!(objects, ["a.o", "x/b.o", "x/m.ko"]);
        assert_eq!(
            list_objects(&out, Path::new("lunar/missing")).unwrap(),
            None
        );
        let mut input = InspectInput::create(&root.join("in")).unwrap();
        let dir = input
            .add_unit(0, &out, Path::new("lunar/demo"), &objects)
            .unwrap();
        assert_eq!(dir, "units/0");
        assert_eq!(fs::read(root.join("in/units/0/x/b.o")).unwrap(), b"b");
        assert_eq!(input.add_kernel(&out, "vmlinux").unwrap(), "kernel/vmlinux");
        input.add_text("dwarf/0/a.o.txt", b"text").unwrap();
        assert_eq!(fs::read(root.join("in/dwarf/0/a.o.txt")).unwrap(), b"text");
        assert_eq!(input.bytes(), 3 + 5 + 4);
        assert_eq!(
            read_object(&out, Path::new("lunar/demo"), "x/m.ko").unwrap(),
            b"m"
        );
        // The objects listed only: a name the build did not leave is an error.
        let err = input
            .add_unit(1, &out, Path::new("lunar/demo"), &["gone.o".to_string()])
            .unwrap_err();
        assert!(format!("{err:#}").contains("gone.o"), "{err:#}");
        let mut small = InspectInput::with_limit(&root.join("small"), 2).unwrap();
        let err = small
            .add_unit(0, &out, Path::new("lunar/demo"), &objects)
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("more than the 2 bytes"),
            "{err:#}"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_symlink_or_hard_link_to_a_key_is_an_error_and_never_copied() {
        let root = scratch("links");
        let out = root.join("out");
        let key = root.join("signing_key.pem");
        let sentinel = b"SENTINEL-PRIVATE-KEY";
        fs::write(&key, sentinel).unwrap();
        write(&out, "lunar/plain/a.o", b"a");
        write(&out, "lunar/sym/a.o", b"a");
        std::os::unix::fs::symlink(&key, out.join("lunar/sym/key.o")).unwrap();
        write(&out, "lunar/hard/a.o", b"a");
        fs::hard_link(&key, out.join("lunar/hard/key.o")).unwrap();
        write(&out, "lunar/dirlink/a.o", b"a");
        std::os::unix::fs::symlink(root.join("out/lunar/plain"), out.join("lunar/dirlink/sub"))
            .unwrap();
        std::os::unix::fs::symlink(root.join("out/lunar/plain"), out.join("lunar/linked")).unwrap();
        for (unit, expected) in [
            (
                "lunar/sym",
                "key.o: lunar reads only objects that are regular files with one link, but this is a symbolic link",
            ),
            (
                "lunar/hard",
                "key.o: lunar reads only objects that are regular files with one link, but this is a file with 2 links",
            ),
            (
                "lunar/linked",
                "lunar/linked: lunar reads objects only below directories, but this is a symbolic link",
            ),
        ] {
            let err = list_objects(&out, Path::new(unit)).unwrap_err();
            assert!(format!("{err:#}").contains(expected), "{unit}: {err:#}");
            // Asked for by name, the copy refuses it the same way.
            let mut input =
                InspectInput::create(&root.join(format!("in-{}", unit.replace('/', "-")))).unwrap();
            let err = input
                .add_unit(0, &out, Path::new(unit), &["key.o".to_string()])
                .unwrap_err();
            assert!(
                format!("{err:#}").contains("lunar reads"),
                "{unit}: {err:#}"
            );
            assert!(!contains(&all_bytes(input.dir()), sentinel), "{unit}");
            let err = read_object(&out, Path::new(unit), "key.o").unwrap_err();
            assert!(
                format!("{err:#}").contains("lunar reads"),
                "{unit}: {err:#}"
            );
        }
        // A link to a directory is not walked; its objects are not the unit's.
        assert_eq!(
            list_objects(&out, Path::new("lunar/dirlink"))
                .unwrap()
                .unwrap(),
            ["a.o"]
        );
        let mut input = InspectInput::create(&root.join("in-dirlink")).unwrap();
        let err = input
            .add_unit(
                0,
                &out,
                Path::new("lunar/dirlink"),
                &["sub/a.o".to_string()],
            )
            .unwrap_err();
        assert!(format!("{err:#}").contains("symbolic link"), "{err:#}");
        // The image the same way.
        let image = root.join("image");
        fs::create_dir_all(&image).unwrap();
        std::os::unix::fs::symlink(&key, image.join("vmlinux")).unwrap();
        let err = input.add_kernel(&image, "vmlinux").unwrap_err();
        assert!(format!("{err:#}").contains("symbolic link"), "{err:#}");
        assert!(!contains(&all_bytes(input.dir()), sentinel));
        let _ = fs::remove_dir_all(root);
    }
}
