// SPDX-License-Identifier: Apache-2.0
//! The KMI values a vendor approves for its own features: the `pin` entries of
//! its `allow/` (`crc-pin`, `c-data-export`, `by-value-aggregate`).
//!
//! A build reads them once from the staged vendor view and hands each
//! feature's to the export gate (CRC pins, C data exports) and the signature
//! gate (by-value structs). An entry names one feature; it never applies to
//! another feature, of the same vendor or not.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use anyhow::{Result, bail};

use crate::allow::{self, CDataPin, Entry, PinItems, ProviderScope};
use crate::build::facts::FeatureFacts;
use crate::build::problem::{Problem, codes};
use crate::source::version::Date;

/// The pin entries of one feature.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FeaturePins {
    /// Native export -> the CRC it keeps.
    pub crc: BTreeMap<String, String>,
    /// C data export -> its source, size and CRC.
    pub c_data: BTreeMap<String, CDataPin>,
    /// Struct tag -> its size, for by-value use in a direct call.
    pub aggregates: BTreeMap<String, u64>,
}

impl FeaturePins {
    pub fn is_empty(&self) -> bool {
        self.crc.is_empty() && self.c_data.is_empty() && self.aggregates.is_empty()
    }
}

/// The pin entries of every feature, by feature ID.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pins {
    by_feature: BTreeMap<String, FeaturePins>,
}

static NONE: LazyLock<FeaturePins> = LazyLock::new(FeaturePins::default);

impl Pins {
    /// The pins of the valid `entries` (as [`allow::vendor_entries`] returns
    /// them: each vendor naming only its own features, without repeats).
    pub fn from_entries(entries: &[Entry]) -> Self {
        let mut by_feature: BTreeMap<String, FeaturePins> = BTreeMap::new();
        for entry in entries {
            let Some(items) = &entry.pins else {
                continue;
            };
            let pins = by_feature.entry(entry.scope.clone()).or_default();
            match items {
                PinItems::Crc(m) => pins.crc.extend(m.clone()),
                PinItems::CData(m) => pins.c_data.extend(m.clone()),
                PinItems::Size(m) => pins.aggregates.extend(m.clone()),
            }
        }
        Self { by_feature }
    }

    /// Reads the pins of the vendors of each repository of the staged view
    /// `view` ([`allow::staged_entries`]), where
    /// `provider` is what the build knows of the Rust runtime's provider. Any
    /// invalid entry of any vendor fails: a pin the build cannot read must not
    /// silently drop out. An expired entry pins nothing.
    pub fn read_staged(
        view: &crate::build::staged::StagedView,
        provider: ProviderScope<'_>,
        today: Date,
    ) -> Result<Self> {
        let (entries, problems) = allow::staged_entries(view, provider, today)?;
        let invalid: Vec<String> = problems
            .iter()
            .filter(|p| p.is_error())
            .map(ToString::to_string)
            .collect();
        if !invalid.is_empty() {
            bail!(
                "the allow/ entries of the vendors are invalid; the build applies none of them:\n{}",
                invalid.join("\n")
            );
        }
        Ok(Self::from_entries(&allow::in_force(entries, today)))
    }

    /// The pins of feature `id`; none when its vendor approves none.
    pub fn feature(&self, id: &str) -> &FeaturePins {
        self.by_feature.get(id).unwrap_or(&NONE)
    }
}

