// SPDX-License-Identifier: Apache-2.0
//! The plugin a feature names in its manifest (`plugin = "<name>"`): only
//! that plugin's build hooks select the feature, set its options and write
//! its `generated` files, and a profile or a board layer does not name it.
//!
//! The index reads every binding once, from the same texts of manifest.toml,
//! build.toml and plugin.toml that the build later checks and runs
//! ([`crate::build::index::VendorIndex::plugins`]); [`bind`] checks each one
//! there (`E-PLUGIN-REF`).

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::build::feature::MANIFEST_FILE;
use crate::build::index::{BUILD_FILE, IndexedPlugin, VendorIndex};
use crate::build::manifest::derive::key_line;
use crate::build::problem::{Problem, codes};
use crate::plugin::Manifest;
use crate::plugin::keys::{KeySpec, KeyType};
use lunar_plugin_api::Stage;

/// The manifest.toml key that names the plugin.
pub const FIELD: &str = "plugin";

/// Only `plugin` and the presence of `[unsafe]` of a manifest.toml; the
/// manifest parser checks every other field.
#[derive(Deserialize)]
struct Named {
    plugin: Option<String>,
    #[serde(rename = "unsafe")]
    unsafe_marker: Option<toml::Value>,
}

/// Only `[flags] generated` of a build.toml.
#[derive(Deserialize)]
struct Generated {
    #[serde(default)]
    flags: GeneratedFlags,
}

#[derive(Deserialize, Default)]
struct GeneratedFlags {
    #[serde(default)]
    generated: Vec<toml::Value>,
}

/// Whether the build.toml text `text` lists `generated` entries.
pub fn has_generated(text: &str) -> bool {
    toml::from_str::<Generated>(text).is_ok_and(|g| !g.flags.generated.is_empty())
}

/// Whether a value of `spec` can differ from its default, so that the key
/// can select its features: an enum with a single value never does.
pub fn can_differ(spec: &KeySpec) -> bool {
    !(spec.kind == KeyType::Enum && spec.values.len() < 2)
}

/// Why the plugin `name` with `manifest` cannot drive feature `id`, one
/// line each: it has none of the hooks that act on a feature, nothing of
/// it selects the feature (no plan hook and no key whose `selects` lists
/// the feature with a value other than its default), or the feature has
/// `generated` entries (`generated`) and the plugin no embed hook.
pub fn drive_problems(id: &str, name: &str, manifest: &Manifest, generated: bool) -> Vec<String> {
    let mut problems = Vec::new();
    let hooks = &manifest.hooks;
    if !hooks
        .iter()
        .any(|stage| matches!(stage, Stage::Plan | Stage::Configure | Stage::Embed))
    {
        problems.push(format!(
            "plugin {name} has no plan, configure or embed hook, so it does not drive {id}"
        ));
        return problems;
    }
    let keyed = manifest
        .keys
        .values()
        .any(|spec| spec.selects.iter().any(|f| f == id) && can_differ(spec));
    if !hooks.contains(&Stage::Plan) && !keyed {
        problems.push(format!(
            "plugin {name} has no plan hook and no key whose selects lists {id} with a value other than its default, so nothing selects {id}: a profile or a board layer does not name a feature that names a plugin"
        ));
    }
    if generated && !hooks.contains(&Stage::Embed) {
        problems.push(format!(
            "{id} has generated entries and plugin {name} has no embed hook to write them"
        ));
    }
    problems
}

/// The plugin.toml of `plugin` parsed as the build reads it, or why not.
pub fn parse_plugin(plugin: &IndexedPlugin) -> Result<Manifest, String> {
    let Some(bytes) = &plugin.bytes else {
        return Err(format!(
            "plugin {} ({}) has no {}",
            plugin.name,
            plugin.path,
            crate::plugin::MANIFEST_FILE
        ));
    };
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Err(format!(
            "{}/{} is not UTF-8",
            plugin.path,
            crate::plugin::MANIFEST_FILE
        ));
    };
    let label = std::path::PathBuf::from(format!("vendor {}: {}", plugin.vendor, plugin.path));
    crate::plugin::discover::check_named(&label, &plugin.name, text)
        .map_err(|err| format!("{err:#}"))
}

