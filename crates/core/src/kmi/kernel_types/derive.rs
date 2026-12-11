// SPDX-License-Identifier: Apache-2.0
//! Derives the kernel types of a feature with `[rust.bindgen]`.
//!
//! 1. The roots: the names the feature's Rust sources use in type positions without a
//!    path into `lunar::bindings` ([`super::roots`]), the types of the enum constants it
//!    names, and the types of its `allowlist_file` headers.
//! 2. The probe: the formal bindgen command made recursive over the roots, with the types
//!    that `lunar::bindings` defines and those that the Rust module including the output
//!    provides blocked and kept opaque ([`super::probe`]). A root reached through the
//!    including module stays on the allowlist when the module provides it only through
//!    a glob import.
//! 3. The closure over the probe output ([`super::output`]): the roots and the types
//!    the bindgen functions and variables reference, then every type whose layout they
//!    need and every pointed-to type that the lunar crate does not declare.
//!
//! The kernel types are the closure without the `allowlist_file` types, which the formal
//! command generates anyway, and without bindgen's names of nested anonymous types.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use lunar_plugin_api::scan::{KernelTypeRoots, PathRoot, RootUses};

pub use super::output::LunarNames;
use super::output::{self, Output};
use super::probe;
use crate::build::facts::FeatureFacts;

/// The probe of one feature and what reads its output.
#[derive(Debug, Clone)]
pub struct Plan {
    /// The probe command.
    pub argv: Vec<String>,
    target: PathBuf,
    /// The names in type positions.
    type_uses: BTreeSet<String>,
    /// Every name, for the enum constants among them.
    any_uses: BTreeSet<String>,
    /// The types provided with their layout: by the lunar crate or the Rust scope.
    complete: BTreeSet<String>,
    /// Every type provided.
    any: BTreeSet<String>,
    file_types: BTreeSet<String>,
}

/// The names of `lunar::bindings`, from the Rust bindings files `files`; a file that does
/// not exist is skipped.
pub fn lunar_names(files: &[&Path]) -> Result<LunarNames> {
    let mut names = LunarNames::default();
    for path in files {
        match fs::read_to_string(path) {
            Ok(text) => names.add(&text),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("cannot read {}", path.display()));
            }
        }
    }
    Ok(names)
}

/// The kernel type roots of the Rust sources of the feature in `dir`, from its source facts
/// `facts`: its `.rs` files, each path without a hidden component. An error for the first of
/// them, in path order, that cannot be read as text.
pub fn rust_roots<'a>(dir: &Path, facts: &'a FeatureFacts) -> Result<&'a KernelTypeRoots> {
    let copy = &facts.copy;
    let mut unread: Vec<(&String, &String)> = copy
        .errors
        .iter()
        .chain(&copy.not_utf8)
        .filter(|(path, _)| {
            path.ends_with(".rs") && !path.split('/').any(|part| part.starts_with('.'))
        })
        .collect();
    unread.sort_by(|a, b| Path::new(a.0).cmp(Path::new(b.0)));
    if let Some((path, error)) = unread.first() {
        return Err(anyhow!("{error}"))
            .with_context(|| format!("cannot read {}", dir.join(path).display()));
    }
    facts.kernel_type_roots()
}

/// The uses of the file `file` once the names of `lunar::bindings` (`lunar_all`) are known:
/// its type names, every name, and the names that are roots only through imports.
fn with_lunar(
    file: &RootUses,
    lunar_all: &BTreeSet<String>,
) -> (BTreeSet<String>, BTreeSet<String>, BTreeSet<String>) {
    let mut types = file.types.clone();
    let mut any = file.any.clone();
    let mut import_only = file.import_only.clone();
    if let Some(glob) = &file.glob {
        any.extend(glob.any.difference(lunar_all).cloned());
        types.extend(glob.types.difference(lunar_all).cloned());
    }
    import_only.retain(|name| !types.contains(name));
    types.extend(import_only.iter().cloned());
    (types, any, import_only)
}

