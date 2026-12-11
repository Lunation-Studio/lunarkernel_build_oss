// SPDX-License-Identifier: Apache-2.0
//! Which modules of a module set a phone loads, and in which order, from
//! the module file names and the lists of each partition alone: the model
//! of Qualcomm's `vendor_modprobe.sh` and `system_dlkm_modprobe.sh` that
//! `lunar verify static` simulates the loads on and that the build preflight
//! takes the loading stock modules from.
//!
//! - `vendor_boot`: its `modules.load` loads first (first-stage init).
//! - `system_dlkm`: loads by dependency when the `vendor_dlkm` `modules.dep`
//!   lists a module that only `system_dlkm` has (a `system_dlkm` module then
//!   loads only when a vendor module depends on it), else by list (its
//!   `modules.load` minus the names in `vendor_dlkm`'s
//!   `system_dlkm.modules.blocklist`, before the vendor list).
//! - `vendor_dlkm`: its `modules.load` minus the names in its
//!   `modules.blocklist`.
//!
//! Each module loads after its softdep `pre` modules and its `modules.dep`
//! dependencies (matched by file name across partitions, the module's own
//! partition first; the dependencies listed by the partition of the load
//! list being worked through come first), then its softdep `post` modules.
//! A module whose name already loaded is skipped (shadowed).

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::device::modules::{self, ModuleLists};
use crate::device::verify::{
    FIRST_STAGE_PARTITION, GKI_PARTITION, SECOND_STAGE_PARTITION, SystemDlkmLoad,
};

/// A partition of a module set as the model sees it.
#[derive(Debug, Clone)]
pub struct Partition<'a> {
    pub name: &'a str,
    /// The module file names, in the order the slots count them.
    pub files: Vec<&'a str>,
    pub lists: &'a ModuleLists,
}

/// A module: the index of its partition and of its file there.
pub type Slot = (usize, usize);

/// The load lists of one boot, before any module loads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StagePlan {
    /// The first-stage list.
    pub first: Vec<Slot>,
    /// The second-stage lists, each entry with the partition whose
    /// `modules.dep` gives its dependencies first.
    pub second: Vec<(Slot, Option<usize>)>,
    /// The entries a blocklist filtered out.
    pub filtered: BTreeSet<Slot>,
}

/// The load model of a module set.
pub struct Model<'a> {
    parts: Vec<Partition<'a>>,
    by_file: BTreeMap<&'a str, Vec<Slot>>,
    by_name: BTreeMap<String, Vec<Slot>>,
    softdeps: BTreeMap<String, (Vec<String>, Vec<String>)>,
}

impl<'a> Model<'a> {
    /// `parts` in the order of [`verify::PARTITIONS`](crate::device::verify::PARTITIONS):
    /// a file that more than one partition has resolves to the first
    /// one when its own partition does not have it.
    pub fn new(parts: Vec<Partition<'a>>) -> Self {
        let mut by_file: BTreeMap<&str, Vec<Slot>> = BTreeMap::new();
        let mut by_name: BTreeMap<String, Vec<Slot>> = BTreeMap::new();
        let mut softdeps: BTreeMap<String, (Vec<String>, Vec<String>)> = BTreeMap::new();
        for (p, part) in parts.iter().enumerate() {
            for (f, file) in part.files.iter().enumerate() {
                by_file.entry(file).or_default().push((p, f));
                by_name
                    .entry(modules::module_name(file))
                    .or_default()
                    .push((p, f));
            }
            for soft in &part.lists.softdeps {
                let entry = softdeps.entry(soft.module.clone()).or_default();
                for pre in &soft.pre {
                    if !entry.0.contains(pre) {
                        entry.0.push(pre.clone());
                    }
                }
                for post in &soft.post {
                    if !entry.1.contains(post) {
                        entry.1.push(post.clone());
                    }
                }
            }
        }
        Self {
            parts,
            by_file,
            by_name,
            softdeps,
        }
    }

    pub fn parts(&self) -> &[Partition<'a>] {
        &self.parts
    }

