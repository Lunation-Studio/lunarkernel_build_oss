// SPDX-License-Identifier: Apache-2.0
//! The kCFI baseline of the generated glue of a feature
//! (`abi/expected-glue.kcfi`): the entry and indirect-call hashes of the
//! functions lunar generates for its glue objects, checked against what the
//! runtime provider's plugin read of the objects the build compiled
//! ([`super::export_gate`]).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use lunar_plugin_api::inspect::{GlueFunction, GlueOwner};

const GLUE_BASELINE: &str = "abi/expected-glue.kcfi";

#[derive(Default)]
pub(super) struct GeneratedGlue {
    expected: BTreeMap<String, BTreeMap<String, (u32, Option<u32>)>>,
    entries: BTreeMap<String, u32>,
    targets: Vec<(String, String, u32)>,
}

impl GeneratedGlue {
    pub(super) fn new(source: &Path) -> Result<Self> {
        let path = source.join(GLUE_BASELINE);
        Self::parse(&fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?)
    }

    fn parse(text: &str) -> Result<Self> {
        fn hash(text: &str) -> Result<u32> {
            ensure!(text.len() == 8, "expected eight hex digits for a kCFI hash");
            Ok(u32::from_str_radix(text, 16)?)
        }

        let mut result = Self::default();
        for line in text
            .lines()
            .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
        {
            let fields: Vec<_> = line.split_whitespace().collect();
            let [owner, name, entry, indirect @ ..] = fields.as_slice() else {
                bail!("invalid kCFI baseline row {line:?}");
            };
            ensure!(indirect.len() <= 1, "invalid kCFI baseline row {line:?}");
            let hashes = (
                hash(entry)?,
                indirect.first().map(|call| hash(call)).transpose()?,
            );
            ensure!(
                result
                    .expected
                    .entry((*owner).into())
                    .or_default()
                    .insert((*name).into(), hashes)
                    .is_none(),
                "duplicate kCFI baseline entry {owner}/{name}"
            );
        }
        Ok(result)
    }

    /// Checks the kCFI readings `read` of the glue object `owner`, whose glue generates
    /// `functions`, makes the indirect calls `indirect` and names the native functions
    /// `native`: the plugin read exactly those functions and calls.
    pub(super) fn check(
        &mut self,
        owner: &str,
        read: &GlueOwner,
        functions: &BTreeSet<String>,
        indirect: &BTreeMap<String, Vec<String>>,
        native: &BTreeSet<String>,
    ) -> Result<()> {
        let names: BTreeSet<String> = functions.union(native).cloned().collect();
        ensure!(
            read.names.iter().eq(&names),
            "{owner}: the glue kCFI readings are of {:?}, but the glue's functions are {names:?}",
            read.names
        );
        let calls: BTreeMap<String, Vec<String>> = read
            .indirect
            .iter()
            .map(|call| (call.name.clone(), call.targets.clone()))
            .collect();
        ensure!(
            calls.len() == read.indirect.len() && calls == *indirect,
            "{owner}: the glue kCFI readings have the indirect calls {calls:?}, but the glue's are {indirect:?}"
        );
        if let Some(function) = read.functions.iter().find(|f| !names.contains(&f.name)) {
            bail!(
                "{owner}: the glue kCFI readings have {}, which is not a function of the glue",
                function.name
            );
        }
        let branches = read
            .branches
            .iter()
            .map(|branch| (branch.section.clone(), branch.offset))
            .collect();
        self.check_functions(owner, &names, indirect, &read.functions, &branches)
    }

