// SPDX-License-Identifier: Apache-2.0
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;

pub const LOAD_FILE: &str = "modules.load";
pub const DEP_FILE: &str = "modules.dep";
pub const SOFTDEP_FILE: &str = "modules.softdep";
pub const BLOCKLIST_FILE: &str = "modules.blocklist";
/// In vendor_dlkm: system_dlkm modules that Qualcomm's system_dlkm_modprobe.sh skips.
pub const SYSTEM_BLOCKLIST_FILE: &str = "system_dlkm.modules.blocklist";
pub const MODULE_SUFFIX: &str = ".ko";

pub fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

pub fn module_name(path_or_name: &str) -> String {
    let name = file_name(path_or_name.trim());
    name.strip_suffix(MODULE_SUFFIX)
        .unwrap_or(name)
        .replace('-', "_")
}

fn content_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
}

pub fn parse_load(text: &str) -> Vec<String> {
    content_lines(text)
        .map(|line| file_name(line).to_string())
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Dependencies {
    entries: BTreeMap<String, Vec<String>>,
}

impl Dependencies {
    pub fn parse(text: &str) -> Self {
        let mut entries = BTreeMap::new();
        for line in content_lines(text) {
            let Some((module, deps)) = line.split_once(':') else {
                continue;
            };
            entries.insert(
                file_name(module.trim()).to_string(),
                deps.split_whitespace()
                    .map(|dep| file_name(dep).to_string())
                    .collect(),
            );
        }
        Self { entries }
    }

    pub fn get(&self, file: &str) -> Option<&[String]> {
        self.entries.get(file_name(file)).map(Vec::as_slice)
    }

    pub fn references(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().flat_map(|(module, deps)| {
            std::iter::once(module.as_str()).chain(deps.iter().map(String::as_str))
        })
    }

    pub fn modules(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn closure(&self, file: &str) -> Vec<String> {
        let mut order = Vec::new();
        let mut seen = BTreeSet::new();
        self.visit(file_name(file), &mut seen, &mut order);
        order
    }

    fn visit(&self, file: &str, seen: &mut BTreeSet<String>, order: &mut Vec<String>) {
        if !seen.insert(file.to_string()) {
            return;
        }
        for dep in self.entries.get(file).into_iter().flatten().rev() {
            self.visit(dep, seen, order);
        }
        order.push(file.to_string());
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SoftDep {
    pub module: String,
    pub pre: Vec<String>,
    pub post: Vec<String>,
}

pub fn parse_softdep(text: &str) -> Vec<SoftDep> {
    content_lines(text)
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            if words.next()? != "softdep" {
                return None;
            }
            let module = module_name(words.next()?);
            let mut pre = Vec::new();
            let mut post = Vec::new();
            let mut target = None;
            for word in words {
                match word {
                    "pre:" => target = Some(&mut pre),
                    "post:" => target = Some(&mut post),
                    other => {
                        if let Some(list) = target.as_deref_mut() {
                            list.push(module_name(other));
                        }
                    }
                }
            }
            Some(SoftDep { module, pre, post })
        })
        .collect()
}

pub fn parse_blocklist(text: &str) -> Vec<String> {
    content_lines(text)
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            (words.next()? == "blocklist")
                .then(|| words.next().map(module_name))
                .flatten()
        })
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ModuleLists {
    pub load: Vec<String>,
    pub dependencies: Dependencies,
    pub softdeps: Vec<SoftDep>,
    pub blocklist: Vec<String>,
    pub system_blocklist: Vec<String>,
}

impl ModuleLists {
    pub fn read(dir: &Path) -> Result<Self> {
        let read = |name: &str| -> Result<String> {
            let path = dir.join(name);
            match fs::read(&path) {
                Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
                Err(err) => Err(err).with_context(|| format!("cannot read {}", path.display())),
            }
        };
        Ok(Self {
            load: parse_load(&read(LOAD_FILE)?),
            dependencies: Dependencies::parse(&read(DEP_FILE)?),
            softdeps: parse_softdep(&read(SOFTDEP_FILE)?),
            blocklist: parse_blocklist(&read(BLOCKLIST_FILE)?),
            system_blocklist: parse_blocklist(&read(SYSTEM_BLOCKLIST_FILE)?),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_list_keeps_order_and_strips_directories() {
        let text =
            "# comment\n\nfirst.ko\nkernel/net/second.ko\n  /vendor/lib/modules/third-x.ko  \n";
        assert_eq!(parse_load(text), ["first.ko", "second.ko", "third-x.ko"]);
        assert_eq!(module_name("kernel/a/b-c.ko"), "b_c");
        assert_eq!(module_name("plain"), "plain");
    }

    #[test]
    fn dependencies_match_by_file_name() {
        let text = "\
/lib/modules/a.ko: /system/lib/modules/b.ko c.ko
kernel/net/b.ko: /vendor/lib/modules/c.ko
/vendor/lib/modules/c.ko:
broken line without a colon
";
        let deps = Dependencies::parse(text);
        assert_eq!(deps.len(), 3);
        assert_eq!(deps.get("a.ko").unwrap(), ["b.ko", "c.ko"]);
        assert_eq!(deps.get("/anywhere/b.ko").unwrap(), ["c.ko"]);
        assert!(deps.get("c.ko").unwrap().is_empty());
        assert!(deps.get("missing.ko").is_none());
        assert_eq!(deps.modules().collect::<Vec<_>>(), ["a.ko", "b.ko", "c.ko"]);
        assert_eq!(deps.closure("a.ko"), ["c.ko", "b.ko", "a.ko"]);
        let referenced: BTreeSet<&str> = deps.references().collect();
        assert_eq!(referenced, BTreeSet::from(["a.ko", "b.ko", "c.ko"]));
    }

    #[test]
    fn dependency_cycles_terminate() {
        let deps = Dependencies::parse("a.ko: b.ko\nb.ko: a.ko\n");
        assert_eq!(deps.closure("a.ko"), ["b.ko", "a.ko"]);
    }

    #[test]
    fn softdeps_and_blocklist() {
        let text = "\
# Soft dependencies
softdep mpam_policy mpam_policy pre: mpam_arch
softdep a-b pre: x y post: z
softdep lonely
not-softdep c pre: d
";
        let softdeps = parse_softdep(text);
        assert_eq!(softdeps.len(), 3);
        assert_eq!(
            softdeps[0],
            SoftDep {
                module: "mpam_policy".into(),
                pre: vec!["mpam_arch".into()],
                post: vec![],
            }
        );
        assert_eq!(softdeps[1].module, "a_b");
        assert_eq!(softdeps[1].pre, ["x", "y"]);
        assert_eq!(softdeps[1].post, ["z"]);
        assert!(softdeps[2].pre.is_empty());
        assert_eq!(
            parse_blocklist("# c\nblocklist 8250_of\nblocklist foo-bar\nother x\nblocklist\n"),
            ["8250_of", "foo_bar"]
        );
    }
}
