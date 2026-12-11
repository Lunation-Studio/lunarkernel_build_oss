// SPDX-License-Identifier: Apache-2.0
//! `build.toml`: the objects a feature builds and from which sources.

use serde::Deserialize;
use toml::Spanned;

/// The name of an FFI boundary directory. Every directory of a feature named
/// `ffi` that holds a `mod.rs` is a boundary ([`ffi_dirs`]); one inside
/// another boundary belongs to the outer one.
pub(crate) const FFI_NAME: &str = "ffi";
/// The staged file, in the boundary of the `[rust.bindgen]` header
/// ([`bindgen_dir`]), that includes the bindgen output.
pub(crate) const FFI_BINDINGS: &str = "ffi_bindings.rs";
/// The bindgen output of `[rust.bindgen]`, in the same boundary, relative to
/// the feature's object directory. Kbuild writes it there, never to the
/// source tree, which the container runner mounts read-only; the staged
/// [`FFI_BINDINGS`] includes it.
pub(crate) const FFI_BINDINGS_OUTPUT: &str = "ffi_bindings_generated.rs";
/// The bindgen input of a feature by convention: `ffi/bindings.h` in one directory of
/// the feature ([`bindings_headers`]). With it the feature runs bindgen without a
/// `[rust.bindgen]` table.
pub(crate) const BINDINGS_HEADER: &str = "ffi/bindings.h";

/// The [`BINDINGS_HEADER`] files among the files `paths` of a feature (relative to the
/// feature directory), outside `patches/`, in path order.
pub(crate) fn bindings_headers<'a>(paths: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
    let mut found: Vec<&str> = paths
        .into_iter()
        .filter(|path| {
            (*path == BINDINGS_HEADER || path.ends_with(&format!("/{BINDINGS_HEADER}")))
                && !path.starts_with("patches/")
        })
        .collect();
    found.sort_unstable();
    found.dedup();
    found
}

/// The bindgen input of a feature with `LUNAR_RUST_HELPER` functions, which
/// the build writes into the staged feature: it includes the
/// `[rust.bindgen]` header and declares each helper.
pub(crate) const HELPER_BINDGEN_HEADER: &str = "lunar_bindgen.gen.h";
/// The marker of a helper function definition in a feature header.
pub(crate) const HELPER_MARKER: &str = "LUNAR_RUST_HELPER";
/// Why `[rust] ffi` no longer parses.
pub(crate) const FFI_KEY_REMOVED: &str = "rust.ffi is no longer a key: every ffi/ directory that holds a mod.rs is an FFI boundary; delete the key";
/// Why `[rust] export_headers` no longer parses.
pub(crate) const EXPORT_HEADERS_REMOVED: &str = "rust.export_headers is no longer a key: the Rust root of the exporting object names the headers, in include order, through the Rust runtime; delete the key";
/// Why `[rust] export_c_data` no longer parses.
pub(crate) const EXPORT_C_DATA_REMOVED: &str = "rust.export_c_data is no longer a key: the C data exports of a feature with native exports are the LUNAR_RUST_EXPORT_VAR* definitions of its C sources; delete the key";
/// Why `[rust] export_ffi_structs` no longer parses.
pub(crate) const EXPORT_FFI_STRUCTS_REMOVED: &str = "rust.export_ffi_structs is no longer a key: a struct that the exporting Rust root defines, or a [rust.bindgen] type, names its C struct tag; delete the key";
/// Why `[rust] export_ffi_typedefs` no longer parses.
pub(crate) const EXPORT_FFI_TYPEDEFS_REMOVED: &str = "rust.export_ffi_typedefs is no longer a key: a type alias that the exporting Rust root defines names its C typedef; delete the key";

/// The FFI boundaries among the files `paths` of a feature (relative to the
/// feature directory): every directory named [`FFI_NAME`] that holds a
/// `mod.rs`, at any depth, except one inside another boundary. In path order,
/// without a trailing `/`.
pub(crate) fn ffi_dirs<'a>(paths: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut dirs: Vec<&str> = paths
        .into_iter()
        .filter_map(|path| path.strip_suffix("/mod.rs"))
        .filter(|dir| dir.rsplit('/').next() == Some(FFI_NAME))
        .collect();
    dirs.sort_unstable();
    dirs.dedup();
    let mut outer: Vec<String> = Vec::new();
    for dir in dirs {
        if ffi_dir_of(&outer, dir).is_none() {
            outer.push(dir.to_string());
        }
    }
    outer
}

/// The FFI boundary of `dirs` ([`ffi_dirs`]) that holds the file or
/// directory `path`, relative to the feature directory.
pub(crate) fn ffi_dir_of<'a>(dirs: &'a [String], path: &str) -> Option<&'a str> {
    dirs.iter().map(String::as_str).find(|dir| {
        path.strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// The FFI boundary of `dirs` that holds the bindgen output of a
/// `[rust.bindgen]` with header `header` and its staged include: the boundary
/// of the header, else the root `ffi/`; `None` when that is no boundary.
pub(crate) fn bindgen_dir<'a>(dirs: &'a [String], header: &str) -> Option<&'a str> {
    ffi_dir_of(dirs, header)
        .or_else(|| dirs.iter().map(String::as_str).find(|dir| *dir == FFI_NAME))
}

