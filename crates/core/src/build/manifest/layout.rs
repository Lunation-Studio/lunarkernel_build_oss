// SPDX-License-Identifier: Apache-2.0
//! The values of `manifest.toml` that the feature's directory gives instead
//! of being written: the patch lists and branches from `patches/<branch>/`,
//! the modes of a feature without objects, the headers of `include/`, the
//! vendor of non-original code, and the basis of a backport from the
//! cherry-pick lines of its patches. Reported like the other derived keys
//! ([`super::derive`]): a written key with the derived value is
//! `W-REDUNDANT`, one with another value `E-DERIVED`, except where a written
//! value may override (the branches of a feature with objects, the install
//! path of a header, the vendor and the basis).

use std::collections::{BTreeMap, BTreeSet};

use crate::build::feature::MANIFEST_FILE;
use crate::build::index::{BUILD_FILE, INCLUDE_DIR};
use crate::build::manifest::VendorOf;
use crate::build::manifest::derive::{Derivation, Origin, Source, field, key_line};
use crate::build::manifest::manifest::{Manifest, OriginKind};
use crate::build::manifest::objects::BuildSpec;
use crate::build::problem::{Problem, codes};
use crate::config::FeatureMode;

/// The directory of a feature's patches: `patches/<branch>/<name>.patch`.
pub const PATCHES_DIR: &str = "patches";

/// Whether the feature with these files builds nothing of its own: no
/// `build.toml` and no C or Rust source outside `patches/`.
pub fn has_no_objects(paths: &[String]) -> bool {
    !paths.iter().any(|p| {
        p == BUILD_FILE || ((p.ends_with(".c") || p.ends_with(".rs")) && !p.starts_with("patches/"))
    })
}

/// The patch lists of `patches/<branch>/`: each branch directory's `.patch`
/// files in name order. `Err` lists the files that break the layout (a
/// file directly in `patches/`, or anything other than a `.patch` file in a
/// branch directory).
pub fn patch_lists(paths: &[String]) -> (BTreeMap<String, Vec<String>>, Vec<String>) {
    let mut lists: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut misplaced = Vec::new();
    for path in paths {
        let Some(rest) = path.strip_prefix("patches/") else {
            continue;
        };
        match rest.split_once('/') {
            Some((branch, name)) if !name.contains('/') && name.ends_with(".patch") => {
                lists
                    .entry(branch.to_string())
                    .or_default()
                    .push(path.clone());
            }
            _ => misplaced.push(path.clone()),
        }
    }
    for list in lists.values_mut() {
        list.sort();
    }
    (lists, misplaced)
}

/// The path below `include/` that the headers of vendor `vendor_id` are
/// installed at: the ID with `-` as `/` (`lunar` → `lunar`, `lunar-xiaomi`
/// → `lunar/xiaomi`).
pub fn header_root(vendor_id: &str) -> String {
    format!("{INCLUDE_DIR}/{}", vendor_id.replace('-', "/"))
}

/// Whether the feature puts its own `include/` on its include path (as a
/// local or a host include directory): its headers there are then private
/// and only the written `integrate.headers` entries are installed.
fn include_is_private(build: &BuildSpec) -> bool {
    let is_include = |dir: &String| dir.trim_end_matches('/') == INCLUDE_DIR;
    build.flags.local_include_dirs.iter().any(is_include)
        || build.object.iter().any(|o| {
            let o = o.get_ref();
            o.local_include_dirs.iter().any(is_include)
                || o.part
                    .iter()
                    .any(|p| p.local_include_dirs.iter().any(is_include))
        })
        || build.contribute.iter().any(|c| {
            let c = c.get_ref();
            c.local_include_dirs.iter().any(is_include)
                || c.host_include_dirs.iter().any(is_include)
        })
}