/// `W-ALLOW-UNUSED` for each name of the pin entry `entry` that the feature in
/// `dir` no longer uses: a CRC pin that no native function export declares with
/// `#[crc_pin]`, a C data export with a C source that the export golden does not list,
/// one with a Rust source that no `lunar::export_var!` entry declares with `crc_pin`, a
/// by-value struct that no file of the feature names. A CRC pin that names a
/// `lunar::export_var!` entry is `E-KMI`: such an entry is approved by a `c-data-export`
/// item. Whether the values agree is the build's to check, against the compiled objects.
/// `facts` are the source facts of the feature; without them no CRC pin and no Rust data
/// export is reported. Facts of which a kind was not read judge none of them either: the
/// entry gets one problem that says why.
pub fn entry_problems(entry: &Entry, dir: &Path, facts: Option<&FeatureFacts>) -> Vec<Problem> {
    let Some(items) = &entry.pins else {
        return Vec::new();
    };
    let declared = || {
        facts
            .map(|facts| crate::kmi::export_gate::declared_crc_pins(dir, facts))
            .transpose()
            .map(Option::flatten)
    };
    let unused: Vec<&str> = match items {
        PinItems::Crc(names) => match declared() {
            Ok(Some(declared)) => {
                let vars: Vec<Problem> = names
                    .keys()
                    .filter(|name| declared.vars.contains_key(*name))
                    .map(|name| {
                        entry.problem(
                            codes::E_KMI,
                            format!(
                                "{}: {name} is a lunar::export_var! entry; crc-pin approves function exports, a pinned export_var! entry needs a c-data-export item {{ crc, size, source }} whose source is the Rust file that declares it",
                                entry.label()
                            ),
                        )
                    })
                    .collect();
                if !vars.is_empty() {
                    return vars;
                }
                names
                    .keys()
                    .filter(|name| !declared.functions.contains_key(*name))
                    .map(String::as_str)
                    .collect()
            }
            Ok(None) => Vec::new(),
            Err(err) => return vec![unjudged(entry, &err)],
        },
        PinItems::CData(names) => {
            let golden = goldens(dir);
            let vars = if names.values().any(|data| data.source.ends_with(".rs")) {
                match declared() {
                    Ok(declared) => declared.map(|declared| declared.vars),
                    Err(err) => return vec![unjudged(entry, &err)],
                }
            } else {
                None
            };
            names
                .iter()
                .filter(|(name, data)| {
                    if data.source.ends_with(".rs") {
                        // Unjudged without the declarations.
                        vars.as_ref()
                            .is_some_and(|vars| vars.get(*name).is_none_or(|pin| pin.is_empty()))
                    } else {
                        !golden
                            .lines()
                            .any(|line| line.split('\t').nth(1) == Some(name.as_str()))
                    }
                })
                .map(|(name, _)| name.as_str())
                .collect()
        }
        PinItems::Size(names) => {
            let mut text = String::new();
            read_texts(dir, &mut text);
            names
                .keys()
                .filter(|name| !names_word(&text, name))
                .map(String::as_str)
                .collect()
        }
    };
    unused
        .into_iter()
        .map(|name| {
            entry.problem(
                codes::W_ALLOW_UNUSED,
                format!(
                    "{}: the feature no longer uses {name}; remove it from the entry",
                    entry.label()
                ),
            )
        })
        .collect()
}

/// The problem of the entry `entry` whose use lunar cannot judge, for the reason `err`.
fn unjudged(entry: &Entry, err: &anyhow::Error) -> Problem {
    entry.problem(
        crate::infra::error::explicit_code(err).unwrap_or(codes::E_RUST),
        format!(
            "{}: lunar cannot tell whether it is used: {err:#}",
            entry.label()
        ),
    )
}

/// The text of the feature's export goldens (`abi/expected-exports*.symvers`).
/// Symbolic links are not followed, neither `abi/` nor a golden.
fn goldens(dir: &Path) -> String {
    let abi = dir.join(crate::build::feature::ABI_DIR);
    if !fs::symlink_metadata(&abi).is_ok_and(|meta| meta.is_dir()) {
        return String::new();
    }
    let Ok(read) = fs::read_dir(&abi) else {
        return String::new();
    };
    let mut names: Vec<_> = read
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("expected-exports") && n.ends_with(".symvers"))
        })
        .collect();
    names.sort();
    names
        .iter()
        .filter_map(|p| fs::read_to_string(p).ok())
        .collect()
}

/// Appends the text of every UTF-8 file below `dir` to `out`. Symbolic
/// links are not followed, as in the source scans.
fn read_texts(dir: &Path, out: &mut String) {
    let Ok(read) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = read.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(fs::DirEntry::path);
    for entry in entries {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            read_texts(&path, out);
        } else if !kind.is_file() {
            continue;
        } else if let Ok(text) = fs::read_to_string(&path) {
            out.push_str(&text);
            out.push('\n');
        }
    }
}

