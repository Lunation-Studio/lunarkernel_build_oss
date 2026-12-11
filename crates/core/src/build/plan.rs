// SPDX-License-Identifier: Apache-2.0
//! `lunar build --plan`: what a build of a profile would use and do, without
//! fetching kernel sources, toolchains or externals and without compiling.
//! The profile is resolved exactly as `lunar profile show --resolved` (and
//! the build) resolve it, so plan-time errors are the build's errors.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use serde::Serialize;

use crate::build::feature::{self, PlannedFeature};
use crate::build::index::VendorIndex;
use crate::build::preflight::{self, Preflight};
use crate::build::release::{self, ChannelRecord, ReleaseChoice, Target};
use crate::build::show::{self, ResolvedProfile, ShownDevice};
use crate::build::vendor::{RepoRecord, VendorInput, VendorRecord};
use crate::build::vendor_manifest::Visibility;
use crate::build::{Until, build_commit, device_group_dirs, levels};
use crate::config::{FeatureMode, LUNAR_VENDOR, Profile, Project, Source};
use crate::infra::home::Home;
use crate::infra::remote::Fetcher;
use crate::source;
use crate::source::system_toolchain::Origin;
use crate::source::version::{self, Date, ProductVersion, UnameRequest};

pub const PLAN_SCHEMA_VERSION: u32 = 1;

/// The steps of `lunar build`, in the order a build runs them. The names
/// are part of the command line interface (`docs/en/spec/commands.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Step {
    /// Index the vendor source, merge the device layers, plan the features.
    Resolve,
    /// Download or reuse the source's locked toolchains.
    Toolchain,
    /// Fetch AnyKernel3 for the package.
    Ak3,
    /// Fetch the kernel source at the profile's tag.
    FetchSource,
    /// Build the stock kernel as the KMI baseline, when LUNAR_HOME has none
    /// for the tag and toolchain.
    Baseline,
    /// Export the features into the kernel tree and apply the patches.
    PrepareTree,
    /// Write the config fragments and run `make olddefconfig` with the checks.
    Configure,
    /// Build the Image and modules.
    Compile,
    /// Build the members of the device's module groups that lunar builds,
    /// after the first Image pass (their externals are fetched before).
    ModuleGroups,
    /// Sign and compress the members with the build's key.
    Sign,
    /// Run the embed plugins on the signed members and write the tables and
    /// blobs into the consuming feature.
    Embed,
    /// Build the Image again with the embedded members.
    BuildPass2,
    /// Compare the KMI with the baseline.
    KmiCheck,
    /// Write the AnyKernel3 zip.
    Package,
    /// Boot the new Image in QEMU.
    QemuBoot,
}