    pub fn file(&self, slot: Slot) -> &'a str {
        self.parts[slot.0].files[slot.1]
    }

    /// The softdep `pre` and `post` modules by module name, merged over the
    /// partitions.
    pub fn softdeps(&self) -> &BTreeMap<String, (Vec<String>, Vec<String>)> {
        &self.softdeps
    }

    pub fn partition_index(&self, name: &str) -> Option<usize> {
        self.parts.iter().position(|p| p.name == name)
    }

    /// The module that `file` (a name or a path) names: the one in
    /// partition `prefer` when it has the file, else the first.
    pub fn resolve_file(&self, file: &str, prefer: usize) -> Option<Slot> {
        let candidates = self.by_file.get(modules::file_name(file))?;
        candidates
            .iter()
            .find(|slot| slot.0 == prefer)
            .or(candidates.first())
            .copied()
    }

    /// How `system_dlkm` loads: by dependency when the `vendor_dlkm`
    /// `modules.dep` names a module that only `system_dlkm` has.
    pub fn system_load(&self) -> SystemDlkmLoad {
        let Some(vendor) = self
            .partition_index(SECOND_STAGE_PARTITION)
            .map(|index| &self.parts[index])
        else {
            return SystemDlkmLoad::List;
        };
        let only_system = |file: &str| {
            self.by_file.get(file).is_some_and(|found| {
                found
                    .iter()
                    .all(|slot| self.parts[slot.0].name == GKI_PARTITION)
            })
        };
        if vendor.lists.dependencies.references().any(only_system) {
            SystemDlkmLoad::Dependencies
        } else {
            SystemDlkmLoad::List
        }
    }

    pub fn stage_plan(&self, system_load: SystemDlkmLoad) -> StagePlan {
        let resolve = |index: Option<usize>| -> Vec<Slot> {
            let Some(index) = index else {
                return Vec::new();
            };
            self.parts[index]
                .lists
                .load
                .iter()
                .filter_map(|entry| self.resolve_file(entry, index))
                .collect()
        };
        let first = resolve(self.partition_index(FIRST_STAGE_PARTITION));
        let vendor_index = self.partition_index(SECOND_STAGE_PARTITION);
        let vendor_lists = vendor_index.map(|index| self.parts[index].lists);
        // shortcut: matches module names, while the scripts run grep -w over the whole
        // modules.load line; revisit if a blocklist entry ever names a directory.
        let blocked_by = |list: Option<&Vec<String>>, slot: Slot| {
            let name = modules::module_name(self.file(slot));
            list.is_some_and(|names| names.contains(&name))
        };
        let mut second = Vec::new();
        let mut filtered = BTreeSet::new();
        if system_load == SystemDlkmLoad::List {
            let system_blocklist = vendor_lists.map(|lists| &lists.system_blocklist);
            for slot in resolve(self.partition_index(GKI_PARTITION)) {
                if blocked_by(system_blocklist, slot) {
                    filtered.insert(slot);
                } else {
                    second.push((slot, None));
                }
            }
        }
        let blocklist = vendor_lists.map(|lists| &lists.blocklist);
        for slot in resolve(vendor_index) {
            if blocked_by(blocklist, slot) {
                filtered.insert(slot);
            } else {
                second.push((slot, vendor_index));
            }
        }
        StagePlan {
            first,
            second,
            filtered,
        }
    }

    /// The `modules.dep` entry of a module: from partition `context` first,
    /// then from its own partition. `None` when neither lists it.
    pub fn dependencies(&self, slot: Slot, context: Option<usize>) -> Option<&'a [String]> {
        let file = self.file(slot);
        context
            .into_iter()
            .chain([slot.0])
            .find_map(|index| self.parts[index].lists.dependencies.get(file))
    }

    /// The modules that load, in load order; a shadowed copy is left out.
    /// A module that `modules.dep` does not list loads without
    /// dependencies (`lunar verify static` reads them from the module then).
    pub fn loads(&self) -> Vec<Slot> {
        let plan = self.stage_plan(self.system_load());
        let mut walk = Walk {
            model: self,
            context: self.partition_index(FIRST_STAGE_PARTITION),
            done: BTreeSet::new(),
            in_progress: BTreeSet::new(),
            names: BTreeSet::new(),
            deferred: VecDeque::new(),
            out: Vec::new(),
        };
        for slot in plan.first {
            walk.load(slot);
        }
        for (slot, context) in plan.second {
            walk.context = context;
            walk.load(slot);
        }
        walk.out
    }
}

struct Walk<'m, 'a> {
    model: &'m Model<'a>,
    context: Option<usize>,
    done: BTreeSet<Slot>,
    in_progress: BTreeSet<Slot>,
    names: BTreeSet<String>,
    deferred: VecDeque<Slot>,
    out: Vec<Slot>,
}

impl Walk<'_, '_> {
    fn first_named(&self, name: &str) -> Option<Slot> {
        self.model
            .by_name
            .get(name)
            .and_then(|found| found.first())
            .copied()
    }

