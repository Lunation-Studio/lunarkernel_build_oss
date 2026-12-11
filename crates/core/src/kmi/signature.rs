// SPDX-License-Identifier: Apache-2.0
//! The struct sizes lunar approves by value in a direct C/Rust call. The
//! runtime provider's plugin reads the DWARF text of the objects and
//! reports each aggregate a pair passes by value
//! ([`lunar_plugin_api::inspect::ByValueUse`]); lunar judges them against
//! these sizes and the feature's `by-value-aggregate` entries
//! ([`crate::build::inspect::signature`]).

use std::collections::BTreeMap;

/// Kernel structs that lunar accepts by value in a direct call, with their size on
/// arm64; a vendor approves its own in `allow/` (`by-value-aggregate`).
const BUILTIN_AGGREGATES: &[(&str, u64)] = &[("cpumask", 8)];

/// The size of the built-in by-value struct `name`, if it is one.
pub fn builtin_aggregate(name: &str) -> Option<u64> {
    BUILTIN_AGGREGATES
        .iter()
        .find(|(tag, _)| *tag == name)
        .map(|&(_, bytes)| bytes)
}

/// Struct tag -> the size in bytes at which a direct call may pass it by value.
pub type Aggregates = BTreeMap<String, u64>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_listed_kernel_structs_are_built_in() {
        assert_eq!(builtin_aggregate("cpumask"), Some(8));
        assert_eq!(builtin_aggregate("task_struct"), None);
    }
}