/// The headers derived from `include/`: tree path to feature path, empty
/// when `build` is `None` (it did not parse) or puts `include/` on the
/// feature's own include path.
pub fn derived_headers(
    paths: &[String],
    vendor_id: &str,
    build: Option<&BuildSpec>,
) -> BTreeMap<String, String> {
    if build.is_none_or(include_is_private) {
        return BTreeMap::new();
    }
    let root = header_root(vendor_id);
    paths
        .iter()
        .filter_map(|p| {
            let rest = p.strip_prefix("include/")?;
            Some((format!("{root}/{rest}"), p.clone()))
        })
        .collect()
}

/// The default `origin.vendor` of non-original code: `mainline` for a
/// backport; for code reverse-engineered or imported in a member vendor
/// whose namespace is `oems/<oem>`, `<oem>`.
pub fn default_vendor(kind: OriginKind, vendor: VendorOf<'_>) -> Option<String> {
    match kind {
        OriginKind::Original => None,
        OriginKind::Backport => Some("mainline".to_string()),
        OriginKind::Reverse | OriginKind::Import => vendor
            .namespace
            .strip_prefix("oems/")
            .and_then(|rest| rest.split('/').next())
            .filter(|oem| !oem.is_empty())
            .map(str::to_string),
    }
}

fn show_list(list: &[String]) -> String {
    format!("[{}]", list.join(", "))
}