/// Whether the plugin `name` is the plugin that feature `id` of `index`
/// names: a project plugin of that name (`vendor` `None`), which overrides
/// the vendor's, or the plugin of that name that the feature's own vendor
/// declares, read from directory `dir` of vendor `vendor`.
pub fn names(index: &VendorIndex, id: &str, name: &str, vendor: Option<&str>, dir: &str) -> bool {
    if index.plugin_of(id) != Some(name) {
        return false;
    }
    let Some(vendor) = vendor else {
        return true;
    };
    index
        .bound_plugin(id)
        .is_some_and(|declared| declared.vendor == vendor && declared.path == dir)
}

/// The plugin each feature of `index` names, by feature ID, and the
/// `E-PLUGIN-REF` problems of the bindings: every binding is kept, also a
/// wrong one, so that no other plugin acts on a feature that names one.
pub fn bind(index: &VendorIndex) -> (BTreeMap<String, String>, Vec<Problem>) {
    let mut bindings = BTreeMap::new();
    let mut problems = Vec::new();
    for feature in index.features.values() {
        let id = feature.id.as_str();
        let manifest_file = feature.file(MANIFEST_FILE);
        let named = feature
            .texts
            .get(MANIFEST_FILE)
            .and_then(|text| toml::from_str::<Named>(text).ok());
        let generated = feature
            .texts
            .get(BUILD_FILE)
            .is_some_and(|text| has_generated(text));
        let Some(Named {
            plugin: Some(name),
            unsafe_marker,
        }) = named
        else {
            if generated {
                let text = &feature.texts[BUILD_FILE];
                problems.push(
                    Problem::new(
                        codes::E_PLUGIN_REF,
                        Some(id),
                        feature.file(BUILD_FILE),
                        format!(
                            "flags.generated needs {FIELD} in {MANIFEST_FILE}: only the embed plugin that the feature names writes its generated files (a vendor older than this lunar: update the vendor and lock it again)"
                        ),
                    )
                    .at_line(key_line(text, &["flags", "generated"])),
                );
            }
            continue;
        };
        // An invalid name stays bound, so that no plugin acts on the
        // feature, in a form that is safe to print: it may hold control
        // characters, and no plugin name holds a backslash.
        let valid = crate::plugin::discover::valid_name(&name);
        let stored = if valid {
            name.clone()
        } else {
            name.escape_default().to_string()
        };
        bindings.insert(id.to_string(), stored);
        let line = feature
            .texts
            .get(MANIFEST_FILE)
            .and_then(|text| key_line(text, &[FIELD]));
        let mut report = |message: String| {
            problems.push(
                Problem::new(codes::E_PLUGIN_REF, Some(id), &manifest_file, message).at_line(line),
            );
        };
        if !valid {
            report(format!(
                "{FIELD} {name:?} is not a plugin name: ^[a-z0-9][a-z0-9-]{{0,62}}$"
            ));
            continue;
        }
        if unsafe_marker.is_some() {
            report(format!(
                "the feature is marked [unsafe], which only its unsafe key selects; it names no plugin ({FIELD} = {name:?})"
            ));
            continue;
        }
        let owner = index.vendor_of(id);
        let Some(plugin) = index
            .plugins
            .iter()
            .find(|p| p.vendor == owner && p.name == name)
        else {
            let elsewhere = index
                .plugins
                .iter()
                .find(|p| p.name == name)
                .map(|p| {
                    format!(
                        "; vendor {} declares {name}, and a feature names only a plugin of its own vendor",
                        p.vendor
                    )
                })
                .unwrap_or_default();
            let file = index.vendor_by_id(owner).map_or_else(
                || crate::build::vendor_manifest::VENDOR_FILE.to_string(),
                |v| v.file(),
            );
            report(format!(
                "plugin {name} is not a plugin of vendor {owner}, which owns {id}: name a plugin that {file} lists in plugins{elsewhere}"
            ));
            continue;
        };
        match parse_plugin(plugin) {
            Err(why) => report(why),
            Ok(manifest) => {
                for why in drive_problems(id, &name, &manifest, generated) {
                    report(why);
                }
            }
        }
    }
    (bindings, problems)
}

