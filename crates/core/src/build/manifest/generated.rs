// SPDX-License-Identifier: Apache-2.0
//! `generated` of build.toml `[flags]`: the paths that the build, not the
//! vendor, writes into a feature's staged copy. A path names a file; one
//! entry may end in `/` and name the feature's blob directory, which only
//! lunar writes into. An `embed` hook ([`crate::plugin::embed`]) writes the
//! files; `lunar check` and the hook's result checks read the rules here.

use std::collections::BTreeMap;

use super::objects::{BuildSpec, stem};

/// The `generated` entries of a feature, split by kind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Generated {
    /// The file entries, as written.
    pub files: Vec<String>,
    /// The blob directory without its trailing `/`, if an entry names one.
    pub blob_dir: Option<String>,
}

/// Whether `path` lies below `dir` (both without a trailing `/`).
fn below(path: &str, dir: &str) -> bool {
    path.len() > dir.len() && path.starts_with(dir) && path.as_bytes()[dir.len()] == b'/'
}

/// Splits `entries` into files and the blob directory and lists the
/// problems of the grammar, each with its entry: split on `/`, an entry has
/// no empty, `.` or `..` part (the one trailing `/` of the blob directory
/// aside) and no control character; at most one entry ends in `/`; no entry
/// equals another or lies inside another. An entry with a problem is left
/// out of the result.
pub fn parse(entries: &[String]) -> (Generated, Vec<(String, String)>) {
    let mut out = Generated::default();
    let mut problems = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    for entry in entries {
        let (body, is_dir) = match entry.strip_suffix('/') {
            Some(body) => (body, true),
            None => (entry.as_str(), false),
        };
        let mut problem = |why: String| problems.push((entry.clone(), why));
        if body
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
            || body.chars().any(char::is_control)
        {
            problem(format!(
                "generated entry {entry:?} must be a relative path inside the feature: parts split on '/' are never empty, '.' or '..', and only the blob directory ends in one '/'"
            ));
            continue;
        }
        if let Some(other) = seen
            .iter()
            .find(|other| **other == body || below(body, other) || below(other, body))
        {
            problem(format!(
                "generated entry {entry} is, holds or lies inside the generated entry {other}; each entry names its own file or the blob directory"
            ));
            continue;
        }
        if is_dir {
            if let Some(dir) = &out.blob_dir {
                problem(format!(
                    "generated entry {entry} is a second directory; a feature has one blob directory ({dir}/)"
                ));
                continue;
            }
            out.blob_dir = Some(body.to_string());
        } else {
            out.files.push(entry.clone());
        }
        seen.push(body);
    }
    (out, problems)
}

/// The flags of the `AFLAGS_<object>.o := …` and `+= …` lines of
/// `kbuild_extra`, by `<object>.o`, in line order.
fn aflags(kbuild_extra: &str) -> BTreeMap<&str, Vec<&str>> {
    let mut out: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for raw in kbuild_extra.lines() {
        let line = raw.trim();
        let line = line.strip_prefix("override ").unwrap_or(line);
        let Some(rest) = line.strip_prefix("AFLAGS_") else {
            continue;
        };
        let Some(at) = rest.find([':', '+', ' ', '\t']) else {
            continue;
        };
        let object = &rest[..at];
        let after = rest[at..].trim_start();
        let Some(flags) = after
            .strip_prefix(":=")
            .or_else(|| after.strip_prefix("+="))
        else {
            continue;
        };
        out.entry(object)
            .or_default()
            .extend(flags.split_whitespace());
    }
    out
}

/// Whether `name` is a C identifier.
fn identifier(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The macro that `flag` defines (`-D<M>` or `-D<M>=<value>`) or
/// undefines (`-U<M>`), with the value of a definition.
fn macro_of(flag: &str) -> Option<(&str, Option<&str>)> {
    if let Some(rest) = flag.strip_prefix("-D") {
        return Some(match rest.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (rest, None),
        });
    }
    flag.strip_prefix("-U").map(|name| (name, None))
}