/// The probe of a feature: its formal bindgen command from the kbuild `.cmd` file text
/// `cmd`, the kernel type roots of its Rust sources `roots`, the names of
/// `lunar::bindings`, the types of its `allowlist_file` headers, and the probe's output
/// and dependency paths in the runner view.
pub fn plan(
    cmd: &str,
    roots: &KernelTypeRoots,
    lunar: &LunarNames,
    file_types: &[String],
    output: &str,
    depfile: &str,
) -> Result<Plan> {
    let (target, command) = probe::saved_command(cmd)?;
    let argv = probe::shell_split(&command).context("cannot split the bindgen command")?;
    let mut type_uses = BTreeSet::new();
    let mut any_uses = BTreeSet::new();
    for file in &roots.files {
        let (types, any, import_only) = with_lunar(file, &lunar.all);
        type_uses.extend(
            types
                .into_iter()
                .filter(|name| !import_only.contains(name) || !roots.rust_values.contains(name)),
        );
        any_uses.extend(any);
    }
    let include_modules = &roots.include_modules;
    let scope = &roots.scope;
    // A type the feature defines in Rust anywhere is no root.
    type_uses.retain(|t| !roots.rust_types.contains(t));
    let file_types: BTreeSet<String> = file_types.iter().cloned().collect();
    let mut complete: BTreeSet<String> = lunar.complete.union(scope).cloned().collect();
    let mut any: BTreeSet<String> = lunar.all.union(scope).cloned().collect();
    for PathRoot {
        parent: module,
        leaf: name,
    } in &roots.paths
    {
        if include_modules.contains(module.as_str())
            && !scope.contains(name)
            && lunar.all.contains(name)
        {
            complete.remove(name);
            any.remove(name);
        }
    }
    let block: BTreeSet<String> = complete.difference(&file_types).cloned().collect();
    let allowlist: BTreeSet<String> = type_uses
        .iter()
        .chain(&roots.prefixes)
        .chain(&file_types)
        .filter(|t| !block.contains(*t))
        .cloned()
        .collect();
    let argv = probe::rewrite(&argv, &allowlist, &block, output, depfile)?;
    Ok(Plan {
        argv,
        target: target.to_path_buf(),
        type_uses,
        any_uses,
        complete,
        any,
        file_types,
    })
}

impl Plan {
    /// The host directory make ran in for the saved command in `cmd`.
    pub fn workdir(&self, cmd: &Path, out: &Path) -> Result<PathBuf> {
        probe::workdir(&self.target, cmd, out)
    }

    /// The shell script that runs the probe.
    pub fn script(&self) -> String {
        probe::script(&self.argv)
    }

    /// The kernel types of the feature, from the probe output `text`.
    pub fn finish(&self, text: &str) -> Result<BTreeSet<String>> {
        let parsed: Output = output::parse(text).context("cannot read the bindgen probe output")?;
        // The type uses, the constants among all names and the allowlist_file types.
        let start: BTreeSet<String> = self
            .type_uses
            .iter()
            .filter(|name| parsed.items.contains_key(*name))
            .chain(
                self.any_uses
                    .iter()
                    .filter(|name| parsed.consts.contains_key(*name)),
            )
            .chain(&self.file_types)
            .cloned()
            .collect();
        let found =
            output::closure(&parsed, &start, &self.complete, &self.any).map_err(|missing| {
                anyhow::anyhow!(
                    "the bindgen probe output references types it does not define: {}",
                    missing.into_iter().collect::<Vec<_>>().join(", ")
                )
            })?;
        Ok(found
            .into_iter()
            .filter(|name| !self.file_types.contains(name))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CMD: &str = "savedcmd_lunar/x/ffi/ffi_bindings_generated.rs := bindgen h.h --no-recursive-allowlist \
        --generate types,functions --allowlist-type 'old' --allowlist-function 'f' -o lunar/x/ffi/ffi_bindings_generated.rs \
        -- -Wp,-MMD,lunar/x/ffi/.ffi_bindings_generated.rs.d -I./include\n";

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| (*n).to_string()).collect()
    }

    /// The kernel type roots of the Rust files `files` (path and text), as the plugin read
    /// them.
    fn sources(files: &[(&str, &str)]) -> KernelTypeRoots {
        crate::build::facts::recorded::facts(files, None)
            .kernel_type_roots
            .expect("the kernel type roots are complete")
    }