/// Whether the source `path` (relative to the feature directory) is a
/// generated binding file ([`FFI_BINDINGS`], [`FFI_BINDINGS_OUTPUT`]) in a
/// directory named [`FFI_NAME`], which no source scan reads.
pub(crate) fn is_generated_binding(path: &str) -> bool {
    let (dir, file) = path.rsplit_once('/').unwrap_or(("", path));
    dir.rsplit('/').next() == Some(FFI_NAME) && matches!(file, FFI_BINDINGS | FFI_BINDINGS_OUTPUT)
}

/// The problem with the FFI boundaries `dirs` of a feature with the files
/// `paths` and the `[rust.bindgen]` header `bindgen` (when it has one), which
/// both the manifest check and the unsafe scan report as `E-RUST`: bindgen
/// output with no boundary to go to, or bindings that a boundary supplies
/// instead of generating them.
pub(crate) fn ffi_problem<'a>(
    dirs: &[String],
    bindgen: Option<&str>,
    paths: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    if let Some(header) = bindgen
        && bindgen_dir(dirs, header).is_none()
    {
        return Some(format!(
            "rust.bindgen needs an FFI boundary for its output: its header {header} is in no ffi/ directory that holds a mod.rs, and the feature has no ffi/mod.rs"
        ));
    }
    if dirs.is_empty() && bindgen.is_none() {
        return None;
    }
    paths
        .into_iter()
        .find(|path| *path == FFI_BINDINGS || is_generated_binding(path))
        .map(|path| format!("{path} must be generated from C headers, not supplied"))
}
/// The parse error of the removed `[rust.bindgen] types` key.
pub(crate) const REMOVED_BINDGEN_TYPES: &str = "rust.bindgen.types is gone; lunar build derives the kernel types into abi/kernel-types.txt (run \"lunar build --bless\")";

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildSpec {
    #[serde(default)]
    pub flags: Flags,
    pub rust: Option<Rust>,
    /// The objects as written, or when none is written the objects derived
    /// from the feature directory ([`crate::build::manifest::derive::objects`]).
    #[serde(default)]
    pub object: Vec<Spanned<Object>>,
    /// The order of the derived module directories (`<module>/main.rs`), each
    /// once; without it they are in name order. Only without `object`.
    #[serde(default)]
    pub modules: Vec<String>,
    #[serde(default)]
    pub subdir: Vec<Spanned<Subdir>>,
    /// Sources compiled into an object of another feature, the host each
    /// entry names.
    #[serde(default)]
    pub contribute: Vec<Spanned<Contribute>>,
    /// Whether `object` was derived, not written.
    #[serde(skip)]
    pub derived_objects: bool,
    /// The FFI boundaries of the feature ([`ffi_dirs`]); set when the
    /// feature is loaded from its files.
    #[serde(skip)]
    pub ffi_dirs: Vec<String>,
    /// The crates of the Rust runtime that the feature's Rust links
    /// (`--extern` each): all of them for a feature with Rust sources that
    /// is not the runtime's provider, none otherwise or without a runtime;
    /// set when the feature is loaded from its files.
    #[serde(skip)]
    pub links: Vec<String>,
    /// The bindgen `--ctypes-prefix` that the Rust runtime declares; `None`
    /// without a runtime. Set when the feature is loaded from its files.
    #[serde(skip)]
    pub ctypes_prefix: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rust {
    /// The removed `ffi` key, which fails the parse ([`FFI_KEY_REMOVED`]): the
    /// FFI boundaries are the `ffi/` directories with a `mod.rs` ([`ffi_dirs`]).
    #[serde(default, rename = "ffi", deserialize_with = "removed_ffi_key")]
    removed_ffi: RemovedKey,
    /// The removed export keys, which fail the parse with their reasons: native exports
    /// take their headers from `lunar::export_headers!`, their C data from the
    /// `LUNAR_RUST_EXPORT_VAR*` definitions of the C sources and their C types from the
    /// Rust sources.
    #[serde(
        default,
        rename = "export_headers",
        deserialize_with = "removed_export_headers_key"
    )]
    removed_export_headers: RemovedKey,
    #[serde(
        default,
        rename = "export_c_data",
        deserialize_with = "removed_export_c_data_key"
    )]
    removed_export_c_data: RemovedKey,
    #[serde(
        default,
        rename = "export_ffi_structs",
        deserialize_with = "removed_export_ffi_structs_key"
    )]
    removed_export_ffi_structs: RemovedKey,
    #[serde(
        default,
        rename = "export_ffi_typedefs",
        deserialize_with = "removed_export_ffi_typedefs_key"
    )]
    removed_export_ffi_typedefs: RemovedKey,
    /// Explicit, nonrecursive feature-local C layouts from the real staged headers.
    pub bindgen: Option<FeatureBindings>,
}

/// A key that no longer exists: present, it fails the parse with the reason.
#[derive(Debug, Clone, Default, PartialEq)]
struct RemovedKey;

fn removed_ffi_key<'de, D: serde::Deserializer<'de>>(_: D) -> Result<RemovedKey, D::Error> {
    Err(serde::de::Error::custom(FFI_KEY_REMOVED))
}

fn removed_export_headers_key<'de, D: serde::Deserializer<'de>>(
    _: D,
) -> Result<RemovedKey, D::Error> {
    Err(serde::de::Error::custom(EXPORT_HEADERS_REMOVED))
}