/// The error when the plugin.toml of the plugin at `path` of vendor
/// `vendor` that a command reads now (`bytes`) differs from the bytes the
/// index read ([`VendorIndex::plugins`]): the working tree changed while
/// the command ran, and its bindings, hooks and keys were checked on the
/// other text.
pub fn snapshot_error(
    index: &VendorIndex,
    vendor: &str,
    path: &str,
    bytes: Option<&[u8]>,
) -> Option<crate::infra::error::ConfigError> {
    let indexed = index
        .plugins
        .iter()
        .find(|p| p.vendor == vendor && p.path == path)?;
    if indexed.bytes.as_deref() == bytes {
        return None;
    }
    Some(
        crate::infra::error::ConfigError::new(format!(
            "plugin {} (vendor {vendor}: {path}): its {} changed after lunar indexed the vendor source; the bindings, hooks and keys were checked on the indexed text",
            indexed.name,
            crate::plugin::MANIFEST_FILE
        ))
        .with_code("plugin.hook_failed")
        .with_why("lunar checks and runs one snapshot of each plugin.toml: the one it read when it indexed the vendor source")
        .with_hint("leave the vendor working tree as it is while a command runs, then run it again")
        .with_exit_code(crate::infra::report::EXIT_FAILURE),
    )
}

/// Why the project's plugins in `own` cannot drive the features of `index`
/// that name a plugin of the same name, which they override: rules 3 and
/// 4 of [`drive_problems`] for the plugin that runs. An embed hook is
/// judged where the build looks for it (a project plugin has none, and the
/// embed lookup reports it as shadowed).
pub fn override_problems(index: &VendorIndex, own: &[crate::plugin::Plugin]) -> Vec<String> {
    let mut problems = Vec::new();
    for (id, name) in &index.bindings {
        let Some(winner) = own.iter().find(|p| &p.name == name) else {
            continue;
        };
        for why in drive_problems(id, name, &winner.manifest, false) {
            problems.push(format!(
                "the project's plugin {name} ({}) overrides the plugin {name} that {id} names, and it cannot drive {id}: {why}",
                winner.dir.display()
            ));
        }
    }
    problems
}