    fn check_functions(
        &mut self,
        owner: &str,
        names: &BTreeSet<String>,
        indirect: &BTreeMap<String, Vec<String>>,
        functions: &[GlueFunction],
        branches: &BTreeSet<(String, u64)>,
    ) -> Result<()> {
        let expected = self.expected.remove(owner).unwrap_or_default();
        ensure!(
            expected.keys().eq(names) && functions.len() == names.len(),
            "{owner}: generated kCFI entry coverage differs from baseline"
        );
        let mut seen = BTreeSet::new();
        let mut covered = BTreeSet::new();
        for function in functions {
            let name = &function.name;
            ensure!(
                seen.insert(name),
                "{owner}: duplicate generated function {name}"
            );
            let (expected_prefix, expected_call) = expected[name];
            ensure!(
                function.prefix_hash == Some(expected_prefix),
                "{owner}/{name}: kCFI entry mismatch: expected {expected_prefix:08x}, got {:?}",
                function.prefix_hash
            );
            self.entries.insert(name.clone(), expected_prefix);
            match (indirect.get(name), expected_call, function.calls.as_slice()) {
                (Some(targets), Some(hash), [call]) if call.hash == hash => {
                    let Some(at) = function.offset.checked_add(call.offset) else {
                        bail!(
                            "{owner}/{name}: the kCFI readings have a call offset past the end of the address space"
                        );
                    };
                    covered.insert((function.section.clone(), at));
                    for target in targets {
                        self.targets.push((name.clone(), target.clone(), hash));
                    }
                }
                (None, None, []) => {}
                _ => bail!(
                    "{owner}/{name}: kCFI indirect-call mismatch: expected {expected_call:?}, got {:?}",
                    function.calls
                ),
            }
        }
        check_branch_coverage(branches, &covered)
    }

    pub(super) fn finish(self) -> Result<()> {
        ensure!(
            self.expected.is_empty(),
            "unused generated kCFI baseline owners: {:?}",
            self.expected.keys()
        );
        for (caller, target, hash) in self.targets {
            ensure!(
                self.entries.get(&target) == Some(&hash),
                "{caller}: kCFI target {target} does not accept checked type {hash:08x}"
            );
        }
        Ok(())
    }
}