impl Step {
    /// The last step a build with `--until` runs.
    pub fn last_for(until: Until) -> Step {
        match until {
            Until::Configure => Step::Configure,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PlannedStep {
    pub step: Step,
    /// Why the step may not run, for a step that depends on the state of
    /// LUNAR_HOME.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
}

/// The options of a build that change its plan.
#[derive(Debug, Clone, Default)]
pub struct PlanOptions {
    pub until: Option<Until>,
    /// `--version`: the uname format of product versions, no channel.
    pub version: Option<ProductVersion>,
    /// `--channel`; the default channel when `None`.
    pub channel: Option<String>,
    /// `--day-number`: `{n}` as given, without reading the release tags.
    pub day_number: Option<u32>,
    /// The QEMU boot check would run (boot_after_build and no --no-qemu).
    pub qemu: bool,
    /// `--toolchain`: a system toolchain is refused for external targets,
    /// as in the build.
    pub toolchain: Origin,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlannedVendor {
    pub id: String,
    /// The vendor's directory relative to the root of its repository; `""`
    /// for the vendor at the root.
    pub dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member_of: Option<String>,
    pub namespace: String,
    pub visibility: Option<Visibility>,
    /// The repository and commit (or working tree) the features come from;
    /// a member shares its parent's.
    pub source: VendorRecord,
    /// The number of selected features of this vendor.
    pub features: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanFeature {
    pub id: String,
    pub vendor: String,
    /// The lunar.toml entry ID of the repository the feature comes from;
    /// none for lunar's repository.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    pub mode: FeatureMode,
    /// The layer and file of the first reason of `selected_by`.
    pub layer: String,
    pub file: String,
    /// Every reason the feature is in the plan, as `profile show` gives them.
    pub selected_by: Vec<crate::build::show::Selection>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanPatch {
    /// `feature:<id>` or `profile`.
    pub origin: String,
    pub vendor: Option<String>,
    /// The patch, relative to its vendor or to the project.
    pub path: String,
    /// The kernel files the patch touches.
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PatchOverlap {
    pub file: String,
    /// The patch origins that touch the file, in apply order.
    pub origins: Vec<String>,
    pub vendors: Vec<String>,
}

/// The output of `lunar build --plan`.
#[derive(Debug, Clone, Serialize)]
pub struct BuildPlan {
    pub schema_version: u32,
    pub profile: String,
    pub source: String,
    pub branch: String,
    pub device: Option<ShownDevice>,
    pub vendors: Vec<PlannedVendor>,
    /// In build order.
    pub features: Vec<PlanFeature>,
    /// In apply order.
    pub patches: Vec<PlanPatch>,
    /// Kernel files that two or more patches touch. Two features that are
    /// not ordered after one another are also an `E-PATCH-OVERLAP` finding
    /// of the preflight (a warning by default).
    pub patch_overlaps: Vec<PatchOverlap>,
    pub module_groups: Vec<String>,
    /// The embed plugins a build runs, by name: the embed plugin of every
    /// vendor that owns a selected builtin feature with `generated`.
    pub embed_hooks: Vec<String>,
    /// The release channel; `None` with `--version`.
    pub channel: Option<ChannelRecord>,
    /// `uname -r` after the kernel version.
    pub uname_suffix: String,
    /// The unsafe keys the profile turns on, with their suffix, effects,
    /// installer banner and plugin. Left out when none is on.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unsafe_keys: Vec<crate::plugin::keys::UnsafeKey>,
    pub steps: Vec<PlannedStep>,
    /// The preflight's warnings, notes and the checks it did not run (a
    /// preflight error fails the plan, as it fails the build).
    pub preflight: Preflight,
    pub warnings: Vec<String>,
    /// The findings of the resolution and the preflight that the
    /// adjustments hid (code → count).
    pub suppressed: BTreeMap<String, usize>,
}

/// Plans a build of profile `name`.
pub fn plan(
    project: &Project,
    home: &Home,
    fetcher: &dyn Fetcher,
    name: &str,
    input: &VendorInput,
    options: &PlanOptions,
) -> Result<BuildPlan> {
    let choice = match options.version {
        Some(version) => ReleaseChoice::Version(version),
        None => ReleaseChoice::Channel {
            name: options.channel.as_deref(),
            day_number: options.day_number,
        },
    };
    let target = Target::resolve(&project.config.release, choice, name)?;
    release::check_tool(&target, &crate::tool::current())?;
    release::check_toolchain(&target, options.toolchain)?;
    let channel = target.channel();
    let mut built: Option<(Profile, Source)> = None;
    let mut patches = Vec::new();
    let mut groups = Vec::new();
    let mut vendors: Vec<PlannedVendor> = Vec::new();
    let mut branch = String::new();
    let mut ak3 = false;
    let mut checked = None;
    let mut embed_hooks = Vec::new();
    let resolved = show::resolve_with(project, home, name, input, &mut |inspect| {
        if let Some(resolved) = inspect.resolved {
            release::check_external(&target, &resolved.private, &inspect.profile.name)?;
        }
        built = Some((inspect.profile.clone(), inspect.source.clone()));
        branch = inspect.source.kmi.branch.clone();
        ak3 = inspect.profile.ak3().is_some();
        groups = device_group_dirs(inspect.device);
        if let Some(resolved) = inspect.resolved {
            let index = inspect.index.expect("an index for resolved features");
            patches = plan_patches(
                index,
                &feature::collect_patches(
                    &resolved.planned,
                    &resolved.view,
                    inspect.source,
                    &inspect.profile.patches,
                    &project.root,
                )?,
            )?;
            vendors = plan_vendors(index, &resolved.planned, &resolved.records);
        }
        if let Some(resolved) = inspect.resolved {
            embed_hooks = resolved.embed_hooks.clone();
        }
        checked = Some(preflight::check(project, home, inspect)?);
        Ok(())
    })?;
    preflight::resolution_errors(&resolved.warnings, name)?;
    let preflight = checked.unwrap_or_default().into_result(name)?;
    let (built_profile, built_source) =
        built.expect("resolve_with inspects every profile it resolves");
    let today = Date::today_utc();
    let commit = build_commit(home, &project.root);
    let rendered = match channel {
        Some(channel) => Some(release::render(&release::RenderInput {
            project_release: &project.config.release,
            home,
            fetcher,
            profile: &built_profile,
            source: &built_source,
            channel,
            date: today,
            commit: commit.as_deref(),
            day_number: options.day_number,
        })?),
        None => None,
    };
    let requested_tag = (built_profile.tag != "latest").then_some(built_profile.tag.as_str());
    let tree = source::load_tree(home, &built_source.id, requested_tag)?;
    let uname = version::compute_uname(&UnameRequest {
        profile: &built_profile,
        source: &built_source,
        name: built_profile.release_name(&project.config.release),
        version: options.version.unwrap_or(ProductVersion::Nightly(today)),
        kernel_version: None,
        build_sha: commit.as_deref(),
        tree_generation: tree.as_ref().and_then(|t| t.kmi_generation),
        channel: rendered.as_ref().map(|r| r.text.as_str()),
    })
    .map_err(|err| version::hint_missing_sha(err, version::BUILD_SHA_HINT))?;
    let unsafe_keys = built_profile.checked_keys()?.unsafe_keys.clone();
    let ResolvedProfile {
        profile,
        source,
        device,
        features,
        mut warnings,
        mut suppressed,
        ..
    } = resolved;
    warnings.extend(preflight.report_lines());
    levels::add_suppressed(&mut suppressed, &preflight.suppressed);
    Ok(BuildPlan {
        channel: channel
            .zip(rendered.as_ref())
            .map(|(c, r)| ChannelRecord::new(c, r)),
        uname_suffix: uname.suffix,
        unsafe_keys,
        schema_version: PLAN_SCHEMA_VERSION,
        patch_overlaps: overlaps(&patches),
        steps: steps(options, !groups.is_empty(), ak3),
        features: features
            .into_iter()
            .map(|f| PlanFeature {
                id: f.id,
                vendor: f.vendor,
                repository: f.repository,
                mode: f.mode,
                layer: f.origin.layer,
                file: f.origin.file,
                selected_by: f.selected_by,
            })
            .collect(),
        profile,
        source,
        branch,
        device,
        vendors,
        patches,
        module_groups: groups,
        embed_hooks,
        preflight,
        warnings,
        suppressed,
    })
}

/// The steps a build with `options` runs.
pub fn steps(options: &PlanOptions, module_groups: bool, ak3: bool) -> Vec<PlannedStep> {
    let last = options.until.map(Step::last_for);
    let mut out = Vec::new();
    let mut push = |step: Step, condition: Option<&str>| {
        if last.is_none_or(|last| step <= last) {
            out.push(PlannedStep {
                step,
                condition: condition.map(str::to_string),
            });
        }
    };
    let full = options.until.is_none();
    push(Step::Resolve, None);
    push(Step::Toolchain, None);
    if ak3 && full {
        push(Step::Ak3, None);
    }
    push(Step::FetchSource, None);
    if full {
        push(
            Step::Baseline,
            Some("when LUNAR_HOME has no KMI baseline for the tag and toolchain"),
        );
    }
    push(Step::PrepareTree, None);
    push(Step::Configure, None);
    push(Step::Compile, None);
    if module_groups {
        push(Step::ModuleGroups, None);
        push(Step::Sign, None);
        push(Step::Embed, None);
        push(Step::BuildPass2, None);
    }
    push(Step::KmiCheck, None);
    if ak3 {
        push(Step::Package, Some("when the KMI check passes"));
    }
    if options.qemu {
        push(Step::QemuBoot, None);
    }
    out
}

/// The vendors of the selected features, with the vendors they require,
/// root first; the source of each is the record of its own repository
/// among `records`.
fn plan_vendors(
    index: &VendorIndex,
    planned: &[PlannedFeature],
    records: &[RepoRecord],
) -> Vec<PlannedVendor> {
    let source = |vendor: &str| {
        let repo = index.repository_of_vendor(vendor);
        records
            .iter()
            .find(|r| r.id == repo)
            .or_else(|| records.first())
            .map(|r| r.record.clone())
            .expect("a build that staged features records a repository")
    };
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for feature in planned {
        *counts
            .entry(index.vendor_of(&feature.spec.name))
            .or_default() += 1;
    }
    let mut wanted: BTreeSet<String> = counts.keys().map(|v| v.to_string()).collect();
    let mut queue: Vec<String> = wanted.iter().cloned().collect();
    while let Some(id) = queue.pop() {
        if let Some(vendor) = index.vendor_by_id(&id) {
            for required in vendor.manifest.required() {
                if index.vendor_by_id(required).is_some() && wanted.insert(required.to_string()) {
                    queue.push(required.to_string());
                }
            }
        }
    }
    if index.vendors.is_empty() {
        return vec![PlannedVendor {
            id: LUNAR_VENDOR.to_string(),
            dir: String::new(),
            member_of: None,
            namespace: String::new(),
            visibility: None,
            source: source(LUNAR_VENDOR),
            features: counts.values().sum(),
        }];
    }
    index
        .vendors
        .iter()
        .filter(|v| wanted.contains(v.id()))
        .map(|v| PlannedVendor {
            id: v.id().to_string(),
            dir: v.dir.clone(),
            member_of: v.member_of.clone(),
            namespace: v.manifest.namespace.clone(),
            visibility: Some(v.manifest.visibility),
            source: source(v.id()),
            features: counts.get(v.id()).copied().unwrap_or(0),
        })
        .collect()
}

fn plan_patches(index: &VendorIndex, specs: &[feature::PatchSpec]) -> Result<Vec<PlanPatch>> {
    let mut out = Vec::new();
    for spec in specs {
        let text = std::fs::read(&spec.path).unwrap_or_default();
        let vendor = spec
            .origin
            .strip_prefix("feature:")
            .map(|id| index.vendor_of(id).to_string());
        out.push(PlanPatch {
            origin: spec.origin.clone(),
            vendor,
            path: spec.display.clone(),
            files: patch_files(&String::from_utf8_lossy(&text)),
        });
    }
    Ok(out)
}

/// The files a unified diff touches: the `+++ b/` target, or the `--- a/`
/// source of a deleted file. Sorted, each once.
pub fn patch_files(text: &str) -> Vec<String> {
    let mut files = BTreeSet::new();
    let mut old: Option<&str> = None;
    for line in text.lines() {
        if let Some(path) = line.strip_prefix("--- ") {
            old = path_of(path, "a/");
        } else if let Some(path) = line.strip_prefix("+++ ") {
            match path_of(path, "b/") {
                Some(new) => {
                    files.insert(new.to_string());
                }
                None => {
                    if let Some(old) = old {
                        files.insert(old.to_string());
                    }
                }
            }
            old = None;
        }
    }
    files.into_iter().collect()
}

/// The path of a `---`/`+++` header after `prefix`, `None` for /dev/null.
fn path_of<'a>(header: &'a str, prefix: &str) -> Option<&'a str> {
    let path = header.split('\t').next().unwrap_or(header).trim_end();
    if path == "/dev/null" {
        None
    } else {
        Some(path.strip_prefix(prefix).unwrap_or(path))
    }
}

fn overlaps(patches: &[PlanPatch]) -> Vec<PatchOverlap> {
    let mut by_file: BTreeMap<&str, Vec<&PlanPatch>> = BTreeMap::new();
    for patch in patches {
        for file in &patch.files {
            by_file.entry(file).or_default().push(patch);
        }
    }
    by_file
        .into_iter()
        .filter_map(|(file, list)| {
            let mut origins: Vec<String> = Vec::new();
            for patch in &list {
                if !origins.contains(&patch.origin) {
                    origins.push(patch.origin.clone());
                }
            }
            (origins.len() > 1).then(|| {
                let vendors: BTreeSet<String> =
                    list.iter().filter_map(|p| p.vendor.clone()).collect();
                PatchOverlap {
                    file: file.to_string(),
                    origins,
                    vendors: vendors.into_iter().collect(),
                }
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_vendor_comes_from_the_record_of_its_own_repository() {
        let mut index = VendorIndex::default();
        index.vendors = crate::build::index::test_vendors(&[("lunar-oem", "oems/oem", &["lunar"])]);
        crate::build::index::test_add_repository(
            &mut index,
            "acme",
            "acme",
            &[("acme-oem", "acme/oem", &["acme"])],
        );
        let planned: Vec<PlannedFeature> = ["oems/oem/x", "acme/oem/y"]
            .into_iter()
            .map(|id| PlannedFeature {
                spec: crate::build::feature::tests::manifest_spec(id, "", "", ""),
                mode: FeatureMode::Builtin,
                layer_config: false,
            })
            .collect();
        let record = |id: &str, commit: &str| RepoRecord {
            id: id.to_string(),
            record: VendorRecord {
                repo: format!("https://example.com/{id}.git"),
                commit: Some(commit.to_string()),
                dirty: false,
                path: None,
                head: None,
                tag: None,
            },
        };
        let records = [record("lunar", "aaa"), record("acme", "bbb")];
        let sources: Vec<(String, Option<String>)> = plan_vendors(&index, &planned, &records)
            .into_iter()
            .map(|v| (v.id, v.source.commit))
            .collect();
        let row = |id: &str, commit: &str| (id.to_string(), Some(commit.to_string()));
        assert_eq!(
            sources,
            [
                row("lunar", "aaa"),
                row("lunar-oem", "aaa"),
                row("acme", "bbb"),
                row("acme-oem", "bbb"),
            ]
        );
    }

    #[test]
    fn patch_files_reads_targets_and_deleted_sources() {
        let text = "\
diff --git a/kernel/sched/core.c b/kernel/sched/core.c
--- a/kernel/sched/core.c
+++ b/kernel/sched/core.c
@@ -1 +1 @@
diff --git a/old.c b/old.c
--- a/old.c
+++ /dev/null
diff --git a/new.h b/new.h
--- /dev/null
+++ b/include/new.h\t2026-01-01
";
        assert_eq!(
            patch_files(text),
            ["include/new.h", "kernel/sched/core.c", "old.c"]
        );
    }

    #[test]
    fn steps_follow_until_swap_groups_and_qemu() {
        let names = |options: &PlanOptions, groups, ak3| -> Vec<Step> {
            steps(options, groups, ak3)
                .into_iter()
                .map(|s| s.step)
                .collect()
        };
        let full = PlanOptions {
            qemu: true,
            ..Default::default()
        };
        assert_eq!(
            names(&full, false, true),
            [
                Step::Resolve,
                Step::Toolchain,
                Step::Ak3,
                Step::FetchSource,
                Step::Baseline,
                Step::PrepareTree,
                Step::Configure,
                Step::Compile,
                Step::KmiCheck,
                Step::Package,
                Step::QemuBoot,
            ]
        );
        assert_eq!(
            names(&full, true, false),
            [
                Step::Resolve,
                Step::Toolchain,
                Step::FetchSource,
                Step::Baseline,
                Step::PrepareTree,
                Step::Configure,
                Step::Compile,
                Step::ModuleGroups,
                Step::Sign,
                Step::Embed,
                Step::BuildPass2,
                Step::KmiCheck,
                Step::QemuBoot,
            ]
        );
        let configure = PlanOptions {
            until: Some(Until::Configure),
            qemu: true,
            ..PlanOptions::default()
        };
        assert_eq!(
            names(&configure, true, true),
            [
                Step::Resolve,
                Step::Toolchain,
                Step::FetchSource,
                Step::PrepareTree,
                Step::Configure,
            ]
        );
        assert_eq!(
            serde_json::to_value(Step::BuildPass2).unwrap(),
            "build-pass2"
        );
        assert_eq!(
            serde_json::to_value(Step::FetchSource).unwrap(),
            "fetch-source"
        );
    }
}