/// The `.incbin` macro of each generated assembly source of `build` for the
/// blob directory `blob_dir` (without its trailing `/`), and the problems
/// that `lunar check` reports as `E-SRC`.
///
/// For each `generated` file ending in `.S` that an object lists, the
/// object Kbuild assembles from it is `<stem>.o` (the renderer's mapping,
/// for simple and composite objects alike); the macro `M` is bound to the
/// source when the `AFLAGS_<stem>.o` lines of `kbuild_extra` define it
/// exactly once, as `-D<M>=$(srctree)/$(src)/<blob dir>`, and neither
/// define nor undefine it otherwise. A definition on another object (the
/// composite parent, a sibling) binds nothing. A feature with a blob
/// directory and no bound source, or a source whose lines define two such
/// macros, is a problem.
pub fn blob_macros(build: &BuildSpec, blob_dir: &str) -> (BTreeMap<String, String>, Vec<String>) {
    let mut bound = BTreeMap::new();
    let mut problems = Vec::new();
    let flags = aflags(build.flags.kbuild_extra.as_deref().unwrap_or_default());
    let value = format!("$(srctree)/$(src)/{blob_dir}");
    let sources: Vec<&String> = build
        .flags
        .generated
        .iter()
        .filter(|path| path.ends_with(".S"))
        .filter(|path| {
            build
                .object
                .iter()
                .any(|o| o.get_ref().all_sources().any(|s| s == *path))
        })
        .collect();
    for source in sources {
        let Some(object) = stem(source).map(|s| format!("{s}.o")) else {
            continue;
        };
        let tokens = flags
            .get(object.as_str())
            .map(Vec::as_slice)
            .unwrap_or_default();
        let definitions: Vec<&str> = tokens
            .iter()
            .filter_map(|t| macro_of(t))
            .filter(|(name, v)| identifier(name) && *v == Some(value.as_str()))
            .map(|(name, _)| name)
            .collect();
        match definitions.as_slice() {
            [] => {}
            [name] => {
                let uses = tokens
                    .iter()
                    .filter_map(|t| macro_of(t))
                    .filter(|(other, _)| other == name)
                    .count();
                if uses == 1 {
                    bound.insert(source.clone(), name.to_string());
                } else {
                    problems.push(format!(
                        "AFLAGS_{object} in kbuild_extra defines or undefines {name}, the blob directory macro of {source}, more than once; define it once, as -D{name}={value}"
                    ));
                }
            }
            many => problems.push(format!(
                "AFLAGS_{object} in kbuild_extra defines {} as {value}; the object assembled from {source} has one blob directory macro",
                many.join(" and ")
            )),
        }
    }
    if bound.is_empty() && problems.is_empty() {
        problems.push(format!(
            "the feature has the blob directory {blob_dir}/ but no generated .S source of an object whose AFLAGS_<stem>.o line in kbuild_extra defines a macro as {value}, the one operand an .incbin of a blob may name"
        ));
    }
    (bound, problems)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn generated_entries_are_plain_paths_with_one_blob_directory() {
        let (ok, problems) = parse(&entries(&["blobs/", "generated_blobs.S", "inc/table.h"]));
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(ok.blob_dir.as_deref(), Some("blobs"));
        assert_eq!(ok.files, ["generated_blobs.S", "inc/table.h"]);
        for (list, wanted) in [
            (&["./x.h"][..], "never empty, '.' or '..'"),
            (&["a/./x.h"], "never empty, '.' or '..'"),
            (&["a/../x.h"], "never empty, '.' or '..'"),
            (&["/x.h"], "never empty, '.' or '..'"),
            (&["a//x.h"], "never empty, '.' or '..'"),
            (&["blobs//"], "never empty, '.' or '..'"),
            (&["."], "never empty, '.' or '..'"),
            (&["x\n.h"], "never empty, '.' or '..'"),
            (
                &["x.h", "x.h"],
                "is, holds or lies inside the generated entry x.h",
            ),
            (
                &["blobs/", "blobs/x.ko.zst"],
                "is, holds or lies inside the generated entry blobs",
            ),
            (
                &["a/x.h", "a/"],
                "is, holds or lies inside the generated entry a/x.h",
            ),
            (&["a/", "b/"], "a second directory"),
        ] {
            let (_, problems) = parse(&entries(list));
            assert_eq!(problems.len(), 1, "{list:?}: {problems:?}");
            assert!(problems[0].1.contains(wanted), "{list:?}: {problems:?}");
        }
    }

    fn spec(objects: &str, generated: &str, extra: &str) -> BuildSpec {
        let text = format!(
            "object = [{objects}]\n\n[flags]\ngenerated = [{generated}]\nkbuild_extra = \"\"\"\n{extra}\n\"\"\"\n"
        );
        toml::from_str(&text).unwrap()
    }

    const SINGLE: &str =
        r#"{ name = "generated_blobs", sources = ["generated_blobs.S"], when = "enable" }"#;
    const GENERATED: &str = r#""blobs/", "generated_blobs.S", "generated_table.h""#;

    #[test]
    fn the_blob_macro_is_defined_once_on_the_object_of_its_source() {
        // The vendor's module swap feature.
        let swap = spec(
            SINGLE,
            GENERATED,
            "# -U: GNU C predefines linux and unix.\nAFLAGS_generated_blobs.o := -Ulinux -Uunix -DLUNAR_SWAP_BLOBS=$(srctree)/$(src)/blobs\n$(obj)/generated_blobs.o: $(wildcard $(srctree)/$(src)/blobs/*.ko.zst)",
        );
        let (bound, problems) = blob_macros(&swap, "blobs");
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(bound["generated_blobs.S"], "LUNAR_SWAP_BLOBS");
        for (extra, wanted) in [
            ("", "no generated .S source"),
            // Another directory, or a path that is not the blob directory.
            (
                "AFLAGS_generated_blobs.o := -DM=$(srctree)/$(src)/other",
                "no generated .S source",
            ),
            (
                "AFLAGS_generated_blobs.o := -DM=$(srctree)/blobs",
                "no generated .S source",
            ),
            (
                "AFLAGS_generated_blobs.o := -DA=$(srctree)/$(src)/blobs -DB=$(srctree)/$(src)/blobs",
                "defines A and B as",
            ),
            (
                "AFLAGS_generated_blobs.o := -DM=$(srctree)/$(src)/blobs\nAFLAGS_generated_blobs.o += -DM=$(srctree)/$(src)/blobs",
                "defines M and M as",
            ),
            (
                "AFLAGS_generated_blobs.o := -DM=$(srctree)/$(src)/blobs -UM",
                "more than once",
            ),
            (
                "AFLAGS_generated_blobs.o := -DM=x -DM=$(srctree)/$(src)/blobs",
                "more than once",
            ),
        ] {
            let (bound, problems) = blob_macros(&spec(SINGLE, GENERATED, extra), "blobs");
            assert!(bound.is_empty(), "{extra}");
            assert_eq!(problems.len(), 1, "{extra}: {problems:?}");
            assert!(problems[0].contains(wanted), "{extra}: {problems:?}");
        }
    }

    #[test]
    fn a_composite_object_binds_the_macro_on_the_stem_of_its_assembly_source() {
        let composite =
            r#"{ name = "swap", sources = ["blobs_asm.S", "other.c"], when = "enable" }"#;
        let generated = r#""blobs/", "blobs_asm.S""#;
        let define = "-DM=$(srctree)/$(src)/blobs";
        let (bound, problems) = blob_macros(
            &spec(
                composite,
                generated,
                &format!("AFLAGS_blobs_asm.o := {define}"),
            ),
            "blobs",
        );
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(bound["blobs_asm.S"], "M");
        // Only on the parent object or on a sibling: nothing is bound.
        for object in ["swap", "other"] {
            let (bound, problems) = blob_macros(
                &spec(
                    composite,
                    generated,
                    &format!("AFLAGS_{object}.o := {define}"),
                ),
                "blobs",
            );
            assert!(bound.is_empty(), "{object}");
            assert!(
                problems[0].contains("no generated .S source"),
                "{object}: {problems:?}"
            );
        }
        // A generated .S that no object lists binds nothing either.
        let (bound, _) = blob_macros(
            &spec(
                r#"{ name = "x", sources = ["x.c"], when = "enable" }"#,
                generated,
                &format!("AFLAGS_blobs_asm.o := {define}"),
            ),
            "blobs",
        );
        assert!(bound.is_empty());
    }
}