    fn load(&mut self, slot: Slot) {
        if self.done.contains(&slot) || !self.in_progress.insert(slot) {
            return;
        }
        let name = modules::module_name(self.model.file(slot));
        let softdep = self.model.softdeps.get(&name).cloned();
        for pre in softdep.iter().flat_map(|(pre, _)| pre) {
            if let Some(found) = self.first_named(pre) {
                self.load(found);
            }
        }
        let deps = self.model.dependencies(slot, self.context).unwrap_or(&[]);
        for dep in deps.iter().rev() {
            if let Some(found) = self.model.resolve_file(dep, slot.0)
                && found != slot
            {
                self.load(found);
            }
        }
        self.done.insert(slot);
        if self.names.insert(name) {
            self.out.push(slot);
        }
        self.in_progress.remove(&slot);
        let mut deferring = false;
        for post in softdep.iter().flat_map(|(_, post)| post) {
            if let Some(found) = self.first_named(post) {
                deferring |= self.in_progress.contains(&found);
                if deferring {
                    self.deferred.push_back(found);
                } else {
                    self.load(found);
                }
            }
        }
        if self.in_progress.is_empty() {
            while let Some(found) = self.deferred.pop_front() {
                self.load(found);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::modules::{Dependencies, parse_blocklist, parse_load, parse_softdep};

    fn lists(entries: &[(&str, &str)]) -> ModuleLists {
        let mut lists = ModuleLists::default();
        for (kind, text) in entries {
            match *kind {
                "load" => lists.load = parse_load(text),
                "dep" => lists.dependencies = Dependencies::parse(text),
                "softdep" => lists.softdeps = parse_softdep(text),
                "blocklist" => lists.blocklist = parse_blocklist(text),
                "system_blocklist" => lists.system_blocklist = parse_blocklist(text),
                other => panic!("{other}"),
            }
        }
        lists
    }

    fn loaded(model: &Model) -> Vec<String> {
        model
            .loads()
            .into_iter()
            .map(|slot| format!("{}/{}", model.parts()[slot.0].name, model.file(slot)))
            .collect()
    }

    #[test]
    fn system_modules_load_by_dependency_when_the_vendor_list_names_them() {
        let boot = lists(&[("load", "early.ko\n")]);
        let vendor = lists(&[
            ("load", "consumer.ko\nskipped.ko\n"),
            ("dep", "consumer.ko: zram.ko\nskipped.ko:\n"),
            ("blocklist", "blocklist skipped\n"),
        ]);
        let system = lists(&[("load", "zram.ko\nlonely.ko\n")]);
        let model = Model::new(vec![
            Partition {
                name: "vendor_boot",
                files: vec!["early.ko"],
                lists: &boot,
            },
            Partition {
                name: "vendor_dlkm",
                files: vec!["consumer.ko", "skipped.ko"],
                lists: &vendor,
            },
            Partition {
                name: "system_dlkm",
                files: vec!["lonely.ko", "zram.ko"],
                lists: &system,
            },
        ]);
        assert_eq!(model.system_load(), SystemDlkmLoad::Dependencies);
        assert_eq!(
            loaded(&model),
            [
                "vendor_boot/early.ko",
                "system_dlkm/zram.ko",
                "vendor_dlkm/consumer.ko"
            ]
        );
    }

    #[test]
    fn system_modules_load_by_list_minus_the_vendor_system_blocklist() {
        let vendor = lists(&[
            ("load", "a.ko\n"),
            ("dep", "a.ko:\n"),
            ("softdep", "softdep a pre: helper\n"),
            ("system_blocklist", "blocklist dropped\n"),
            ("blocklist", "blocklist kept\n"),
        ]);
        let system = lists(&[("load", "kept.ko\ndropped.ko\n")]);
        let model = Model::new(vec![
            Partition {
                name: "vendor_dlkm",
                files: vec!["a.ko", "helper.ko"],
                lists: &vendor,
            },
            Partition {
                name: "system_dlkm",
                files: vec!["dropped.ko", "kept.ko"],
                lists: &system,
            },
        ]);
        assert_eq!(model.system_load(), SystemDlkmLoad::List);
        // The vendor blocklist filters the vendor list only.
        assert_eq!(
            loaded(&model),
            [
                "system_dlkm/kept.ko",
                "vendor_dlkm/helper.ko",
                "vendor_dlkm/a.ko"
            ]
        );
    }

    #[test]
    fn a_name_that_loaded_once_is_shadowed() {
        let vendor = lists(&[("load", "dup.ko\n")]);
        let system = lists(&[("load", "dup.ko\n")]);
        let model = Model::new(vec![
            Partition {
                name: "vendor_dlkm",
                files: vec!["dup.ko"],
                lists: &vendor,
            },
            Partition {
                name: "system_dlkm",
                files: vec!["dup.ko"],
                lists: &system,
            },
        ]);
        assert_eq!(loaded(&model), ["system_dlkm/dup.ko"]);
    }
}