/// Checks that the checked indirect branches `expected` are those that
/// the records `covered`.
fn check_branch_coverage(
    expected: &BTreeSet<(String, u64)>,
    covered: &BTreeSet<(String, u64)>,
) -> Result<()> {
    if expected != covered {
        bail!(
            "indirect branch coverage differs: uncovered {:?}, unexpected {:?}",
            expected.difference(covered).collect::<Vec<_>>(),
            covered.difference(expected).collect::<Vec<_>>()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lunar_plugin_api::inspect::{Branch, CheckedCall, IndirectCall};

    /// A function at offset 4 of `.text` behind the kCFI type word `hash`, with one
    /// checked indirect call of `call` 24 bytes in when there is one.
    fn function(name: &str, hash: u32, call: Option<u32>) -> GlueFunction {
        GlueFunction {
            name: name.to_string(),
            section: ".text".to_string(),
            offset: 4,
            prefix_hash: Some(hash),
            calls: call
                .map(|hash| CheckedCall { offset: 24, hash })
                .into_iter()
                .collect(),
        }
    }

    /// What the plugin read of the glue of `owner`: the functions `functions` of the
    /// names `names`, the indirect calls `indirect` and the branch of each call.
    fn readings(
        owner: &str,
        names: &[&str],
        indirect: &[(&str, &[&str])],
        functions: Vec<GlueFunction>,
    ) -> GlueOwner {
        GlueOwner {
            owner: owner.to_string(),
            names: names.iter().map(|n| n.to_string()).collect(),
            indirect: indirect
                .iter()
                .map(|(name, targets)| IndirectCall {
                    name: name.to_string(),
                    targets: targets.iter().map(|t| t.to_string()).collect(),
                })
                .collect(),
            branches: functions
                .iter()
                .flat_map(|f| {
                    f.calls.iter().map(|call| Branch {
                        section: f.section.clone(),
                        offset: f.offset + call.offset,
                    })
                })
                .collect(),
            functions,
        }
    }

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn generated_glue_checks_actual_entry_call_and_target_hashes() {
        let callback = readings(
            "callback",
            &["event"],
            &[],
            vec![function("event", 7, None)],
        );
        for (prefix, call, target, expected) in [
            (7, 7, "event", None),
            (8, 7, "event", Some("entry mismatch")),
            (7, 8, "event", Some("indirect-call mismatch")),
            (7, 7, "absent", Some("target absent")),
        ] {
            let text =
                format!("caller dispatch {prefix:08x} {call:08x}\ncallback event 00000007\n");
            let mut gate = GeneratedGlue::parse(&text).unwrap();
            let caller = readings(
                "caller",
                &["dispatch"],
                &[("dispatch", &[target])],
                vec![function("dispatch", 7, Some(7))],
            );
            let result = gate
                .check(
                    "caller",
                    &caller,
                    &set(&["dispatch"]),
                    &BTreeMap::from([("dispatch".into(), vec![target.into()])]),
                    &BTreeSet::new(),
                )
                .and_then(|()| {
                    gate.check(
                        "callback",
                        &callback,
                        &set(&["event"]),
                        &BTreeMap::new(),
                        &BTreeSet::new(),
                    )
                })
                .and_then(|()| gate.finish());
            match expected {
                None => result.unwrap(),
                Some(message) => assert!(result.unwrap_err().to_string().contains(message)),
            }
        }
        // A branch the readings do not cover fails.
        let mut gate = GeneratedGlue::parse("callback event 00000007\n").unwrap();
        let mut stray = callback.clone();
        stray.branches.push(Branch {
            section: ".text".to_string(),
            offset: 8,
        });
        let error = gate
            .check(
                "callback",
                &stray,
                &set(&["event"]),
                &BTreeMap::new(),
                &BTreeSet::new(),
            )
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("indirect branch coverage differs"),
            "{error}"
        );
    }

    #[test]
    fn generated_glue_checks_native_prefix_in_the_rust_leaf() {
        for (functions, hash, expected) in [
            (vec!["wrapper", "native"], 7, None),
            (vec!["wrapper", "native"], 8, Some("entry mismatch")),
            // The Rust object does not define the native function.
            (vec!["wrapper"], 7, Some("entry coverage")),
        ] {
            let mut gate = GeneratedGlue::parse(&format!(
                "owner wrapper 00000007\nowner native {hash:08x}\n"
            ))
            .unwrap();
            let read = readings(
                "owner",
                &["native", "wrapper"],
                &[],
                functions
                    .iter()
                    .map(|name| function(name, 7, None))
                    .collect(),
            );
            let result = gate
                .check(
                    "owner",
                    &read,
                    &set(&["wrapper"]),
                    &BTreeMap::new(),
                    &set(&["native"]),
                )
                .and_then(|()| gate.finish());
            match expected {
                None => result.unwrap(),
                Some(expected) => assert!(result.unwrap_err().to_string().contains(expected)),
            }
        }
    }

    #[test]
    fn the_readings_are_of_the_functions_and_calls_of_the_glue() {
        let baseline = "owner dispatch 00000007 00000007\nowner event 00000007\n";
        let good = || {
            readings(
                "owner",
                &["dispatch", "event"],
                &[("dispatch", &["event"])],
                vec![function("dispatch", 7, Some(7)), function("event", 7, None)],
            )
        };
        let check = |read: &GlueOwner| {
            let mut gate = GeneratedGlue::parse(baseline).unwrap();
            gate.check(
                "owner",
                read,
                &set(&["dispatch", "event"]),
                &BTreeMap::from([("dispatch".into(), vec!["event".into()])]),
                &BTreeSet::new(),
            )
            .and_then(|()| gate.finish())
        };
        check(&good()).unwrap();
        let mut fewer = good();
        fewer.names.pop();
        let mut more = good();
        more.names.push("extra".to_string());
        let mut retargeted = good();
        retargeted.indirect[0].targets = vec!["other".to_string()];
        let mut uncalled = good();
        uncalled.indirect.clear();
        let mut twice = good();
        twice.indirect.push(twice.indirect[0].clone());
        let mut stranger = good();
        stranger.functions[1].name = "stranger".to_string();
        let mut far = good();
        far.functions[0].offset = u64::MAX;
        for (read, expected) in [
            (fewer, "the glue kCFI readings are of [\"dispatch\"]"),
            (more, "the glue kCFI readings are of"),
            (retargeted, "the glue kCFI readings have the indirect calls"),
            (
                uncalled,
                "the glue kCFI readings have the indirect calls {}",
            ),
            (twice, "the glue kCFI readings have the indirect calls"),
            (
                stranger,
                "the glue kCFI readings have stranger, which is not a function of the glue",
            ),
            (
                far,
                "owner/dispatch: the kCFI readings have a call offset past the end of the address space",
            ),
        ] {
            let error = check(&read).unwrap_err().to_string();
            assert!(error.contains(expected), "{expected}: {error}");
        }
    }
}