/// Fail when a staged manifest.toml or build.toml differs from the text
/// the index read, its presence included: of every feature of `ids`, and
/// of every other feature whose manifest.toml or build.toml the paths of
/// `exported` put into the staged view `staged` (a header provider).
/// The build plans and integrates the staged copies, and the bindings,
/// `generated` entries and direct namings were checked on the indexed
/// ones: a staged copy could add a binding or `generated` entries that the
/// index never checked.
pub fn check_staged(
    index: &VendorIndex,
    staged: &crate::build::staged::StagedView,
    ids: &[String],
    exported: &[String],
) -> anyhow::Result<()> {
    let mut checked: Vec<&str> = ids.iter().map(String::as_str).collect();
    for path in exported {
        let id = [MANIFEST_FILE, BUILD_FILE]
            .iter()
            .find_map(|file| path.strip_suffix(file)?.strip_suffix('/'));
        if let Some(id) = id
            && index.features.contains_key(id)
            && !checked.contains(&id)
        {
            checked.push(id);
        }
    }
    for id in checked {
        let Some(feature) = index.features.get(id) else {
            continue;
        };
        for file in [MANIFEST_FILE, BUILD_FILE] {
            let path = staged.join(id).join(file);
            let read = match std::fs::read(&path) {
                Ok(bytes) => Some(bytes),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                Err(err) => {
                    return Err(
                        anyhow::Error::new(err).context(format!("cannot read {}", path.display()))
                    );
                }
            };
            let indexed = feature.texts.get(file).map(String::as_bytes);
            if read.as_deref() != indexed {
                return Err(crate::infra::error::ConfigError::new(format!(
                    "feature {id}: the staged {} differs from the one lunar indexed; its plugin binding, generated entries and the profile's direct namings were checked on the indexed text",
                    feature.file(file)
                ))
                .with_code("plugin.hook_failed")
                .with_why("lunar checks and plans one snapshot of each feature: the one it read when it indexed the vendor source, so a staged copy cannot add a binding or generated entries that lunar never checked")
                .with_hint("leave the vendor working tree as it is while a command runs, then run it again")
                .with_exit_code(crate::infra::report::EXIT_FAILURE)
                .into());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    const FEATURE: &str = "schema = 2\nlicense = { spdx = \"GPL-2.0-only\" }\n[origin]\nkind = \"original\"\n[support]\nmodes = [\"builtin\"]\nbranches = [\"*\"]\n";

    const UNSAFE: &str = "[unsafe]\nkey = \"force\"\neffects = [\"module_versions_ignored\"]\n";

    /// A plugin.toml of `name` with `extra` (hooks, keys) and an entry.
    fn plugin(name: &str, extra: &str) -> String {
        format!(
            "name = \"{name}\"\nschema = 1\nversion = \"1.0.0\"\n{extra}\n[entry]\nexec = [\"run.sh\"]\n"
        )
    }

    /// The manifest.toml of a feature that names `name`.
    fn named(name: &str) -> String {
        format!("{FIELD} = \"{name}\"\n{FEATURE}")
    }

    /// A key `t.on` of type `kind` (`extra` adds its values) that selects
    /// `id`, with the table `t`.
    fn keyed(hooks: &str, kind: &str, extra: &str, id: &str) -> String {
        format!(
            "hooks = [{hooks}]\ntable = \"t\"\n\n[keys.\"t.on\"]\ntype = \"{kind}\"\n{extra}description = \"d\"\nsince = \"1.0.0\"\nselects = [\"{id}\"]\n"
        )
    }

    /// A vendor tree: the root vendor `lunar` with feature `core/a` and the
    /// plugin `plugins/probe` (a plan hook), its member `lunar-x` in
    /// `oems/x` (requires lunar) with feature `oems/x/b` and the plugin
    /// `oems/x/plugins/xprobe` (a plan hook), and `files` on top.
    fn tree(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("lunar-binding-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let vendor_toml = |id: &str, namespace: &str, extra: &str| {
            format!(
                "schema = 1\nid = \"{id}\"\nname = \"{id}\"\nnamespace = \"{namespace}\"\nvisibility = \"private\"\nbranches = [\"*\"]\n{extra}\n[license]\nspdx = \"GPL-2.0-only\"\n"
            )
        };
        let base = [
            (
                "vendor.toml".to_string(),
                vendor_toml(
                    "lunar",
                    "",
                    "members = [\"oems/x\"]\nplugins = [\"plugins/probe\"]\n",
                ),
            ),
            (
                "oems/x/vendor.toml".to_string(),
                vendor_toml(
                    "lunar-x",
                    "oems/x",
                    "requires = [\"lunar\"]\nplugins = [\"oems/x/plugins/xprobe\"]\n",
                ),
            ),
            (
                "plugins/probe/plugin.toml".to_string(),
                plugin("probe", "hooks = [\"plan\"]\n"),
            ),
            (
                "oems/x/plugins/xprobe/plugin.toml".to_string(),
                plugin("xprobe", "hooks = [\"plan\"]\n"),
            ),
            ("core/a/manifest.toml".to_string(), FEATURE.to_string()),
            ("oems/x/b/manifest.toml".to_string(), FEATURE.to_string()),
        ];
        let extra = files.iter().map(|(p, t)| (p.to_string(), t.to_string()));
        for (path, text) in base.into_iter().chain(extra) {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        root
    }

    fn commit_all(root: &Path) -> String {
        let tmp = std::env::temp_dir();
        let git = |args: &[&str]| crate::infra::git::run_in(&tmp, root, args).unwrap();
        git(&["init", "-q"]);
        git(&["add", "--all"]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-q",
            "-m",
            "tree",
        ]);
        git(&["rev-parse", "HEAD"]).trim().to_string()
    }

    /// The tree of [`tree`] indexed as a working tree (`--vendor-dir`) and
    /// at a locked commit, each with the label of its mode.
    fn indexes(name: &str, files: &[(&str, &str)]) -> Vec<(&'static str, VendorIndex)> {
        let root = tree(name, files);
        let commit = commit_all(&root);
        let found = vec![
            ("working tree", VendorIndex::from_dir(&root).unwrap()),
            (
                "locked commit",
                VendorIndex::from_commit(&std::env::temp_dir(), &root, &commit).unwrap(),
            ),
        ];
        let _ = std::fs::remove_dir_all(&root);
        found
    }

    /// The `E-PLUGIN-REF` problems of `index` as `(feature, file, message)`.
    fn refs(index: &VendorIndex) -> Vec<(String, String, String)> {
        index
            .problems
            .iter()
            .filter(|p| p.code == codes::E_PLUGIN_REF)
            .map(|p| {
                (
                    p.feature.clone().unwrap_or_default(),
                    p.file.clone(),
                    p.message.clone(),
                )
            })
            .collect()
    }

    /// Asserts that, in both modes, the only `E-PLUGIN-REF` problem is one
    /// of feature `id` in `file` whose message holds `wanted`.
    fn refused(name: &str, files: &[(&str, &str)], id: &str, file: &str, wanted: &str) {
        for (mode, index) in indexes(name, files) {
            let found = refs(&index);
            assert_eq!(found.len(), 1, "{mode}: {found:?}");
            let (feature, at, message) = &found[0];
            assert_eq!(feature, id, "{mode}: {found:?}");
            assert_eq!(at, file, "{mode}: {found:?}");
            assert!(message.contains(wanted), "{mode}: {message}");
        }
    }

    /// Asserts that, in both modes, `id` names `plugin` without a problem.
    fn accepted(name: &str, files: &[(&str, &str)], id: &str, plugin: &str) {
        for (mode, index) in indexes(name, files) {
            assert_eq!(refs(&index), [], "{mode}");
            assert_eq!(index.plugin_of(id), Some(plugin), "{mode}");
        }
    }

    #[test]
    fn a_plugin_name_that_breaks_the_rule_is_refused() {
        refused(
            "bad-name",
            &[("core/a/manifest.toml", &named("Bad_Name"))],
            "core/a",
            "core/a/manifest.toml",
            "plugin \"Bad_Name\" is not a plugin name",
        );
    }

    #[test]
    fn a_plugin_name_with_a_control_character_stays_bound_in_a_printable_form() {
        // TOML's \u001b is the escape character itself in the manifest.
        let manifest = named("\\u001b]0;x");
        let files = [("core/a/manifest.toml", manifest.as_str())];
        refused(
            "control-name",
            &files,
            "core/a",
            "core/a/manifest.toml",
            "plugin \"\\u{1b}]0;x\" is not a plugin name",
        );
        for (mode, index) in indexes("control-name", &files) {
            // Still bound, so that no plugin acts on it, but printable.
            let stored = index.plugin_of("core/a").unwrap();
            assert_eq!(stored, "\\u{1b}]0;x", "{mode}");
            assert!(!stored.chars().any(char::is_control), "{mode}");
        }
    }

    #[test]
    fn a_named_plugin_whose_plugin_toml_does_not_parse_is_refused() {
        refused(
            "no-parse",
            &[
                ("core/a/manifest.toml", &named("probe")),
                ("plugins/probe/plugin.toml", "name = \"probe\"\nhooks = [\n"),
            ],
            "core/a",
            "core/a/manifest.toml",
            "plugins/probe/plugin.toml: unclosed array",
        );
    }

    #[test]
    fn a_named_plugin_whose_name_is_not_its_directory_is_refused() {
        refused(
            "other-name",
            &[
                ("core/a/manifest.toml", &named("probe")),
                (
                    "plugins/probe/plugin.toml",
                    &plugin("other", "hooks = [\"plan\"]\n"),
                ),
            ],
            "core/a",
            "core/a/manifest.toml",
            "name \"other\" must be the directory name \"probe\"",
        );
    }

    #[test]
    fn a_feature_names_only_a_plugin_of_its_own_vendor() {
        // The root's feature names the member's plugin.
        refused(
            "root-names-member",
            &[("core/a/manifest.toml", &named("xprobe"))],
            "core/a",
            "core/a/manifest.toml",
            "plugin xprobe is not a plugin of vendor lunar, which owns core/a",
        );
        // The member's feature names the root's plugin.
        refused(
            "member-names-root",
            &[("oems/x/b/manifest.toml", &named("probe"))],
            "oems/x/b",
            "oems/x/b/manifest.toml",
            "plugin probe is not a plugin of vendor lunar-x, which owns oems/x/b",
        );
        // The member's feature names the member's own plugin.
        accepted(
            "member-names-own",
            &[("oems/x/b/manifest.toml", &named("xprobe"))],
            "oems/x/b",
            "xprobe",
        );
    }

    #[test]
    fn a_named_plugin_without_a_plan_configure_or_embed_hook_is_refused() {
        refused(
            "no-hooks",
            &[
                ("core/a/manifest.toml", &named("probe")),
                ("plugins/probe/plugin.toml", &plugin("probe", "")),
            ],
            "core/a",
            "core/a/manifest.toml",
            "plugin probe has no plan, configure or embed hook, so it does not drive core/a",
        );
    }

    #[test]
    fn a_named_plugin_that_nothing_of_selects_the_feature_is_refused() {
        refused(
            "no-selector",
            &[
                ("core/a/manifest.toml", &named("probe")),
                (
                    "plugins/probe/plugin.toml",
                    &plugin("probe", "hooks = [\"configure\"]\n"),
                ),
            ],
            "core/a",
            "core/a/manifest.toml",
            "plugin probe has no plan hook and no key whose selects lists core/a",
        );
    }

    #[test]
    fn a_key_that_never_leaves_its_default_is_no_way_to_select() {
        // An enum with one value always has its default.
        refused(
            "one-value-enum",
            &[
                ("core/a/manifest.toml", &named("probe")),
                (
                    "plugins/probe/plugin.toml",
                    &plugin(
                        "probe",
                        &keyed(
                            "\"configure\"",
                            "enum",
                            "values = [\"x\"]\ndefault = \"x\"\n",
                            "core/a",
                        ),
                    ),
                ),
            ],
            "core/a",
            "core/a/manifest.toml",
            "no key whose selects lists core/a with a value other than its default",
        );
        // A bool can be turned on.
        accepted(
            "bool-key",
            &[
                ("core/a/manifest.toml", &named("probe")),
                (
                    "plugins/probe/plugin.toml",
                    &plugin(
                        "probe",
                        &keyed("\"configure\"", "bool", "default = false\n", "core/a"),
                    ),
                ),
            ],
            "core/a",
            "probe",
        );
    }

    #[test]
    fn generated_entries_need_a_named_plugin_with_an_embed_hook() {
        let build = "[flags]\ngenerated = [\"x.h\"]\n";
        refused(
            "generated-unnamed",
            &[("core/a/build.toml", build)],
            "core/a",
            "core/a/build.toml",
            "flags.generated needs plugin in manifest.toml",
        );
        refused(
            "generated-no-embed",
            &[
                ("core/a/build.toml", build),
                ("core/a/manifest.toml", &named("probe")),
            ],
            "core/a",
            "core/a/manifest.toml",
            "core/a has generated entries and plugin probe has no embed hook to write them",
        );
        accepted(
            "generated-embed",
            &[
                ("core/a/build.toml", build),
                ("core/a/manifest.toml", &named("probe")),
                (
                    "plugins/probe/plugin.toml",
                    &plugin("probe", "hooks = [\"plan\", \"embed\"]\n"),
                ),
            ],
            "core/a",
            "probe",
        );
    }

    #[test]
    fn an_unsafe_feature_names_no_plugin() {
        refused(
            "unsafe",
            &[(
                "core/a/manifest.toml",
                &format!("{}{UNSAFE}", named("probe")),
            )],
            "core/a",
            "core/a/manifest.toml",
            "the feature is marked [unsafe], which only its unsafe key selects",
        );
    }
}
