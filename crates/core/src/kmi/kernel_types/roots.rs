// SPDX-License-Identifier: Apache-2.0
//! The names the Rust sources of a feature use that the derivation of its bindgen names
//! and kernel types still reads in core: the plugin of the Rust runtime reads the roots
//! themselves from the sources.

/// What the Rust sources of a feature take from the bindgen output.
pub(crate) use lunar_plugin_api::scan::OutputUses;

/// The type of the enum constants `name` may be one of: the lowercase identifier before
/// its first `_` and capital letter (`cpq_layout` of `cpq_layout_CPQ_X`).
pub(crate) fn constant_prefix(name: &str) -> Option<&str> {
    let upper = name.bytes().position(|b| b.is_ascii_uppercase())?;
    let prefix = name[..upper].strip_suffix('_')?;
    let valid = prefix
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_lowercase())
        && !prefix.ends_with('_')
        && !prefix.contains("__")
        && prefix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    valid.then_some(prefix)
}
