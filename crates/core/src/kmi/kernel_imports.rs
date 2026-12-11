// SPDX-License-Identifier: Apache-2.0
//! Which Rust code names the kernel crate: the rules, and what lunar keeps of them. The Rust
//! runtime's plugin reads the sources and reports the paths ([`super::scan`] judges them); the
//! token helpers here serve the derivers.
//!
//! Features reach the kernel through the lunar crate only, so that a new kernel version changes
//! lunar and not every feature. The rules, with the entries of the vendor's `allow/`
//! ([`crate::allow`]) where a rule takes any:
//!
//! - Kernel paths in features (`E-RUST`): every path that starts at the `kernel` crate counts,
//!   one per leaf of a use tree, and so does `extern crate kernel`. There is no budget and no
//!   allow entry: a feature names the lunar interface, and an interface lunar does not wrap yet
//!   is added to lunar first. The lunar crate itself builds on the kernel crate and may name it.
//! - Raw bindings outside `ffi/` ([`RAW_OUTSIDE_FFI`] budget): paths that name `lunar::raw` or
//!   `lunar::bindings` belong in an FFI boundary (an `ffi/` directory that holds a `mod.rs`);
//!   elsewhere they count against the budget, which only goes down. There are no allow entries
//!   for this rule.
//! - Unstable lunar interfaces: the features that name `lunar::unstable` are listed in the build
//!   notes. Nothing fails.
//! - Kernel paths in lunar's own interface ([`LUNAR_KERNEL_API`] allow): every kernel path in the
//!   signature of an unrestricted `pub` item of the lunar crate needs an entry. A re-export of a
//!   kernel type that is the same on every supported branch is permanent; a kernel type that
//!   leaks into a lunar signature is dated until lunar replaces it.
//! - C types from Rust's own `core::ffi` (`W-CORE-FFI`, in features and in the lunar crate): the
//!   kernel's C types differ from them (`c_long` is `isize` in the kernel and `i64` in `core::ffi`),
//!   so code names them through `lunar::ffi` or the lunar prelude (`crate::ffi` inside lunar). A
//!   lint with no entries and no budget; feature bindgen writes its C types through `lunar::ffi`
//!   too.
//!
//! An item covers its own path and the paths below it: `kernel::sync::Arc` covers
//! `kernel::sync::Arc::new`. A glob (`kernel::time::*`) is the path of its module.

use std::path::Path;

use super::unsafe_source::boundaries;
use crate::allow::{Entry, LUNAR_KERNEL_API, RAW_OUTSIDE_FFI};
use crate::build::problem::{Problem, codes};
use crate::build::rust_runtime::Runtime;

/// The crate that features may not name.
const KERNEL: &str = "kernel";

/// Whether `item` covers `path`: the path itself or a path below it.
pub fn covers(item: &str, path: &str) -> bool {
    path == item
        || path
            .strip_prefix(item)
            .is_some_and(|rest| rest.starts_with("::"))
}

pub(super) fn is_ident(token: &str) -> bool {
    let mut chars = token.chars();
    chars.next().is_some_and(|c| c.is_alphabetic() || c == '_')
        && chars.all(|c| c.is_alphanumeric() || c == '_')
}

/// The problems of what entry `entry` of one of these checks names for the feature in `dir`,
/// beyond its format: budgets that list files that do not exist (`W-ALLOW-UNUSED`), budgets
/// that say nothing, items that are not kernel paths and entries for the wrong crate
/// (`E-ALLOW-SCHEMA`). `runtime` is the Rust runtime. Allow entries that match nothing are
/// reported by [`super::scan::Scanned::api_in_use`].
pub fn entry_problems(entry: &Entry, dir: &Path, runtime: Option<&Runtime>) -> Vec<Problem> {
    let mut problems = Vec::new();
    let mut problem = |code, message: String| {
        problems.push(entry.problem(code, message));
    };
    let label = entry.label();
    // The crate of the provider, when the entry is the provider's.
    let own = runtime
        .filter(|runtime| runtime.is_provider(&entry.scope))
        .map(Runtime::crate_name);
    match (entry.check.as_str(), own) {
        (RAW_OUTSIDE_FFI, Some(krate)) => problem(
            codes::E_ALLOW_SCHEMA,
            format!(
                "{label}: {} is the {krate} crate, which builds on the kernel crate and its bindings; its interface is checked by {LUNAR_KERNEL_API} entries",
                entry.scope
            ),
        ),
        (RAW_OUTSIDE_FFI, None) => {
            let found = boundaries(dir)
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
            for (key, value) in &entry.items {
                if !key.ends_with(".rs") {
                    problem(
                        codes::E_ALLOW_SCHEMA,
                        format!("{label}: items key {key} is not a Rust source (.rs)"),
                    );
                } else if !dir.join(key).is_file() {
                    problem(
                        codes::W_ALLOW_UNUSED,
                        format!(
                            "{label}: items key {key} matches no file of the feature; remove it"
                        ),
                    );
                } else if *value == 0 {
                    problem(
                        codes::E_ALLOW_SCHEMA,
                        format!(
                            "{label}: {key} = 0 is the budget of every file that is not listed; remove it"
                        ),
                    );
                } else if let Some(boundary) = found.dir_of(key) {
                    problem(
                        codes::E_ALLOW_SCHEMA,
                        format!(
                            "{label}: {key} is in the FFI boundary {boundary}/, where raw bindings belong; remove it"
                        ),
                    );
                }
            }
        }
        (LUNAR_KERNEL_API, _) => {
            let item = entry.item.as_deref().unwrap_or_default();
            let path = item.split("::").collect::<Vec<_>>();
            if path.len() < 2 || path.first() != Some(&KERNEL) || !path.iter().all(|s| is_ident(s))
            {
                problem(
                    codes::E_ALLOW_SCHEMA,
                    format!(
                        "{label}: item {item:?} must be a path into the kernel crate, such as kernel::sync::Arc"
                    ),
                );
            }
        }
        _ => {}
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn covers_takes_the_item_and_what_is_below_it() {
        assert!(covers("kernel::sync::Arc", "kernel::sync::Arc"));
        assert!(covers("kernel::sync::Arc", "kernel::sync::Arc::new"));
        assert!(!covers("kernel::sync::Arc", "kernel::sync::ArcBorrow"));
        assert!(!covers("kernel::sync::Arc", "kernel::sync"));
    }
}