fn removed_export_c_data_key<'de, D: serde::Deserializer<'de>>(
    _: D,
) -> Result<RemovedKey, D::Error> {
    Err(serde::de::Error::custom(EXPORT_C_DATA_REMOVED))
}

fn removed_export_ffi_structs_key<'de, D: serde::Deserializer<'de>>(
    _: D,
) -> Result<RemovedKey, D::Error> {
    Err(serde::de::Error::custom(EXPORT_FFI_STRUCTS_REMOVED))
}

fn removed_export_ffi_typedefs_key<'de, D: serde::Deserializer<'de>>(
    _: D,
) -> Result<RemovedKey, D::Error> {
    Err(serde::de::Error::custom(EXPORT_FFI_TYPEDEFS_REMOVED))
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeatureBindings {
    /// The bindgen input: the feature's one [`BINDINGS_HEADER`]
    /// ([`crate::build::manifest::derive::build`]); empty when it is not
    /// written and not derived yet.
    #[serde(default)]
    pub header: String,
    #[serde(default)]
    pub vars: Vec<String>,
    #[serde(default)]
    pub functions: Vec<String>,
    /// Feature-local header globs (`*` and `?` within one path segment)
    /// whose declared types, variables and functions are allowlisted too.
    #[serde(default)]
    pub allowlist_file: Vec<String>,
    /// The names found in the `allowlist_file` headers; filled when the
    /// feature is loaded from its directory.
    #[serde(skip)]
    pub file_names: super::bindgen_names::HeaderNames,
    /// The variables and functions derived from the Rust uses of the bindgen
    /// output ([`crate::build::manifest::derive::bindgen`]); filled when the
    /// feature is loaded with its sources.
    #[serde(skip)]
    pub derived: super::bindgen_names::HeaderNames,
    /// The kernel types of each KMI branch, from the golden
    /// [`crate::kmi::kernel_types::FILE`]; filled when the feature is loaded
    /// from its directory.
    #[serde(skip)]
    pub kernel_types: crate::kmi::kernel_types::Golden,
}

impl BuildSpec {
    /// The feature this one contributes sources to: the `host` of its first
    /// `contribute` entry (the check requires every entry to name it).
    pub fn host(&self) -> Option<&str> {
        self.contribute.first().map(|c| c.get_ref().host.as_str())
    }

    /// The names of the objects, written or derived.
    pub fn object_names(&self) -> impl Iterator<Item = &str> {
        self.object.iter().map(|o| o.get_ref().name.as_str())
    }

    /// The FFI boundary that holds the bindgen output of `[rust.bindgen]` and
    /// its staged include ([`bindgen_dir`]): the root `ffi` when the feature
    /// has no such boundary, which its check reports.
    pub fn bindgen_dir(&self) -> Option<&str> {
        let bindgen = self.rust.as_ref()?.bindgen.as_ref()?;
        Some(bindgen_dir(&self.ffi_dirs, &bindgen.header).unwrap_or(FFI_NAME))
    }

    pub(crate) fn has_object_glue(&self) -> bool {
        self.object.iter().any(|object| object.get_ref().glue)
    }

    /// Whether glue is derived for the feature: an object, or the Rust
    /// `contribute` entry, with `glue`.
    pub(crate) fn has_glue(&self) -> bool {
        self.has_object_glue() || self.contributed_rust().is_some_and(|entry| entry.glue)
    }

    /// The Rust entry of a contributor: the first `contribute` entry whose
    /// sources are exactly the crate root [`RUST_ROOT`] (the check allows
    /// one such entry and no other Rust entry). Staging replaces its
    /// sources, so a staged spec has none.
    pub fn contributed_rust(&self) -> Option<&Contribute> {
        self.contribute
            .iter()
            .map(Spanned::get_ref)
            .find(|entry| entry.sources == [RUST_ROOT])
    }

    pub(crate) fn contributed_rust_mut(&mut self) -> Option<&mut Contribute> {
        self.contribute
            .iter_mut()
            .map(Spanned::get_mut)
            .find(|entry| entry.sources == [RUST_ROOT])
    }

    /// The single object that the Rust entry of the contributor `id`
    /// stands for, which the scan, the glue derivation, the export gate
    /// and the generate stage read as they read an object: named after
    /// the last segment of the ID, with the entry's root, `glue`, `when`
    /// and derived glue. It has no `branches`: the entry's branches guard
    /// the host's contribution lines, and a glue object has none. Not part
    /// of the spec: the contributor builds no object of its own.
    pub fn contributed_object(&self, id: &str) -> Option<Object> {
        let entry = self.contributed_rust()?;
        Some(Object {
            name: contributed_name(id).to_string(),
            sources: entry.sources.clone(),
            when: entry.when.clone(),
            cflags: Vec::new(),
            local_include_dirs: Vec::new(),
            modinfo: None,
            modinfo_into: None,
            stated: Default::default(),
            branches: None,
            symbol_prefix: None,
            glue: entry.glue,
            part: Vec::new(),
            derived_glue: entry.derived_glue.clone(),
        })
    }

    /// The `LUNAR_RUST_HELPER` functions that the derived glue defines.
    pub fn glue_helpers(&self) -> impl Iterator<Item = &Helper> {
        self.object
            .iter()
            .filter_map(|object| object.get_ref().derived_glue.as_ref())
            .flat_map(|glue| &glue.helpers)
    }

    pub fn parse(text: &str) -> Result<Self, (String, Option<usize>)> {
        toml::from_str(text).map_err(|err| {
            let message = err.message().trim_end();
            // The hand-written list of kernel types of [rust.bindgen] was replaced by a
            // golden that the build derives.
            let message = if message.starts_with("unknown field `types`")
                && message.contains("`allowlist_file`")
            {
                REMOVED_BINDGEN_TYPES.to_string()
            } else {
                message.to_string()
            };
            (message, err.span().map(|s| s.start))
        })
    }

    /// Renames every Rust root of the spec to its staged name ([`staged_root`])
    /// wherever a source path names it: the sources of the objects and their
    /// parts. Returns each rename as (vendor path, staged path), so that the
    /// caller renames the staged file too. The build stages the files and
    /// reads the object files under these names; a check of the vendor tree
    /// reads the spec as written.
    pub fn stage_rust_roots(&mut self) -> Vec<(String, String)> {
        let mut renames = Vec::new();
        for object in &mut self.object {
            let object = object.get_mut();
            for source in object
                .sources
                .iter_mut()
                .chain(object.part.iter_mut().flat_map(|p| p.sources.iter_mut()))
            {
                if let Some(staged) = staged_root(&object.name, source) {
                    renames.push((std::mem::replace(source, staged.clone()), staged));
                }
            }
        }
        renames
    }
}

/// The file name of every Rust root (crate root): `main.rs` at the feature
/// root in a feature with one object, `<module>/main.rs` in a feature with
/// several.
pub const RUST_ROOT: &str = "main.rs";

/// The Rust module that the module directories of a feature with several Rust
/// objects share, reached from each as `#[path = "../common/mod.rs"] mod common;`.
pub const COMMON_ROOT: &str = "common/mod.rs";

/// The name the Rust root `source` of `object` is staged under:
/// `<dir>/main.rs` becomes `<dir>/<object>_main.rs`, `None` for any other
/// source. Kbuild names a Rust crate after its file (`--crate-name
/// $(basename $(notdir $@))`), so two built-in `main.rs` would collide; the
/// staged root stays in its directory, so `mod` and `#[path]` resolve as in
/// the vendor tree.
pub fn staged_root(object: &str, source: &str) -> Option<String> {
    let (dir, file) = match source.rsplit_once('/') {
        Some((dir, file)) => (Some(dir), file),
        None => (None, source),
    };
    if file != RUST_ROOT {
        return None;
    }
    let name = object.rsplit('/').next().unwrap_or(object);
    Some(match dir {
        Some(dir) => format!("{dir}/{name}_main.rs"),
        None => format!("{name}_main.rs"),
    })
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Flags {
    /// Kernel tree paths: `-I$(srctree)/<path>`.
    #[serde(default)]
    pub include_dirs: Vec<String>,
    /// Feature directory paths: `-I$(src)/<path>`.
    #[serde(default)]
    pub local_include_dirs: Vec<String>,
    /// `.c` files included by other sources and never built on their own.
    #[serde(default)]
    pub not_built: Vec<String>,
    #[serde(default)]
    pub cflags: Vec<String>,
    /// Sources the build tool writes into the staged directory (they may be
    /// listed in `sources` and must not exist in the vendor directory).
    #[serde(default)]
    pub generated: Vec<String>,
    /// Raw Kbuild lines appended after every generated line; they must not
    /// add objects (`obj-…`, `<object>-y`, `<object>-$(…)`).
    pub kbuild_extra: Option<String>,
    /// Expose this feature's options to kernel configuration in out-of-tree module mode.
    #[serde(default)]
    pub module_kconfig: bool,
}

/// `modinfo = "none"`: nothing is appended to the object's sources. Left
/// out, a C object gets the lunar tags and, for what its sources do not
/// state, generated `MODULE_*` lines ([`BuildSpec`] render).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Modinfo {
    None,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Object {
    pub name: String,
    pub sources: Vec<String>,
    pub when: String,
    #[serde(default)]
    pub cflags: Vec<String>,
    #[serde(default)]
    pub local_include_dirs: Vec<String>,
    /// Absent means the block for C objects; Rust writes its own modinfo.
    pub modinfo: Option<Modinfo>,
    pub modinfo_into: Option<String>,
    /// What the object's sources state of its module information, read
    /// by [`super::modinfo::scan_object`]; empty until then.
    #[serde(skip)]
    pub stated: super::modinfo::StatedModinfo,
    pub branches: Option<Vec<String>>,
    pub symbol_prefix: Option<String>,
    /// Whether the build generates glue for the object: one C unit derived
    /// from its Rust sources and the feature's C headers
    /// ([`super::glue_scan`]).
    #[serde(default)]
    pub glue: bool,
    #[serde(default)]
    pub part: Vec<Part>,
    /// The glue of an object with `glue`, once it is derived.
    #[serde(skip)]
    pub derived_glue: Option<ObjectGlue>,
}

pub use lunar_plugin_api::generate::{
    DataDeclaration, DataPlacement, DerivedEntry, GlueEntry, Helper, ObjectGlue,
};

/// What lunar asks of the glue of an object ([`ObjectGlue`], derived from
/// the feature's Rust sources and C headers by
/// [`super::glue_scan::derive`]).
pub trait ObjectGlueExt {
    /// The entries of the unit, in its order.
    fn glue_entries(&self) -> impl Iterator<Item = &GlueEntry>;
    /// The feature headers that the unit includes: those that declare an
    /// entry and those that define a helper, in path order, each once.
    fn includes(&self) -> Vec<&str>;
    /// The functions the generated C defines for Rust to call, as bindgen
    /// allowlist entries: the helpers, then callback functions and trace
    /// bridges. Data, exports and native functions are defined in Rust,
    /// which needs no binding for them.
    fn c_functions(&self) -> Vec<String>;
}

impl ObjectGlueExt for ObjectGlue {
    fn glue_entries(&self) -> impl Iterator<Item = &GlueEntry> {
        self.entries.iter().map(|derived| &derived.entry)
    }

    fn includes(&self) -> Vec<&str> {
        let headers: std::collections::BTreeSet<&str> = self
            .entries
            .iter()
            .flat_map(|derived| [derived.header.as_deref(), derived.target_header.as_deref()])
            .flatten()
            .chain(self.helpers.iter().map(|helper| helper.header.as_str()))
            .collect();
        headers.into_iter().collect()
    }

    fn c_functions(&self) -> Vec<String> {
        self.helpers
            .iter()
            .map(|helper| helper.name.clone())
            .chain(self.glue_entries().filter_map(|entry| match entry {
                GlueEntry::Callback { prototype, .. } | GlueEntry::Trace { prototype, .. } => {
                    prototype_name(prototype).map(str::to_string)
                }
                _ => None,
            }))
            .collect()
    }
}

/// Constructors of [`DerivedEntry`].
pub trait DerivedEntryExt {
    /// An entry that takes no header declaration.
    fn bare(entry: GlueEntry) -> Self;
}

impl DerivedEntryExt for DerivedEntry {
    fn bare(entry: GlueEntry) -> Self {
        Self {
            entry,
            header: None,
            target_header: None,
        }
    }
}

fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// C keywords (and `bool`), which never name a declaration; shared with the
/// `allowlist_file` header scan.
pub(crate) const C_KEYWORDS: &[&str] = &[
    "_Alignas",
    "_Alignof",
    "_Atomic",
    "_Bool",
    "_Static_assert",
    "_Thread_local",
    "auto",
    "bool",
    "break",
    "case",
    "char",
    "const",
    "continue",
    "default",
    "do",
    "double",
    "else",
    "enum",
    "extern",
    "float",
    "for",
    "goto",
    "if",
    "inline",
    "int",
    "long",
    "register",
    "restrict",
    "return",
    "short",
    "signed",
    "sizeof",
    "static",
    "struct",
    "switch",
    "typedef",
    "union",
    "unsigned",
    "void",
    "volatile",
    "while",
];

/// Whether `name` can name a glue function or trace event: an identifier
/// that is not a C keyword.
fn function_name(name: &str) -> bool {
    is_ident(name) && !C_KEYWORDS.contains(&name)
}

/// Whether `name` can name glue data: a function name that does not start
/// with `__`, which kernel attributes such as `__ro_after_init` use.
fn item_name(name: &str) -> bool {
    function_name(name) && !name.starts_with("__")
}

/// Whether `len`, the text between the brackets of an array extent, is a
/// length: a number, a macro or a constant expression of them (identifiers,
/// digits, spaces, `+ - * / ( )`, with balanced parentheses).
pub fn array_extent(len: &str) -> bool {
    let mut depth = 0usize;
    !len.trim().is_empty()
        && len.chars().all(|c| {
            match c {
                '(' => depth += 1,
                ')' if depth == 0 => return false,
                ')' => depth -= 1,
                _ => {}
            }
            c.is_ascii_alphanumeric() || " _+-*/()".contains(c)
        })
        && depth == 0
}

/// The parser of [`DataDeclaration`].
pub trait DataDeclarationExt: Sized {
    /// Parses the declaration of a data object as a feature header writes
    /// it, without `extern`: `unsigned int x[2]`, `char *names[NR_NAMES]`,
    /// `const int x`, `char *const names[4]`, `unsigned int x __read_mostly`
    /// or `DECLARE_PER_CPU(struct t, x)`. Words may be separated by any
    /// whitespace; array lengths may be macros or constant expressions;
    /// `__read_mostly` is the only attribute, and a storage class or an
    /// initial value is refused.
    fn parse(text: &str) -> Result<Self, String>;
}

impl DataDeclarationExt for DataDeclaration {
    fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let form = "declare the object in a feature header as \"extern unsigned int x[2];\", \"extern const int x;\", \"extern char *const names[NR_NAMES];\", \"extern unsigned int x __read_mostly;\" or \"DECLARE_PER_CPU(struct t, x);\"";
        let bad = |why: &str| format!("data declaration {text:?} {why}; {form}");
        if let Some(inner) = text
            .strip_prefix("DECLARE_PER_CPU(")
            .or_else(|| text.strip_prefix("DEFINE_PER_CPU("))
            .and_then(|rest| rest.strip_suffix(')'))
        {
            let (ty, name) = inner
                .rsplit_once(',')
                .ok_or_else(|| bad("names no variable"))?;
            let ty = ty.split_whitespace().collect::<Vec<_>>().join(" ");
            let name = name.trim();
            if !item_name(name) || ty.is_empty() || ty.contains(['[', '(', ',', '=', ';']) {
                return Err(bad("must be DECLARE_PER_CPU(<type>, <name>)"));
            }
            return Ok(Self {
                name: name.into(),
                c_type: ty,
                placement: DataPlacement::Percpu,
            });
        }
        if text.contains('=') {
            return Err(bad(
                "has an initial value; the Rust definition holds it, so leave out \"= …\"",
            ));
        }
        let (head, extents) = text.split_at(text.find('[').unwrap_or(text.len()));
        if head.contains(['(', ')', ',', ';']) {
            return Err(bad(
                "has parentheses, a comma or a semicolon: attributes other than __read_mostly are not supported, and a function pointer or a pointer to an array needs a typedef (write \"<typedef> x\")",
            ));
        }
        let mut words: Vec<&str> = head.split_whitespace().collect();
        if let Some(word) = words
            .iter()
            .find(|w| matches!(**w, "static" | "extern" | "register" | "typedef" | "inline"))
        {
            return Err(bad(&format!("has the storage class {word:?}")));
        }
        let mut read_mostly = words.contains(&"__read_mostly");
        words.retain(|word| *word != "__read_mostly");
        let head = words.join(" ");
        let start = head
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .map_or(0, |i| i + 1);
        let (base, name) = (head[..start].trim_end(), &head[start..]);
        let mut lengths = String::new();
        let mut rest = extents.trim_start();
        while let Some(group) = rest.strip_prefix('[') {
            match group.split_once(']') {
                Some((len, _)) if len.trim().is_empty() => {
                    return Err(bad(
                        "has an empty array extent; write the length, for example [8] or [NR_CPUS]",
                    ));
                }
                Some((len, after)) if !len.contains('[') => {
                    if !array_extent(len) {
                        return Err(bad(&format!(
                            "has the array extent [{len}]; an array length is a number, a macro or a constant expression of them"
                        )));
                    }
                    lengths.push('[');
                    lengths.push_str(&len.split_whitespace().collect::<Vec<_>>().join(" "));
                    lengths.push(']');
                    rest = after.trim_start();
                }
                _ => return Err(bad("has an unclosed array extent")),
            }
        }
        if !extents.is_empty() && rest == "__read_mostly" {
            read_mostly = true;
            rest = "";
        }
        if rest.starts_with("__") {
            return Err(bad(&format!(
                "ends with {rest:?}; __read_mostly is the only attribute"
            )));
        }
        if !rest.is_empty() {
            return Err(bad("has text after its array extents"));
        }
        if name.starts_with("__") {
            return Err(bad(&format!(
                "ends with {name:?}; __read_mostly is the only attribute, and a data name must not start with \"__\""
            )));
        }
        if !item_name(name) || base.is_empty() {
            return Err(bad("names no type and variable"));
        }
        // `const` qualifies the object itself when it follows the last `*`,
        // or anywhere when the type is not a pointer.
        let object = base.rsplit_once('*').map_or(base, |(_, after)| after);
        let constant = object.split([' ', '*']).any(|word| word == "const");
        let placement = match (read_mostly, constant) {
            (true, true) => return Err(bad("is both const and __read_mostly")),
            (true, false) => DataPlacement::ReadMostly,
            (false, true) => DataPlacement::Rodata,
            (false, false) => DataPlacement::Writable,
        };
        Ok(Self {
            name: name.into(),
            c_type: format!("{base}{lengths}"),
            placement,
        })
    }
}

/// The function name of a C prototype `ret name(params)`.
pub fn prototype_name(prototype: &str) -> Option<&str> {
    let head = prototype.split_once('(')?.0.trim_end();
    let start = head
        .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .map_or(0, |i| i + 1);
    let name = &head[start..];
    is_ident(name).then_some(name)
}

/// The section a data object must be in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlueDataSection {
    ReadMostly,
    Rodata,
    Percpu,
}