fn show_patches(lists: &BTreeMap<String, Vec<String>>) -> String {
    lists
        .iter()
        .map(|(branch, list)| format!("{branch}: {} patch(es)", list.len()))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Derives the keys of `manifest` (feature `id` of `vendor`, with `paths`
/// and the parsed `build`, `None` when it did not parse) that its directory
/// gives, fills them in and reports the written ones (see the module
/// documentation). `text` is the manifest's text.
pub fn directory(
    id: &str,
    paths: &[String],
    vendor: VendorOf<'_>,
    build: Option<&BuildSpec>,
    manifest: &mut Manifest,
    text: &str,
    out: &mut Derivation,
) {
    let no_objects = has_no_objects(paths);
    patches(id, paths, manifest, text, out);
    branches(id, no_objects, manifest, text, out);
    modes(id, no_objects, manifest, text, out);
    headers(id, paths, vendor, build, manifest, text, out);
    origin_vendor(id, vendor, manifest, text, out);
}

fn layout_problem(out: &mut Derivation, id: &str, file: String, message: String) {
    out.problems.push(Problem::new(
        codes::E_LAYOUT,
        Some(id),
        format!("{id}/{file}"),
        message,
    ));
}

fn patches(id: &str, paths: &[String], manifest: &mut Manifest, text: &str, out: &mut Derivation) {
    let (derived, misplaced) = patch_lists(paths);
    for path in misplaced {
        layout_problem(
            out,
            id,
            path.clone(),
            format!(
                "{path}: patches/ holds one directory per KMI branch, and each holds only .patch files, applied in name order"
            ),
        );
    }
    let from = Source::rule("files of patches/<branch>/ in name order");
    let written = &manifest.integrate.patches;
    let line = key_line(text, &["integrate", "patches"]);
    if line.is_some() {
        if *written == derived {
            out.redundant(id, MANIFEST_FILE, line, "integrate.patches", &from);
        } else {
            out.conflict(
                id,
                MANIFEST_FILE,
                line,
                "integrate.patches",
                &show_patches(written),
                &show_patches(&derived),
                &from,
            );
        }
    }
    if !derived.is_empty() {
        out.fields.push(field(
            "integrate.patches",
            &show_patches(&derived),
            Origin::Derived,
            None,
            from,
            MANIFEST_FILE,
        ));
    }
    manifest.integrate.patches = derived;
}

/// A feature without objects patches the kernel, so the branches it supports
/// are its patch directories. Which branches a feature with objects supports
/// is a human decision: it writes them, and E-BRANCH checks that every patch
/// directory is one of them.
fn branches(id: &str, no_objects: bool, manifest: &mut Manifest, text: &str, out: &mut Derivation) {
    let line = key_line(text, &["support", "branches"]);
    let derived: Vec<String> = manifest.integrate.patches.keys().cloned().collect();
    let from = Source::rule("directories of patches/");
    let missing = |out: &mut Derivation, message: &str| {
        out.problems.push(Problem::new(
            codes::E_BRANCH,
            Some(id),
            format!("{id}/{MANIFEST_FILE}"),
            format!("support.branches is missing: {message}"),
        ));
    };
    match (line.is_some(), no_objects, derived.is_empty()) {
        (false, false, _) => missing(
            out,
            "a feature with objects writes the branches it supports",
        ),
        (false, true, true) => missing(
            out,
            "a feature without objects leaves it out only when it has patches/<branch>/ directories",
        ),
        (false, true, false) => {
            out.fields.push(field(
                "support.branches",
                &show_list(&derived),
                Origin::Derived,
                None,
                from,
                MANIFEST_FILE,
            ));
            manifest.support.branches = derived;
        }
        (true, false, _) | (true, true, true) => {}
        (true, true, false) => {
            let written = &manifest.support.branches;
            let set: BTreeSet<&String> = written.iter().collect();
            if set == derived.iter().collect() {
                out.redundant(id, MANIFEST_FILE, line, "support.branches", &from);
                out.fields.push(field(
                    "support.branches",
                    &show_list(written),
                    Origin::Derived,
                    None,
                    from,
                    MANIFEST_FILE,
                ));
            } else {
                out.conflict(
                    id,
                    MANIFEST_FILE,
                    line,
                    "support.branches",
                    &show_list(written),
                    &show_list(&derived),
                    &from,
                );
            }
        }
    }
}

fn modes(id: &str, no_objects: bool, manifest: &mut Manifest, text: &str, out: &mut Derivation) {
    let line = key_line(text, &["support", "modes"]);
    let from = Source::rule("a directory without build.toml, .c or .rs (built in)");
    let derived = [FeatureMode::Builtin];
    let show = |modes: &[FeatureMode]| {
        format!(
            "[{}]",
            modes
                .iter()
                .map(|m| m.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    match (line.is_some(), no_objects) {
        (false, false) => out.problems.push(Problem::new(
            codes::E_MODE,
            Some(id),
            format!("{id}/{MANIFEST_FILE}"),
            "support.modes is missing: only a feature without objects (no build.toml, no .c or .rs) may leave it out".to_string(),
        )),
        (true, false) => {}
        (false, true) => {
            out.fields.push(field(
                "support.modes",
                &show(&derived),
                Origin::Derived,
                None,
                from,
                MANIFEST_FILE,
            ));
            manifest.support.modes = derived.to_vec();
        }
        (true, true) => {
            let written = &manifest.support.modes;
            if written.as_slice() == derived {
                out.redundant(id, MANIFEST_FILE, line, "support.modes", &from);
                out.fields.push(field(
                    "support.modes",
                    &show(written),
                    Origin::Derived,
                    None,
                    from,
                    MANIFEST_FILE,
                ));
            } else {
                out.conflict(
                    id,
                    MANIFEST_FILE,
                    line,
                    "support.modes",
                    &show(written),
                    &show(&derived),
                    &from,
                );
            }
        }
    }
}

fn headers(
    id: &str,
    paths: &[String],
    vendor: VendorOf<'_>,
    build: Option<&BuildSpec>,
    manifest: &mut Manifest,
    text: &str,
    out: &mut Derivation,
) {
    let derived = derived_headers(paths, vendor.id, build);
    let root = header_root(vendor.id);
    let from = Source::rule(format!("files of include/, installed below {root}/"));
    let written = std::mem::take(&mut manifest.integrate.headers);
    let mut overridden = BTreeSet::new();
    let mut installs = Vec::new();
    for (tree_path, source) in &written {
        let line = key_line(text, &["integrate", "headers", tree_path.as_str()]);
        let key = format!("integrate.headers.{tree_path}");
        if derived.get(tree_path) == Some(source) {
            out.redundant(id, MANIFEST_FILE, line, &key, &from);
            continue;
        }
        if let Some(other) = derived
            .get(tree_path)
            .filter(|other| !written.values().any(|s| s == *other))
        {
            out.conflict(id, MANIFEST_FILE, line, &key, source, other, &from);
            continue;
        }
        if let Some((derived_path, _)) = derived.iter().find(|(_, s)| *s == source) {
            // A written entry for a header of include/ installs it elsewhere.
            overridden.insert(source.clone());
            out.fields.push(field(
                &key,
                source,
                Origin::Override,
                Some(derived_path.clone()),
                from.clone(),
                MANIFEST_FILE,
            ));
        }
        installs.push((tree_path.clone(), source.clone()));
    }
    // Drop every displaced default before adding the written installs, so
    // that written entries which swap or chain install paths all hold.
    let mut effective = derived.clone();
    effective.retain(|_, source| !overridden.contains(source));
    effective.extend(installs);
    for (tree_path, source) in &derived {
        if !overridden.contains(source) && effective.get(tree_path) == Some(source) {
            out.fields.push(field(
                &format!("integrate.headers.{tree_path}"),
                source,
                Origin::Derived,
                None,
                from.clone(),
                MANIFEST_FILE,
            ));
        }
    }
    manifest.integrate.headers = effective;
}

fn origin_vendor(
    id: &str,
    vendor: VendorOf<'_>,
    manifest: &mut Manifest,
    text: &str,
    out: &mut Derivation,
) {
    let Some(derived) = default_vendor(manifest.origin.kind, vendor) else {
        return;
    };
    let from = Source::rule(match manifest.origin.kind {
        OriginKind::Backport => "origin.kind = \"backport\"",
        _ => "the namespace of the feature's vendor (oems/<oem>)",
    });
    let line = key_line(text, &["origin", "vendor"]);
    match &manifest.origin.vendor {
        None => {
            out.fields.push(field(
                "origin.vendor",
                &derived,
                Origin::Default,
                None,
                from,
                MANIFEST_FILE,
            ));
            manifest.origin.vendor = Some(derived);
        }
        Some(written) if *written == derived => {
            out.redundant(id, MANIFEST_FILE, line, "origin.vendor", &from);
            out.fields.push(field(
                "origin.vendor",
                written,
                Origin::Default,
                None,
                from,
                MANIFEST_FILE,
            ));
        }
        Some(written) => out.fields.push(field(
            "origin.vendor",
            written,
            Origin::Override,
            Some(derived),
            from,
            MANIFEST_FILE,
        )),
    }
}

/// The commit a patch was cherry-picked from (`(cherry picked from commit
/// <sha>)`, its first 12 hex digits) and its subject without the `[PATCH
/// …]` tag; `None` without a cherry-pick line.
pub fn cherry_pick(patch: &str) -> Option<(String, String)> {
    let sha = patch.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("(cherry picked from commit ")?;
        let sha = rest.strip_suffix(')')?.trim();
        (sha.len() >= 12 && sha.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| sha[..12].to_ascii_lowercase())
    })?;
    Some((sha, subject(patch)))
}

/// The `Subject:` header of a patch (folded lines joined), without a
/// leading `[PATCH …]` tag; empty without one.
fn subject(patch: &str) -> String {
    let mut lines = patch.lines();
    let Some(first) = lines.by_ref().find_map(|l| l.strip_prefix("Subject:")) else {
        return String::new();
    };
    let mut subject = first.trim().to_string();
    for line in lines {
        if !line.starts_with([' ', '\t']) {
            break;
        }
        subject.push(' ');
        subject.push_str(line.trim());
    }
    if subject.starts_with("[PATCH")
        && let Some(end) = subject.find(']')
    {
        subject = subject[end + 1..].trim_start().to_string();
    }
    subject
}

/// The 12-digit commit IDs in a written basis entry.
fn shas_in(entry: &str) -> impl Iterator<Item = String> + '_ {
    entry
        .split(|c: char| !c.is_ascii_hexdigit())
        .filter(|word| word.len() == 12)
        .map(str::to_ascii_lowercase)
}

/// The commits that `patches` (their texts in order, `None` for one that
/// cannot be read) were cherry-picked from, as `(commit, subject)`, each
/// commit once. A patch without a cherry-pick line, such as a local
/// adaptation, adds nothing. `None` when a patch cannot be read: a basis
/// is not derived from part of the patches.
pub fn cherry_picks(
    patches: impl IntoIterator<Item = Option<String>>,
) -> Option<Vec<(String, String)>> {
    let mut picks: Vec<(String, String)> = Vec::new();
    for text in patches {
        let Some((sha, subject)) = cherry_pick(&text?) else {
            continue;
        };
        if !picks.iter().any(|(s, _)| *s == sha) {
            picks.push((sha, subject));
        }
    }
    Some(picks)
}

/// What is wrong with a backport that writes `written` as its basis when
/// its patches name the commits `picks` (see [`cherry_picks`]): no basis
/// (nothing written, nothing to derive) or a written basis that names the
/// same commits as the patches (`W-REDUNDANT`). `None` when neither.
pub fn basis_problem(written: &[String], picks: &[(String, String)]) -> Option<&'static str> {
    if picks.is_empty() {
        return written
            .is_empty()
            .then_some("origin.basis has no value: no patch carries a cherry-pick line");
    }
    let shas: BTreeSet<String> = written.iter().flat_map(|b| shas_in(b)).collect();
    (shas == picks.iter().map(|(sha, _)| sha.clone()).collect())
        .then_some("the written origin.basis names the same commits as the cherry-pick lines")
}

/// Derives `origin.basis` of a backport from the patches (read with `read`,
/// a path relative to the feature; `None` when it cannot be read) that name
/// the commit they were cherry-picked from: one `<commit> <subject>` per
/// commit, in branch and file order, each commit once (see
/// [`cherry_picks`]); without any such patch, or with one that cannot be
/// read, there is no default. A written basis that names the same commits
/// is `W-REDUNDANT`; any other written basis overrides. Needs
/// [`directory`] first (the patch lists).
pub fn basis(
    id: &str,
    manifest: &mut Manifest,
    text: Option<&str>,
    mut read: impl FnMut(&str) -> Option<String>,
    out: &mut Derivation,
) {
    if manifest.origin.kind != OriginKind::Backport || manifest.integrate.patches.is_empty() {
        return;
    }
    let patches = manifest.integrate.patches.values().flatten();
    let Some(derived) = cherry_picks(patches.map(|path| read(path))) else {
        return;
    };
    if derived.is_empty() {
        return;
    }
    let entries: Vec<String> = derived
        .iter()
        .map(|(sha, subject)| format!("{sha} {subject}").trim_end().to_string())
        .collect();
    let from = Source::rule("cherry-pick lines of the patches");
    let shown = format!("{} commit(s)", entries.len());
    if manifest.origin.basis.is_empty() {
        out.fields.push(field(
            "origin.basis",
            &shown,
            Origin::Default,
            None,
            from,
            MANIFEST_FILE,
        ));
        manifest.origin.basis = entries;
        return;
    }
    let line = text.and_then(|text| key_line(text, &["origin", "basis"]));
    if basis_problem(&manifest.origin.basis, &derived).is_some() {
        out.redundant(id, MANIFEST_FILE, line, "origin.basis", &from);
        out.fields.push(field(
            "origin.basis",
            &shown,
            Origin::Default,
            None,
            from,
            MANIFEST_FILE,
        ));
    } else {
        out.fields.push(field(
            "origin.basis",
            &format!("{} entr(ies)", manifest.origin.basis.len()),
            Origin::Override,
            Some(shown),
            from,
            MANIFEST_FILE,
        ));
    }
}

/// The headers that feature `id` of vendor `vendor_id` installs: its
/// written `integrate.headers` entries and the headers of `include/` (see
/// [`directory`]), from its files `paths` and the texts of its
/// `manifest.toml` and `build.toml` (`None` when it has none). `Err` holds
/// the parse error of the manifest.
pub fn installed_headers(
    id: &str,
    paths: &[String],
    vendor_id: &str,
    manifest_text: &str,
    build_text: Option<&str>,
) -> Result<BTreeMap<String, String>, String> {
    let mut manifest = Manifest::parse(manifest_text).map_err(|err| err.0)?;
    let build = BuildSpec::parse(build_text.unwrap_or("")).ok();
    let vendor = VendorOf {
        id: vendor_id,
        namespace: "",
        runtime: None,
    };
    let mut ignored = Derivation::default();
    headers(
        id,
        paths,
        vendor,
        build.as_ref(),
        &mut manifest,
        manifest_text,
        &mut ignored,
    );
    Ok(manifest.integrate.headers)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = "name = \"x\"\n[origin]\nkind = \"original\"\n";

    fn paths(list: &[&str]) -> Vec<String> {
        list.iter().map(|p| (*p).to_string()).collect()
    }

    #[test]
    fn patch_lists_are_the_branch_directories_in_name_order() {
        let (lists, misplaced) = patch_lists(&paths(&[
            "patches/android16-6.12/0002-b.patch",
            "patches/android16-6.12/0001-a.patch",
            "patches/android17-6.18/0001-c.patch",
            "patches/0001-flat.patch",
            "patches/android16-6.12/notes.txt",
            "patches/android16-6.12/sub/0003-d.patch",
            "main.rs",
        ]));
        assert_eq!(
            lists["android16-6.12"],
            [
                "patches/android16-6.12/0001-a.patch",
                "patches/android16-6.12/0002-b.patch"
            ]
        );
        assert_eq!(
            lists["android17-6.18"],
            ["patches/android17-6.18/0001-c.patch"]
        );
        assert_eq!(
            misplaced,
            [
                "patches/0001-flat.patch",
                "patches/android16-6.12/notes.txt",
                "patches/android16-6.12/sub/0003-d.patch"
            ]
        );
    }

    #[test]
    fn objects_are_build_toml_or_sources_outside_patches() {
        assert!(has_no_objects(&paths(&[
            "manifest.toml",
            "patches/b/x.c",
            "include/a.h"
        ])));
        assert!(!has_no_objects(&paths(&["build.toml"])));
        assert!(!has_no_objects(&paths(&["main.rs"])));
        assert!(!has_no_objects(&paths(&["sub/x.c"])));
    }

    #[test]
    fn headers_of_include_install_below_the_vendor_path() {
        let files = paths(&["include/a.h", "include/sub/b.h", "a.c"]);
        let installed = installed_headers("f", &files, "lunar-xiaomi", MANIFEST, None).unwrap();
        assert_eq!(
            installed.into_iter().collect::<Vec<_>>(),
            [
                (
                    "include/lunar/xiaomi/a.h".to_string(),
                    "include/a.h".to_string()
                ),
                (
                    "include/lunar/xiaomi/sub/b.h".to_string(),
                    "include/sub/b.h".to_string()
                ),
            ]
        );
        // include/ on the feature's own include path keeps its headers private.
        let build = "[flags]\nlocal_include_dirs = [\"include\"]\n";
        let private = installed_headers("f", &files, "lunar", MANIFEST, Some(build)).unwrap();
        assert!(private.is_empty(), "{private:?}");
    }

    #[test]
    fn written_headers_that_swap_or_move_install_paths_all_hold() {
        let files = paths(&["include/a.h", "include/b.h", "include/d.h"]);
        let manifest = format!(
            "{MANIFEST}[integrate]\nheaders = {{ \"include/lunar/a.h\" = \"include/b.h\", \"include/lunar/b.h\" = \"include/a.h\", \"include/lunar/new/d.h\" = \"include/d.h\", \"include/trace/c.h\" = \"c.h\" }}\n"
        );
        let installed = installed_headers("f", &files, "lunar", &manifest, None).unwrap();
        assert_eq!(
            installed.into_iter().collect::<Vec<_>>(),
            [
                ("include/lunar/a.h".to_string(), "include/b.h".to_string()),
                ("include/lunar/b.h".to_string(), "include/a.h".to_string()),
                (
                    "include/lunar/new/d.h".to_string(),
                    "include/d.h".to_string()
                ),
                ("include/trace/c.h".to_string(), "c.h".to_string()),
            ]
        );
    }

    #[test]
    fn a_cherry_pick_line_gives_the_commit_and_the_subject() {
        let patch = "From 0000000000000000000000000000000000000000 Mon Sep 17 00:00:00 2001\nSubject: [PATCH 2/3] mm: fix a\n long subject\n\nBody.\n\n(cherry picked from commit 0123456789ABCDEF0123456789abcdef01234567)\nSigned-off-by: A <a@example.invalid>\n";
        assert_eq!(
            cherry_pick(patch),
            Some((
                "0123456789ab".to_string(),
                "mm: fix a long subject".to_string()
            ))
        );
        assert_eq!(cherry_pick("Subject: local change\n\nNo upstream.\n"), None);
    }

    #[test]
    fn the_basis_comes_from_the_patches_that_name_an_upstream_commit() {
        let mut manifest =
            Manifest::parse("name = \"x\"\n[origin]\nkind = \"backport\"\n").unwrap();
        manifest.integrate.patches = BTreeMap::from([(
            "android16-6.12".to_string(),
            vec![
                "patches/android16-6.12/0001.patch".to_string(),
                "patches/android16-6.12/0002.patch".to_string(),
            ],
        )]);
        let read = |path: &str| {
            Some(if path.ends_with("0001.patch") {
                "Subject: [PATCH] mm: a\n\n(cherry picked from commit 0123456789abcdef0123456789abcdef01234567)\n".to_string()
            } else {
                "Subject: [PATCH] local adaptation\n\nNo upstream.\n".to_string()
            })
        };
        let mut out = Derivation::default();
        basis("x", &mut manifest, None, read, &mut out);
        assert_eq!(manifest.origin.basis, ["0123456789ab mm: a"]);
        assert!(out.problems.is_empty(), "{:?}", out.problems);
    }

    #[test]
    fn a_patch_that_cannot_be_read_leaves_the_basis_underived() {
        let picked = "Subject: [PATCH] mm: a\n\n(cherry picked from commit 0123456789abcdef0123456789abcdef01234567)\n";
        let picks = cherry_picks([Some(picked.to_string()), None]);
        assert_eq!(picks, None);
        let picks = cherry_picks([Some(picked.to_string()), Some(picked.to_string())]).unwrap();
        assert_eq!(picks.len(), 1);
    }

    #[test]
    fn a_basis_is_missing_without_picks_and_redundant_when_it_repeats_them() {
        let picks = [("0123456789ab".to_string(), "mm: a".to_string())];
        assert!(basis_problem(&[], &[]).is_some_and(|p| p.contains("no value")));
        assert_eq!(basis_problem(&["v6.13".to_string()], &[]), None);
        assert_eq!(basis_problem(&[], &picks), None);
        assert!(
            basis_problem(&["0123456789AB mm: a (upstream)".to_string()], &picks)
                .is_some_and(|p| p.contains("same commits"))
        );
        assert_eq!(
            basis_problem(&["fedcba987654 other".to_string()], &picks),
            None
        );
    }
}
