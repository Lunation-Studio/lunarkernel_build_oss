// SPDX-License-Identifier: Apache-2.0
//! Vendor hooks used by the modules of a module set, read from their
//! symbol tables, and hooks declared by a kernel tree.
//!
//! A module that registers `android_vh_<x>` or `android_rvh_<x>` references
//! the tracepoint `__tracepoint_android_(r)vh_<x>`, which stays undefined in
//! the `.ko`. Calling a restricted hook from a module is rare, so such a
//! reference is taken as one registration. How often a module registers a
//! hook and with which `data` would need a disassembly of its calls to
//! `android_rvh_probe_register`, which is not done here.

use std::collections::BTreeSet;

use crate::device::modules;
use crate::device::verify::{LoadedModule, LoadedSet};
use crate::kmi::modcheck::ModuleInfo;

pub const VH_TRACEPOINT: &str = "__tracepoint_android_vh_";
pub const RVH_TRACEPOINT: &str = "__tracepoint_android_rvh_";
/// The partition of the GKI modules, which vendor_dlkm's
/// `system_dlkm.modules.blocklist` filters.
pub(crate) const GKI_PARTITION: &str = "system_dlkm";

/// The hooks of one module: names without the `android_vh_` or
/// `android_rvh_` prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleHooks {
    pub partition: String,
    pub file: String,
    /// The module name (`-` replaced by `_`).
    pub name: String,
    pub vh: BTreeSet<String>,
    pub rvh: BTreeSet<String>,
}

/// The vendor hooks a module references: (normal, restricted).
pub fn referenced_hooks(info: &ModuleInfo) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut vh = BTreeSet::new();
    let mut rvh = BTreeSet::new();
    for symbol in &info.undefined {
        if let Some(hook) = symbol.strip_prefix(RVH_TRACEPOINT) {
            rvh.insert(hook.to_string());
        } else if let Some(hook) = symbol.strip_prefix(VH_TRACEPOINT) {
            vh.insert(hook.to_string());
        }
    }
    (vh, rvh)
}

/// Why a module of the set does not load, or `None` when it does: it must
/// be listed in its partition's `modules.load`, not be named in that
/// partition's `modules.blocklist` (nor, for a GKI module, in a
/// `system_dlkm.modules.blocklist`), not be in `not_loaded` (modules the
/// kernel replaces or blocks; normalized names) and not have the name of a
/// module loaded before it.
fn not_loaded_reason(
    set: &LoadedSet,
    partition: usize,
    module: &LoadedModule,
    not_loaded: &BTreeSet<String>,
    seen: &BTreeSet<String>,
) -> Option<&'static str> {
    let lists = &set.partitions[partition].lists;
    let normalized = |list: &[String]| list.iter().any(|n| modules::module_name(n) == module.name);
    if !lists.load.iter().any(|f| f == &module.file) {
        Some("not in modules.load")
    } else if normalized(&lists.blocklist) {
        Some("in modules.blocklist")
    } else if module.partition == GKI_PARTITION
        && set
            .partitions
            .iter()
            .any(|p| normalized(&p.lists.system_blocklist))
    {
        Some("in system_dlkm.modules.blocklist")
    } else if not_loaded.contains(&module.name) {
        Some("replaced or blocked by the kernel")
    } else if seen.contains(&module.name) {
        Some("a module of the same name loads first")
    } else {
        None
    }
}

/// The hooks of the modules of `set` that would load (see
/// [`not_loaded_reason`]), in partition order.
pub fn loaded_module_hooks(set: &LoadedSet, not_loaded: &BTreeSet<String>) -> Vec<ModuleHooks> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for (index, partition) in set.partitions.iter().enumerate() {
        for module in &partition.modules {
            if not_loaded_reason(set, index, module, not_loaded, &seen).is_some() {
                continue;
            }
            seen.insert(module.name.clone());
            let (vh, rvh) = referenced_hooks(&module.info);
            out.push(ModuleHooks {
                partition: module.partition.clone(),
                file: module.file.clone(),
                name: module.name.clone(),
                vh,
                rvh,
            });
        }
    }
    out
}

/// The hooks declared in a header text: `DECLARE_HOOK(android_vh_<x>` and
/// `DECLARE_RESTRICTED_HOOK(android_rvh_<x>`, as (normal, restricted).
pub fn declared_hooks(text: &str) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut vh = BTreeSet::new();
    let mut rvh = BTreeSet::new();
    for (macro_name, prefix, out) in [
        ("DECLARE_HOOK", "android_vh_", &mut vh),
        ("DECLARE_RESTRICTED_HOOK", "android_rvh_", &mut rvh),
    ] {
        let mut from = 0;
        while let Some(found) = text[from..].find(macro_name) {
            let start = from + found;
            from = start + macro_name.len();
            let preceded = text[..start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
            let Some(rest) = text[from..].trim_start().strip_prefix('(') else {
                continue;
            };
            let Some(rest) = rest.trim_start().strip_prefix(prefix) else {
                continue;
            };
            let len = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            if !preceded && len > 0 {
                out.insert(rest[..len].to_string());
            }
        }
    }
    (vh, rvh)
}

/// The lines a patch adds (`+` lines, without the `+++` header), joined.
pub fn added_lines(patch: &str) -> String {
    patch
        .lines()
        .filter(|line| line.starts_with('+') && !line.starts_with("+++"))
        .map(|line| &line[1..])
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declarations_are_found_with_spacing_and_line_breaks() {
        let (vh, rvh) = declared_hooks(
            "DECLARE_HOOK(android_vh_one,\n\tTP_PROTO(int x));\n\
             DECLARE_RESTRICTED_HOOK( android_rvh_two, TP_PROTO(void), TP_ARGS(), 1);\n\
             MY_DECLARE_HOOK(android_vh_not);\nDECLARE_HOOK(other_name);\n",
        );
        assert_eq!(vh.into_iter().collect::<Vec<_>>(), ["one"]);
        assert_eq!(rvh.into_iter().collect::<Vec<_>>(), ["two"]);
        assert_eq!(
            added_lines("+++ b/x.h\n+DECLARE_HOOK(android_vh_a,\n-old\n ctx\n"),
            "DECLARE_HOOK(android_vh_a,"
        );
    }
}