pub use lunar_plugin_api::scan::GlueArg;

impl Object {
    /// A single-file object: one source whose path without the extension is
    /// the object name, and no parts. Anything else is a composite object.
    pub fn is_single(&self) -> bool {
        self.part.is_empty()
            && self.sources.len() == 1
            && stem(&self.sources[0]) == Some(self.name.as_str())
    }

    /// The object's sources and those of its parts.
    pub fn all_sources(&self) -> impl Iterator<Item = &String> {
        self.sources
            .iter()
            .chain(self.part.iter().flat_map(|p| p.sources.iter()))
    }

    pub fn is_rust(&self) -> bool {
        self.all_sources().any(|s| s.ends_with(".rs"))
    }

    /// The object's only Rust source among its own sources (not those of
    /// its parts): the root of its crate, which the glue unit goes next
    /// to; `None` without one or with several.
    pub fn rust_leaf(&self) -> Option<&str> {
        let mut rust = self.sources.iter().filter(|s| s.ends_with(".rs"));
        match (rust.next(), rust.next()) {
            (Some(leaf), None) => Some(leaf),
            _ => None,
        }
    }

    /// Whether a modinfo block is appended to a source of the object: a C
    /// object without `modinfo = "none"`.
    pub fn appends_modinfo(&self) -> bool {
        !self.is_rust() && self.modinfo.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Part {
    pub sources: Vec<String>,
    pub when: String,
    pub branches: Option<Vec<String>>,
    #[serde(default)]
    pub cflags: Vec<String>,
    #[serde(default)]
    pub local_include_dirs: Vec<String>,
}

/// Sources of a contributing feature built into an object of its host. Each
/// entry acts as one part of the host object, with its own `when`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Contribute {
    /// The feature whose object the sources compile into; every entry of a
    /// feature names the same host, which `relations.requires` lists too.
    pub host: String,
    /// The name of an object in the host's `build.toml`.
    pub object: String,
    /// `.c` and `.S` files of the contributing feature, or its Rust crate
    /// root `main.rs` alone ([`BuildSpec::contributed_rust`]); staging puts
    /// the generated glue unit and the staged root here instead.
    pub sources: Vec<String>,
    /// A key of the contributing feature's `config.toml`.
    pub when: String,
    pub branches: Option<Vec<String>>,
    #[serde(default)]
    pub cflags: Vec<String>,
    /// Directories of the contributing feature.
    #[serde(default)]
    pub local_include_dirs: Vec<String>,
    /// Directories of the contributor added to the host's include path.
    #[serde(default)]
    pub host_include_dirs: Vec<String>,
    /// Whether the build generates glue for the Rust entry, as for an
    /// object ([`Object::glue`]).
    #[serde(default)]
    pub glue: bool,
    /// The glue of a Rust entry with `glue`, once it is derived.
    #[serde(skip)]
    pub derived_glue: Option<ObjectGlue>,
}

impl Contribute {
    /// Whether the entry contributes Rust: a Rust entry lists the crate
    /// root `main.rs` alone, and after staging the glue unit and the
    /// staged root.
    pub fn is_rust(&self) -> bool {
        self.sources.iter().any(|source| source.ends_with(".rs"))
    }
}

/// The name of the object that a contributor's Rust crate stands for
/// ([`BuildSpec::contributed_object`]): the last segment of its ID.
pub fn contributed_name(id: &str) -> &str {
    id.rsplit('/').next().unwrap_or(id)
}

/// The staged name of the Rust root of the contributor `id`, below its
/// `contrib/<ID>/` directory: `<last ID segment>_main.rs`, for the reason of
/// [`staged_root`].
pub fn contributed_root(id: &str) -> String {
    format!("{}_{RUST_ROOT}", contributed_name(id))
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Subdir {
    pub path: String,
    pub when: String,
}

/// `path` without its `.c`, `.S` or `.rs` extension.
pub fn stem(path: &str) -> Option<&str> {
    path.strip_suffix(".c")
        .or_else(|| path.strip_suffix(".S"))
        .or_else(|| path.strip_suffix(".rs"))
}

/// The Kbuild VERSION.PATCHLEVEL of an androidNN-major.minor branch.
pub fn branch_version(branch: &str) -> Option<String> {
    let (android, version) = branch.strip_prefix("android")?.split_once('-')?;
    let (major, minor) = version.split_once('.')?;
    if [android, major, minor]
        .iter()
        .any(|s| s.is_empty() || !s.bytes().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    Some(format!(
        "{}.{}",
        major.parse::<u32>().ok()?,
        minor.parse::<u32>().ok()?
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_declarations_take_the_name_type_and_section_rule() {
        for (text, name, c_type, placement) in [
            (
                "unsigned int x[2]",
                "x",
                "unsigned int[2]",
                DataPlacement::Writable,
            ),
            ("u8 x[2] [3]", "x", "u8[2][3]", DataPlacement::Writable),
            (
                "u8 x[2] __read_mostly",
                "x",
                "u8[2]",
                DataPlacement::ReadMostly,
            ),
            (
                "unsigned int\tx \t__read_mostly",
                "x",
                "unsigned int",
                DataPlacement::ReadMostly,
            ),
            (
                "unsigned int __read_mostly x",
                "x",
                "unsigned int",
                DataPlacement::ReadMostly,
            ),
            ("__u32 x", "x", "__u32", DataPlacement::Writable),
            ("const int x", "x", "const int", DataPlacement::Rodata),
            (
                "const char *p",
                "p",
                "const char *",
                DataPlacement::Writable,
            ),
            (
                "char *const names[4]",
                "names",
                "char *const[4]",
                DataPlacement::Rodata,
            ),
            ("int *const q", "q", "int *const", DataPlacement::Rodata),
            (
                "const char *const p",
                "p",
                "const char *const",
                DataPlacement::Rodata,
            ),
            (
                "DECLARE_PER_CPU(struct  t, x)",
                "x",
                "struct t",
                DataPlacement::Percpu,
            ),
            (
                "struct stats x[WALT_NR_CPUS]",
                "x",
                "struct stats[WALT_NR_CPUS]",
                DataPlacement::Writable,
            ),
            (
                "u8 x[ 2  *  (N + 1) ][M]",
                "x",
                "u8[2 * (N + 1)][M]",
                DataPlacement::Writable,
            ),
        ] {
            assert_eq!(
                DataDeclaration::parse(text),
                Ok(DataDeclaration {
                    name: name.into(),
                    c_type: c_type.into(),
                    placement,
                }),
                "{text}"
            );
        }
        for (text, why) in [
            (
                "int x __ro_after_init",
                "__read_mostly is the only attribute",
            ),
            (
                "int x __cacheline_aligned",
                "__read_mostly is the only attribute",
            ),
            ("int x[2] __initdata", "__read_mostly is the only attribute"),
            ("int x[2] y", "text after its array extents"),
            ("int x[2", "unclosed array extent"),
            ("int x __aligned(8)", "has parentheses"),
            ("int (*p)[4]", "needs a typedef"),
            ("int x[]", "empty array extent"),
            ("int x[N;]", "an array length is a number"),
            ("int x[(N]", "an array length is a number"),
            ("int x[N)(]", "an array length is a number"),
            ("int return", "names no type and variable"),
            ("_Atomic int if", "names no type and variable"),
            ("int x = y", "has an initial value"),
            ("static int s", "storage class \"static\""),
            ("extern int s", "storage class \"extern\""),
            ("unsigned int", "names no type and variable"),
            ("counts", "names no type and variable"),
            ("const int x __read_mostly", "both const and __read_mostly"),
            ("DECLARE_PER_CPU(int, __x)", "must be DECLARE_PER_CPU"),
        ] {
            let err = DataDeclaration::parse(text).unwrap_err();
            assert!(
                err.contains(why) && err.contains("declare the object in a feature header"),
                "{text}: {err}"
            );
        }
    }

    #[test]
    fn object_glue_is_a_flag_and_its_unit_lists_headers_and_functions() {
        let object = |glue: &str| {
            toml::from_str::<Object>(&format!(
                "name = \"one\"\nsources = [\"one.c\", \"main.rs\"]\nwhen = \"enable\"\n{glue}"
            ))
        };
        assert!(object("glue = true").unwrap().glue);
        assert!(!object("").unwrap().glue);
        assert_eq!(object("glue = true").unwrap().rust_leaf(), Some("main.rs"));
        let two: Object = toml::from_str(
            "name = \"one\"\nsources = [\"main.rs\", \"other.rs\"]\nwhen = \"enable\"\nglue = true",
        )
        .unwrap();
        assert_eq!(two.rust_leaf(), None, "the leaf is the only Rust source");
        for old in [
            "glue = {}",
            "glue = { rust_leaf = \"main.rs\" }",
            "[glue]\nheaders = [\"ffi/one.h\"]",
        ] {
            let err = object(old).unwrap_err().to_string();
            assert!(err.contains("expected a boolean"), "{old}: {err}");
        }
        let callback = GlueEntry::Callback {
            prototype: "void cb(int a)".into(),
            target: "cb_rust".into(),
            args: None,
        };
        let trace = GlueEntry::Trace {
            event: "tick".into(),
            prototype: "void rust_do_trace_tick(int cpu)".into(),
        };
        let native = GlueEntry::Native {
            prototype: "void n(void)".into(),
        };
        let header = |entry: &GlueEntry, header: &str| DerivedEntry {
            entry: entry.clone(),
            header: Some(header.into()),
            target_header: None,
        };
        let glue = ObjectGlue {
            entries: vec![
                DerivedEntry::bare(GlueEntry::Srcu {
                    name: "readers".into(),
                }),
                header(&callback, "ffi/b.h"),
                header(&native, "ffi/a.h"),
                header(&trace, "ffi/b.h"),
            ],
            helpers: vec![Helper {
                name: "h".into(),
                prototype: "int h(int a)".into(),
                header: "ffi/c.h".into(),
            }],
        };
        assert_eq!(glue.includes(), ["ffi/a.h", "ffi/b.h", "ffi/c.h"]);
        assert_eq!(glue.c_functions(), ["h", "cb", "rust_do_trace_tick"]);
        assert_eq!(glue.glue_entries().nth(2), Some(&native));
    }

    #[test]
    fn ffi_boundaries_are_the_outermost_ffi_directories_with_a_mod_rs() {
        let paths = [
            "main.rs",
            "ffi/mod.rs",
            "ffi/sub/ffi/mod.rs",
            "m/ffi/mod.rs",
            "m/ffi/x.rs",
            "n/ffi/x.rs",
            "common/ffi/mod.rs",
            "xffi/mod.rs",
            "ffi_other/mod.rs",
        ];
        let dirs = ffi_dirs(paths);
        assert_eq!(dirs, ["common/ffi", "ffi", "m/ffi"]);
        assert_eq!(ffi_dir_of(&dirs, "ffi/sub/ffi/y.rs"), Some("ffi"));
        assert_eq!(ffi_dir_of(&dirs, "m/ffi/x.rs"), Some("m/ffi"));
        assert_eq!(ffi_dir_of(&dirs, "n/ffi/x.rs"), None);
        assert_eq!(ffi_dir_of(&dirs, "ffi_other/mod.rs"), None);
        assert_eq!(bindgen_dir(&dirs, "common/ffi/a.h"), Some("common/ffi"));
        assert_eq!(bindgen_dir(&dirs, "include/a.h"), Some("ffi"));
        let modules = ffi_dirs(["m/ffi/mod.rs"]);
        assert_eq!(bindgen_dir(&modules, "include/a.h"), None);
        assert!(ffi_problem(&modules, Some("include/a.h"), []).is_some());
        assert!(ffi_problem(&modules, Some("m/ffi/a.h"), ["m/ffi/mod.rs"]).is_none());
        assert!(
            ffi_problem(&modules, None, ["m/ffi/ffi_bindings_generated.rs"])
                .is_some_and(|problem| problem.contains("not supplied"))
        );
        assert!(is_generated_binding("m/ffi/ffi_bindings.rs"));
        assert!(is_generated_binding("ffi/ffi_bindings_generated.rs"));
        assert!(!is_generated_binding("ffi_bindings.rs"));
        assert!(!is_generated_binding("m/ffi/mod.rs"));
    }
}