/// Whether `text` holds `word` as a whole C identifier.
fn names_word(text: &str, word: &str) -> bool {
    let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    text.match_indices(word).any(|(at, _)| {
        let before = text.as_bytes()[..at].last().copied();
        let after = text.as_bytes().get(at + word.len()).copied();
        !before.is_some_and(ident) && !after.is_some_and(ident)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn today() -> Date {
        "2026-12-04".parse().unwrap()
    }

    fn root(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("lunar-pins-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("allow")).unwrap();
        dir
    }

    fn entry(check: &str, scope: &str, items: &str) -> String {
        format!(
            "[[pin]]\ncheck = \"{check}\"\nscope = \"{scope}\"\nreason = \"r\"\nexpires = \"never\"\npermanent_reason = \"p\"\nreviewed = \"2026-11-21\"\nitems = {{ {items} }}\n"
        )
    }

    /// lunar's repository alone, staged in `dir`.
    fn lunar(dir: &std::path::Path) -> crate::build::staged::StagedView {
        crate::build::staged::StagedView::single(
            dir,
            vec![allow::VendorAllow {
                id: "lunar".into(),
                dir: String::new(),
            }],
        )
    }

    #[test]
    fn a_build_reads_the_staged_pins_and_fails_on_a_broken_entry() {
        let dir = root("staged");
        fs::write(
            dir.join("allow/kmi.toml"),
            [
                entry("crc-pin", "core/a", "f = \"0x00000001\""),
                entry("by-value-aggregate", "core/a", "s = 32"),
                entry("crc-pin", "core/b", "g = \"0x00000002\""),
            ]
            .join("\n"),
        )
        .unwrap();
        let pins =
            Pins::read_staged(&lunar(&dir), ProviderScope::Is("rust/lunar"), today()).unwrap();
        assert_eq!(pins.feature("core/a").crc["f"], "0x00000001");
        assert_eq!(pins.feature("core/a").aggregates["s"], 32);
        assert!(!pins.feature("core/a").crc.contains_key("g"));
        assert_eq!(pins.feature("core/b").crc.len(), 1);
        // Each feature has its own pins: neither a nested feature nor an extension point
        // contributor reaches those of the feature it sits below or contributes to.
        assert!(pins.feature("core/a/x").is_empty());
        assert!(pins.feature("core").is_empty());
        // An expired entry pins nothing; a permanent one and one that has not
        // expired do.
        fs::write(
            dir.join("allow/kmi.toml"),
            [
                entry("crc-pin", "core/a", "f = \"0x00000001\"").replace(
                    "expires = \"never\"\npermanent_reason = \"p\"\nreviewed = \"2026-11-21\"\n",
                    "expires = \"2026-12-03\"\n",
                ),
                entry("crc-pin", "core/b", "g = \"0x00000002\"").replace(
                    "expires = \"never\"\npermanent_reason = \"p\"\nreviewed = \"2026-11-21\"\n",
                    "expires = \"2026-12-04\"\n",
                ),
                entry("by-value-aggregate", "core/a", "s = 32"),
            ]
            .join("\n"),
        )
        .unwrap();
        let pins =
            Pins::read_staged(&lunar(&dir), ProviderScope::Is("rust/lunar"), today()).unwrap();
        assert!(pins.feature("core/a").crc.is_empty());
        assert_eq!(pins.feature("core/a").aggregates["s"], 32);
        assert_eq!(pins.feature("core/b").crc["g"], "0x00000002");
        // A broken pin is not dropped quietly: the build stops.
        fs::write(
            dir.join("allow/kmi.toml"),
            entry("crc-pin", "core/a", "f = \"0X00000001\""),
        )
        .unwrap();
        let error = format!(
            "{:#}",
            Pins::read_staged(&lunar(&dir), ProviderScope::Is("rust/lunar"), today()).unwrap_err()
        );
        assert!(error.contains("E-ALLOW-SCHEMA"), "{error}");
        // So is an entry of any other check that is broken.
        fs::write(
            dir.join("allow/unsafe.toml"),
            "[[budget]]\ncheck = \"unsafe\"\nscope = \"core/a\"\nreason = \"r\"\nexpires = \"never\"\n",
        )
        .unwrap();
        fs::remove_file(dir.join("allow/kmi.toml")).unwrap();
        assert!(Pins::read_staged(&lunar(&dir), ProviderScope::Is("rust/lunar"), today()).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn names_the_feature_no_longer_uses_are_reported() {
        let dir = root("unused");
        let feature = dir.join("core/a");
        fs::create_dir_all(feature.join("abi")).unwrap();
        fs::write(
            feature.join("main.rs"),
            "#[lunar::export(crc_pin = \"0x00000001\")]\nfn f() -> i32 { 0 }\n\
             #[lunar::export]\nfn g() -> i32 { 0 }\n\
             lunar::export_var! {\n    V: i32 { symbol: v, gpl: true, crc_pin: \"0x00000006\" },\n    \
             W: i32 { symbol: w, gpl: true },\n}\n\
             // struct demo_load is passed by value.\n",
        )
        .unwrap();
        fs::write(
            feature.join("abi/expected-exports.symvers"),
            "0x00000003\td\t-\tEXPORT_SYMBOL_GPL\t\n",
        )
        .unwrap();
        let text = [
            entry("crc-pin", "core/a", "f = \"0x00000001\", g = \"0x00000002\", h = \"0x00000004\""),
            entry(
                "c-data-export",
                "core/a",
                "d = { source = \"d.c\", size = 4, crc = \"0x00000003\" }, e = { source = \"e.c\", size = 4, crc = \"0x00000005\" }, \
                 v = { source = \"main.rs\", size = 4, crc = \"0x00000006\" }, w = { source = \"main.rs\", size = 4, crc = \"0x00000007\" }, \
                 x = { source = \"main.rs\", size = 4, crc = \"0x00000008\" }",
            ),
            entry("by-value-aggregate", "core/a", "demo_load = 32, demo = 8"),
        ]
        .join("\n");
        let (entries, problems) = allow::parse(
            &text,
            "allow/kmi.toml",
            Some("lunar"),
            ProviderScope::Is("rust/lunar"),
            today(),
        );
        assert!(problems.is_empty(), "{problems:?}");
        let facts = crate::build::facts::recorded::of_dir(&feature);
        let unused: Vec<String> = entries
            .iter()
            .flat_map(|e| entry_problems(e, &feature, Some(&facts)))
            .map(|p| {
                assert_eq!(p.code, codes::W_ALLOW_UNUSED);
                p.message
            })
            .collect();
        // g is exported without #[crc_pin], h not at all; e is not in the golden; the
        // export_var! entry w has no crc_pin, x is none; `demo` only occurs inside
        // `demo_load`.
        assert_eq!(unused.len(), 6, "{unused:?}");
        for name in [
            "uses g;",
            "uses h;",
            "uses e;",
            "uses w;",
            "uses x;",
            "uses demo;",
        ] {
            assert!(unused.iter().any(|m| m.contains(name)), "{name} {unused:?}");
        }
        // Without the facts of its sources no CRC pin is judged unused.
        let unjudged = entries
            .iter()
            .flat_map(|e| entry_problems(e, &feature, None))
            .filter(|p| p.message.contains("uses g;") || p.message.contains("uses h;"))
            .count();
        assert_eq!(unjudged, 0);
        // Nor any C data export with a Rust source.
        let unjudged = entries
            .iter()
            .flat_map(|e| entry_problems(e, &feature, None))
            .filter(|p| p.message.contains("uses w;") || p.message.contains("uses x;"))
            .count();
        assert_eq!(unjudged, 0);
        // A crc-pin item that names an export_var! entry is an error that points to
        // c-data-export, not an unused name.
        let (pinned, problems) = allow::parse(
            &entry(
                "crc-pin",
                "core/a",
                "f = \"0x00000001\", v = \"0x00000006\"",
            ),
            "allow/kmi.toml",
            Some("lunar"),
            ProviderScope::Is("rust/lunar"),
            today(),
        );
        assert!(problems.is_empty(), "{problems:?}");
        let found = entry_problems(&pinned[0], &feature, Some(&facts));
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].code, codes::E_KMI);
        assert!(
            found[0]
                .message
                .contains("v is a lunar::export_var! entry; crc-pin approves function exports, a pinned export_var! entry needs a c-data-export item"),
            "{found:?}"
        );

        // A golden outside the feature, through a link to the file or to
        // `abi/`, does not count.
        let outside = dir.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(
            outside.join("expected-exports.symvers"),
            "0x00000005\te\t-\tEXPORT_SYMBOL_GPL\t\n",
        )
        .unwrap();
        let uses_e = || {
            entries
                .iter()
                .flat_map(|e| entry_problems(e, &feature, Some(&facts)))
                .any(|p| p.message.contains("uses e;"))
        };
        std::os::unix::fs::symlink(
            outside.join("expected-exports.symvers"),
            feature.join("abi/expected-exports-linked.symvers"),
        )
        .unwrap();
        assert!(uses_e());
        fs::remove_dir_all(feature.join("abi")).unwrap();
        std::os::unix::fs::symlink(&outside, feature.join("abi")).unwrap();
        assert!(uses_e());
        fs::remove_dir_all(&dir).unwrap();
    }
}
