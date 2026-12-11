// SPDX-License-Identifier: Apache-2.0
//! The capabilities shared by the build tool and vendor manifests.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::build::feature::PlannedFeature;
use crate::build::problem::codes;
use crate::infra::error::ConfigError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    BuildInfo,
    RustRuntime,
    TaskVendorArea,
}

impl Capability {
    pub const ALL: [Self; 3] = [Self::BuildInfo, Self::RustRuntime, Self::TaskVendorArea];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::BuildInfo => "build_info",
            Self::RustRuntime => "rust_runtime",
            Self::TaskVendorArea => "task_vendor_area",
        }
    }

    /// The provider must support builtin mode and be selected builtin:
    /// a module cannot change what happens before it loads.
    pub fn requires_builtin(self) -> bool {
        matches!(self, Self::TaskVendorArea)
    }

    /// Whether `build.json` records the selected provider. The task vendor
    /// area provider only answers a configuration check
    /// (`E-BOOT-TASK-AREA`); nothing after the build reads it.
    pub fn recorded(self) -> bool {
        self != Self::TaskVendorArea
    }
}

/// Only selected providers are recorded. Protocol negotiation happens before
/// this record is consumed by the pipeline; QEMU needs only the identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderRecord {
    #[serde(rename = "provider")]
    pub id: String,
}

pub type Providers = BTreeMap<Capability, ProviderRecord>;

/// A plan with Rust objects needs a selected Rust runtime provider. What
/// the provider declares is checked with the index
/// ([`crate::build::rust_runtime::of`]); an older vendor that still
/// declares `rust_markers` gets a message that says what replaced it.
/// Rust is detected from declared `object` entries only: a feature that
/// compiles Rust through its own `[[subdir]]` Kbuild or a patch is not seen
/// unless it also selects a provider.
pub fn check_rust_runtime(
    planned: &[PlannedFeature],
    providers: &Providers,
) -> Result<(), ConfigError> {
    let has_rust = planned.iter().any(|feature| {
        feature
            .spec
            .v2
            .build
            .object
            .iter()
            .any(|object| object.get_ref().is_rust())
    });
    if let Some(old) = planned
        .iter()
        .find(|feature| feature.spec.v2.manifest.provides.rust_markers.is_some())
    {
        return Err(ConfigError::new(format!(
            "{} {}: {}",
            codes::E_PROV,
            old.spec.name,
            crate::build::rust_runtime::RUST_MARKERS_GONE
        )));
    }
    if has_rust && !providers.contains_key(&Capability::RustRuntime) {
        return Err(ConfigError::new(format!(
            "{} no selected feature provides rust_runtime for Rust objects",
            codes::E_PROV
        )));
    }
    Ok(())
}

/// The longest fixed fragment is also useful for collecting relevant boot
/// messages. Manifests reject templates without a non-whitespace fragment.
pub fn log_fragment(template: &str) -> &str {
    template
        .split("{name}")
        .max_by_key(|part| part.len())
        .unwrap_or_default()
}

/// Match one non-whitespace module word, treating '-' and '_' alike.
pub fn log_matches(template: &str, name: &str, line: &str) -> bool {
    let Some((prefix, suffix)) = template.split_once("{name}") else {
        return false;
    };
    line.match_indices(prefix).any(|(start, _)| {
        if prefix.is_empty()
            && line[..start]
                .chars()
                .next_back()
                .is_some_and(|c| !c.is_whitespace())
        {
            return false;
        }
        let rest = &line[start + prefix.len()..];
        if rest.chars().next().is_none_or(char::is_whitespace) {
            return false;
        }
        if suffix.is_empty() {
            return rest
                .split_whitespace()
                .next()
                .is_some_and(|word| word.replace('-', "_") == name.replace('-', "_"));
        }
        rest.match_indices(suffix).any(|(end, _)| {
            let word = &rest[..end];
            !word.is_empty()
                && !word.chars().any(char::is_whitespace)
                && word.replace('-', "_") == name.replace('-', "_")
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_templates_match_one_module_word_and_normalize_separators() {
        for template in [
            "denied {name} permanently",
            "{name} denied",
            "denied {name}",
            "deny({name})",
        ] {
            let line = format!("[ 1.0] {}", template.replace("{name}", "test-module"));
            assert!(log_matches(template, "test_module", &line), "{template}");
            assert!(!log_matches(template, "other_module", &line), "{template}");
            let longer = template.replace("{name}", "another_test-module");
            assert!(!log_matches(template, "test_module", &longer), "{template}");
        }
        assert!(!log_matches(
            "denied {name} permanently",
            "test_module",
            "denied test_module extra permanently"
        ));
        assert_eq!(log_fragment("denied {name} permanently"), " permanently");
        assert_eq!(log_fragment("{name} denied"), " denied");
    }
}