    #[test]
    fn a_feature_derives_the_types_its_rust_needs() {
        let mut lunar = LunarNames::default();
        lunar.add(
            "pub struct task_struct { pub x: u8 }\npub struct blkcg {\n    _opaque: [u8; 0],\n}\n",
        );
        let sources = sources(&[
            (
                "ffi/layout.rs",
                "pub(crate) mod private {\n use lunar::bindings::*;\n use lunar::ffi::c_void;\n \
                 type binder_node = c_void;\n include!(\"ffi_bindings.rs\");\n}\n",
            ),
            (
                "main.rs",
                "use crate::ffi::private::binder_proc;\nuse lunar::bindings;\n\
                 fn f(p: *mut binder_proc, t: *mut bindings::task_struct, c: u32) -> bool {\n \
                 c == cpq_layout_CPQ_A\n}\nstruct Mine;\nfn g(m: Mine) {}\n",
            ),
        ]);
        let plan = plan(
            CMD,
            &sources,
            &lunar,
            &["hdr_type".to_string()],
            "p/o.rs",
            "p/o.d",
        )
        .unwrap();
        let line = plan.argv.join(" ");
        assert!(
            line.contains("--allowlist-type binder_proc|cpq_layout|hdr_type "),
            "{line}"
        );
        assert!(
            line.contains("--blocklist-type binder_node|c_void|task_struct --opaque-type"),
            "{line}"
        );
        assert!(!line.contains("Mine"), "{line}");
        let output = "pub type cpq_layout = ::lunar::ffi::c_uint;\n\
                      pub const cpq_layout_CPQ_A: cpq_layout = 0;\n\
                      pub struct binder_proc { pub node: *mut binder_node, pub alloc: binder_alloc, pub cg: *mut blkcg }\n\
                      pub struct binder_alloc { pub t: *mut task_struct, pub o: other }\n\
                      pub struct other { pub x: u8 }\n\
                      pub struct hdr_type { pub y: u8 }\n\
                      extern \"C\" { pub fn f(a: *mut fn_arg); }\n\
                      pub struct fn_arg { pub z: u8 }\n";
        assert_eq!(
            plan.finish(output).unwrap(),
            set(&[
                "binder_alloc",
                "binder_proc",
                "cpq_layout",
                "fn_arg",
                "other"
            ])
        );
        assert!(plan.script().starts_with("#!/bin/sh\n"));
    }

    #[test]
    fn an_imported_rust_value_only_roots_a_type_if_the_sources_use_it_as_one() {
        let lunar = LunarNames::default();
        for (local_use, other_use, allowed) in [
            ("", "", false),
            ("fn f(g: *mut generated::task_group) {}", "", true),
            ("", "fn f(g: *mut generated::task_group) {}", true),
            ("fn f(g: *mut task_group) {}", "", true),
        ] {
            let module = format!("pub(crate) use layout::{{task_group}};\n{local_use}");
            let sources = sources(&[
                ("ffi/mod.rs", &module),
                ("ffi/layout.rs", "pub(super) fn task_group() {}"),
                ("user.rs", other_use),
            ]);
            let plan = plan(CMD, &sources, &lunar, &[], "p/o.rs", "p/o.d").unwrap();
            let allowlisted = plan.argv.windows(2).any(|args| {
                args[0] == "--allowlist-type" && args[1].split('|').any(|name| name == "task_group")
            });
            assert_eq!(allowlisted, allowed, "{local_use} {other_use}");
        }
    }

    #[test]
    fn a_path_into_the_include_module_derives_a_type_in_the_lunar_glob() {
        let output = "pub struct rq_flags { pub flags: u32 }\n";
        let mut lunar = LunarNames::default();
        lunar.add(output);
        let qualified = "fn f(flags: super::generated::rq_flags) {}";
        for (external_use, reexport, derived) in [
            (qualified, "", true),
            ("use super::generated::rq_flags;", "", true),
            ("", "", false),
            (qualified, "pub use lunar::bindings::rq_flags;", false),
            ("fn f(flags: other::rq_flags) {}", "", false),
        ] {
            let including = format!(
                "mod generated {{ use lunar::bindings::*; {reexport} \
                 fn bare(flags: rq_flags) {{}} include!(\"ffi_bindings.rs\"); }}"
            );
            let sources = sources(&[("ffi/mod.rs", &including), ("ffi/user.rs", external_use)]);
            let plan = plan(CMD, &sources, &lunar, &[], "p/o.rs", "p/o.d").unwrap();
            let line = plan.argv.join(" ");
            assert_eq!(
                line.contains("--allowlist-type rq_flags "),
                derived,
                "{line}"
            );
            assert_eq!(
                line.contains("--blocklist-type rq_flags "),
                !derived,
                "{line}"
            );
            assert_eq!(plan.any.contains("rq_flags"), !derived);
            assert_eq!(plan.finish(output).unwrap().contains("rq_flags"), derived);
        }
    }
}
