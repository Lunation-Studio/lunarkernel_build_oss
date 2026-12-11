// SPDX-License-Identifier: Apache-2.0
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::Problems;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Toolchains {
    #[serde(default)]
    pub component: BTreeMap<String, Component>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Component {
    pub repo: String,
    #[serde(default = "default_subdir")]
    pub subdir: String,
}

fn default_subdir() -> String {
    ".".to_string()
}

impl Toolchains {
    pub(crate) fn validate(&self, p: &mut Problems) {
        if self.component.is_empty() {
            p.push("no [component.*] entries");
        }
        for (name, component) in &self.component {
            if let Some(reason) = super::project::https_problem(&component.repo) {
                p.push(format!(
                    "component.{name}.repo {:?} {reason}",
                    component.repo
                ));
            }
            if component.subdir.trim().is_empty() || component.subdir.starts_with('/') {
                p.push(format!("component.{name}.subdir must be a relative path"));
            }
        }
    }
}
