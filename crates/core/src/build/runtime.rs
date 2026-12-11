// SPDX-License-Identifier: Apache-2.0
//! Runtime assertions persisted with a build, independent of its vendor tree.

use serde::{Deserialize, Serialize};

use crate::build::feature::PlannedFeature;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Selector {
    Version,
    Source,
    Flavor,
    Kmi,
    ModulesNotLoaded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Exists,
    Absent,
    Equals,
    Expect,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exists => "exists",
            Self::Absent => "absent",
            Self::Equals => "equals",
            Self::Expect => "expect",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeCheck {
    pub feature: String,
    pub kind: Kind,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selector: Option<Selector>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<String>,
}

impl RuntimeCheck {
    pub fn name(&self) -> String {
        format!("test.{}.{}.{}", self.feature, self.kind.as_str(), self.path)
    }

    pub fn valid(&self) -> bool {
        match self.kind {
            Kind::Exists | Kind::Absent => self.value.is_none() && self.selector.is_none(),
            Kind::Equals => self.value.is_some() && self.selector.is_none(),
            Kind::Expect => self.value.is_none() && self.selector.is_some(),
        }
    }
}

pub fn resolve(planned: &[PlannedFeature]) -> Vec<RuntimeCheck> {
    let mut checks = Vec::new();
    for feature in planned {
        let v2 = &feature.spec.v2;
        let test = &v2.manifest.test;
        let mut add = |kind, path: &String, value, selector| {
            checks.push(RuntimeCheck {
                feature: feature.spec.name.clone(),
                kind,
                path: path.clone(),
                value,
                selector,
                skip_reason: test.skip_reason.clone().filter(|s| !s.trim().is_empty()),
            });
        };
        for path in &test.exists {
            add(Kind::Exists, path, None, None);
        }
        for path in &test.absent {
            add(Kind::Absent, path, None, None);
        }
        for (path, value) in &test.equals {
            add(Kind::Equals, path, Some(value.clone()), None);
        }
        for (path, selector) in &test.expect {
            add(Kind::Expect, path, None, Some(*selector));
        }
    }
    checks
}
