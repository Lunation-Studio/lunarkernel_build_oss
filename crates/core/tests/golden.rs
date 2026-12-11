// SPDX-License-Identifier: Apache-2.0
//! Golden tests of the v2 generator (spec §9.2 row 3). A feature directory under
//! `tests/golden/` holds its handwritten `Kconfig` and `Makefile` and its v2
//! `manifest.toml`, `config.toml` and `build.toml`. The directory
//! name is the feature ID with `/` written as `-`. The generated Kconfig and
//! Kbuild must be semantically equal to the handwritten ones; adding a
//! directory is all it takes to add a feature.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use lunar_core::build::manifest::manifest::RustRuntime;
use lunar_core::build::manifest::{self, BuildSpec, Manifest, V2Feature, Vendors, derive};
use lunar_core::build::rust_runtime::Runtime;

fn fixtures() -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let other_goldens = ["errors", "embed"].map(|name| root.join(name));
    let mut dirs: Vec<PathBuf> = fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|path| path.is_dir() && !other_goldens.contains(path))
        .collect();
    dirs.sort();
    dirs
}

/// The Rust runtime of lunar's vendor tree, which the goldens name.
fn lunar() -> Runtime {
    Runtime {
        feature: "rust/lunar".to_string(),
        vendor: "lunar".to_string(),
        declared: RustRuntime {
            plugin: "lunar-rust".to_string(),
            crates: vec!["lunar".to_string(), "lunar_core".to_string()],
            ctypes_prefix: "::lunar::ffi".to_string(),
            legacy_lookup: "lunar_symbol_get_legacy".to_string(),
            ext_feature: "core/ext".to_string(),
            ext_layout: "core/ext_layout.rs".to_string(),
        },
    }
}

fn feature(dir: &Path) -> V2Feature {
    let id = dir.file_name().unwrap().to_str().unwrap().replace('-', "/");
    let read = |name: &str| fs::read_to_string(dir.join(name)).unwrap();
    let mut manifest = Manifest::parse(&read("manifest.toml")).unwrap();
    let options = manifest::read_dir(
        dir,
        &id,
        Vendors::OnDisk { runtime: None },
        &Default::default(),
    )
    .unwrap()
    .parsed
    .options
    .unwrap();
    let mut build = BuildSpec::parse(&read("build.toml")).unwrap();
    let paths = build
        .object
        .iter()
        .flat_map(|object| object.get_ref().all_sources().cloned())
        .collect::<Vec<_>>();
    let mut derivation = derive::Derivation::default();
    let runtime = lunar();
    derive::requires(
        &id,
        &paths,
        &mut manifest,
        Some(&build),
        &Default::default(),
        Some(&runtime),
        None,
        &mut derivation,
    );
    if !runtime.is_provider(&id) && derive::has_rust(&paths) {
        build.links = runtime.crates().to_vec();
    }
    build.ctypes_prefix = Some(runtime.declared.ctypes_prefix.clone());
    assert!(derivation.problems.is_empty(), "{:?}", derivation.problems);
    V2Feature {
        manifest,
        options,
        build,
        id,
        vendor: "lunar".to_string(),
        generate_modinfo: false,
        contributors: Vec::new(),
        facts: Default::default(),
    }
}

/// An expression without whitespace outside quoted strings.
fn squeeze(expr: &str) -> String {
    let mut out = String::new();
    let mut quoted = false;
    for c in expr.chars() {
        if c == '"' {
            quoted = !quoted;
        }
        if quoted || !c.is_whitespace() {
            out.push(c);
        }
    }
    out
}

/// The top-level `&&` terms of an expression, squeezed. An expression with
/// a top-level `||` stays one term (`A || B && C` is `A || (B && C)`).
fn conjuncts(expr: &str) -> Vec<String> {
    let expr = squeeze(expr);
    if has_top_level_or(&expr) {
        return vec![expr];
    }
    let mut terms = Vec::new();
    let (mut depth, mut quoted, mut start) = (0i32, false, 0);
    let bytes = expr.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => quoted = !quoted,
            b'(' if !quoted => depth += 1,
            b')' if !quoted => depth -= 1,
            b'&' if !quoted && depth == 0 && bytes.get(i + 1) == Some(&b'&') => {
                terms.push(expr[start..i].to_string());
                start = i + 2;
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    terms.push(expr[start..].to_string());
    terms
}

fn has_top_level_or(expr: &str) -> bool {
    let (mut depth, mut quoted) = (0i32, false);
    let bytes = expr.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        match b {
            b'"' => quoted = !quoted,
            b'(' if !quoted => depth += 1,
            b')' if !quoted => depth -= 1,
            b'|' if !quoted && depth == 0 && bytes.get(i + 1) == Some(&b'|') => return true,
            _ => {}
        }
    }
    false
}

#[derive(Debug, Default, PartialEq)]
struct Entry {
    /// `choice` or the Kconfig type.
    kind: String,
    prompt: Option<String>,
    /// (value, sorted condition conjuncts).
    defaults: Vec<(String, Vec<String>)>,
    /// Sorted conjuncts of every `depends on`.
    depends: Vec<String>,
    select: Vec<String>,
    imply: Vec<String>,
    range: Option<String>,
    help: Vec<String>,
}

/// Splits `X if C` into the value and the condition.
fn split_if(text: &str) -> (String, Option<String>) {
    let mut quoted = false;
    for (i, c) in text.char_indices() {
        if c == '"' {
            quoted = !quoted;
        }
        if !quoted && text[i..].starts_with(" if ") {
            return (
                text[..i].trim().to_string(),
                Some(text[i + 4..].to_string()),
            );
        }
    }
    (text.trim().to_string(), None)
}

/// A parser for the Kconfig subset of the features: config, choice, prompt,
/// the types, def_bool, default [if], range, depends on, select, imply, help.
/// Entries are keyed by symbol (`choice:<first member>` for a choice) and
/// kept in file order.
fn parse_kconfig(text: &str) -> Vec<(String, Entry)> {
    let mut entries: Vec<(String, Entry)> = Vec::new();
    let mut open_choice: Option<usize> = None;
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (word, rest) = trimmed
            .split_once(char::is_whitespace)
            .unwrap_or((trimmed, ""));
        let rest = rest.trim();
        if word == "config" {
            if let Some(index) = open_choice
                && entries[index].0 == "choice:"
            {
                entries[index].0 = format!("choice:{rest}");
            }
            entries.push((rest.to_string(), Entry::default()));
            continue;
        }
        if word == "choice" {
            entries.push((
                "choice:".to_string(),
                Entry {
                    kind: "choice".to_string(),
                    ..Default::default()
                },
            ));
            open_choice = Some(entries.len() - 1);
            continue;
        }
        if word == "endchoice" {
            open_choice = None;
            continue;
        }
        let entry = &mut entries.last_mut().expect("attribute outside an entry").1;
        match word {
            "bool" | "tristate" | "string" | "int" | "hex" => {
                entry.kind = word.to_string();
                if !rest.is_empty() {
                    entry.prompt = Some(rest.to_string());
                }
            }
            "def_bool" | "def_tristate" => {
                entry.kind = word.trim_start_matches("def_").to_string();
                let (value, condition) = split_if(rest);
                entry
                    .defaults
                    .push((value, condition.map(|c| conjuncts(&c)).unwrap_or_default()));
            }
            "prompt" => entry.prompt = Some(rest.to_string()),
            "default" => {
                let (value, condition) = split_if(rest);
                entry
                    .defaults
                    .push((value, condition.map(|c| conjuncts(&c)).unwrap_or_default()));
            }
            "range" => entry.range = Some(rest.split_whitespace().collect::<Vec<_>>().join(" ")),
            "depends" => entry
                .depends
                .extend(conjuncts(rest.strip_prefix("on").expect("depends on"))),
            "select" => entry.select.push(squeeze(rest)),
            "imply" => entry.imply.push(squeeze(rest)),
            "help" | "---help---" => {
                let mut help = Vec::new();
                while let Some(next) = lines.peek() {
                    if next.trim().is_empty() || next.starts_with("\t ") || next.starts_with("\t\t")
                    {
                        help.push(lines.next().unwrap().trim().to_string());
                    } else {
                        break;
                    }
                }
                while help.last().is_some_and(String::is_empty) {
                    help.pop();
                }
                entry.help = help;
            }
            other => panic!("unsupported Kconfig line {other:?}: {line}"),
        }
    }
    for (_, entry) in &mut entries {
        entry.depends.sort();
        let last = entry.defaults.len().saturating_sub(1);
        for (index, (value, condition)) in entry.defaults.iter_mut().enumerate() {
            // `default E if C` of a bool takes the value of `E && C`, the
            // same as `default y if E && C` (m is promoted to y). Only for
            // the last default: an earlier visible one wins even when E is
            // n, which `default y if E && C` would skip.
            if index == last && entry.kind == "bool" && value != "y" && value != "n" {
                condition.extend(conjuncts(value));
                *value = "y".to_string();
            }
            condition.sort();
        }
    }
    entries
}

#[derive(Debug, Default, PartialEq)]
struct Kbuild {
    /// `obj-<cond> += <item>` in link order: (condition, item).
    obj: Vec<(String, String)>,
    /// Members of each composite object: (condition, item) in order.
    members: BTreeMap<String, Vec<(String, String)>>,
    /// Flags of each file (`CFLAGS_x.o`), in order.
    cflags: BTreeMap<String, Vec<String>>,
    ccflags: Vec<String>,
    rustflags: Vec<String>,
    /// The flavour of each assigned variable: the operator of its last
    /// `=` or `:=` (`=` expands late, `:=` at once), `+=` if it had none.
    ops: BTreeMap<String, String>,
    /// Any other non-comment line, verbatim.
    other: Vec<String>,
}

fn parse_kbuild(text: &str) -> Kbuild {
    let mut joined: Vec<String> = Vec::new();
    let mut pending = String::new();
    for line in text.lines() {
        if let Some(head) = line.trim_end().strip_suffix('\\') {
            pending.push_str(head);
            pending.push(' ');
            continue;
        }
        pending.push_str(line);
        joined.push(std::mem::take(&mut pending));
    }
    let mut kbuild = Kbuild::default();
    let mut assignments: Vec<(String, bool, Vec<String>)> = Vec::new();
    for line in joined {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let split = ["+=", ":=", "="]
            .iter()
            .filter_map(|op| trimmed.find(op).map(|i| (i, op.len())))
            .min();
        let Some((at, len)) = split else {
            kbuild.other.push(trimmed.to_string());
            continue;
        };
        let var = trimmed[..at].trim().to_string();
        let op = &trimmed[at..at + len];
        // `:=` and `=` reset the variable, `+=` appends.
        let reset = op != "+=";
        if reset {
            kbuild.ops.insert(var.clone(), op.to_string());
        } else {
            kbuild
                .ops
                .entry(var.clone())
                .or_insert_with(|| op.to_string());
        }
        let words: Vec<String> = trimmed[at + len..]
            .split_whitespace()
            .map(str::to_string)
            .collect();
        if var == "ccflags-y" {
            if reset {
                kbuild.ccflags.clear();
            }
            kbuild.ccflags.extend(words);
        } else if var == "rustflags-y" {
            if reset {
                kbuild.rustflags.clear();
            }
            kbuild.rustflags.extend(words);
        } else if let Some(file) = var.strip_prefix("CFLAGS_") {
            let flags = kbuild.cflags.entry(file.to_string()).or_default();
            if reset {
                flags.clear();
            }
            flags.extend(words);
        } else if let Some(cond) = var.strip_prefix("obj-") {
            if reset {
                kbuild.obj.retain(|(c, _)| c != cond);
            }
            kbuild
                .obj
                .extend(words.into_iter().map(|w| (cond.to_string(), w)));
        } else if var.contains('-') && !var.starts_with("AFLAGS_") && !var.starts_with("always-") {
            assignments.push((var, reset, words));
        } else {
            kbuild.other.push(trimmed.to_string());
        }
    }
    let composites: Vec<String> = kbuild
        .obj
        .iter()
        .filter_map(|(_, item)| item.strip_suffix(".o").map(str::to_string))
        .collect();
    for (var, reset, words) in assignments {
        let (name, cond) = var.split_once('-').unwrap();
        assert!(
            composites.iter().any(|c| c == name),
            "unknown object variable {var}"
        );
        let members = kbuild.members.entry(name.to_string()).or_default();
        if reset {
            members.retain(|(c, _)| c != cond);
        }
        members.extend(words.into_iter().map(|w| (cond.to_string(), w)));
    }
    kbuild
}

/// Evaluate just the VERSION.PATCHLEVEL guards and helper alias used by the
/// handwritten Rust fixture. Keep rule/command text for comparison; only the
/// generated command identifier may differ.
fn version_kbuild(text: &str, version: &str) -> Kbuild {
    let mut active = vec![true];
    let mut helpers = String::new();
    let mut selected = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let condition = trimmed
            .strip_prefix("ifeq ($(VERSION).$(PATCHLEVEL),")
            .map(|s| s.strip_suffix(')').unwrap() == version)
            .or_else(|| {
                trimmed.strip_prefix("ifneq ($(filter ").map(|s| {
                    let versions = s.strip_suffix(",$(VERSION).$(PATCHLEVEL)),)").unwrap();
                    versions.split_whitespace().any(|v| v == version)
                })
            });
        if let Some(condition) = condition {
            active.push(*active.last().unwrap() && condition);
        } else if trimmed == "else" {
            let was = active.pop().unwrap();
            active.push(*active.last().unwrap() && !was);
        } else if trimmed == "endif" {
            active.pop().unwrap();
            assert!(!active.is_empty());
        } else if *active.last().unwrap() {
            if let Some(value) = trimmed.strip_prefix("lunar-helpers := ") {
                helpers = value.to_string();
            } else {
                selected.push_str(&line.replace("$(lunar-helpers)", &helpers));
                selected.push('\n');
            }
        }
    }
    assert_eq!(active.len(), 1, "unbalanced conditionals");
    // A different command name is harmless, but its references and body must
    // agree. Derive the replacement from quiet_cmd_, not from each use.
    let names: Vec<String> = selected
        .lines()
        .filter_map(|line| {
            line.trim()
                .strip_prefix("quiet_cmd_")?
                .split_once(" = ")
                .map(|(name, _)| name.to_string())
        })
        .collect();
    for name in names {
        selected = selected
            .replace(&format!("cmd_{name} ="), "cmd_prefix_check =")
            .replace(&format!("if_changed,{name})"), "if_changed,prefix_check)");
    }
    parse_kbuild(&selected)
}

#[test]
fn generated_files_match_the_handwritten_ones() {
    let dirs = fixtures();
    assert!(dirs.len() >= 16, "{dirs:?}");
    let mut failures = Vec::new();
    for dir in &dirs {
        let feature = feature(dir);
        let handwritten = fs::read_to_string(dir.join("Kconfig")).unwrap();
        let generated = feature.kconfig().unwrap();
        let (want, got) = (parse_kconfig(&handwritten), parse_kconfig(&generated));
        let names = |e: &[(String, Entry)]| e.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>();
        if names(&want) != names(&got) {
            failures.push(format!(
                "{}: Kconfig symbols {:?} != {:?}",
                feature.id,
                names(&got),
                names(&want)
            ));
        }
        for ((name, w), (_, g)) in want.iter().zip(&got) {
            if w != g {
                failures.push(format!(
                    "{}: Kconfig {name}:\n generated   {g:?}\n handwritten {w:?}",
                    feature.id
                ));
            }
        }
        for version in ["6.12", "6.18"] {
            let want = version_kbuild(&fs::read_to_string(dir.join("Makefile")).unwrap(), version);
            let got = version_kbuild(&feature.kbuild().unwrap(), version);
            if want != got {
                failures.push(format!(
                    "{} ({version}): Kbuild:\n generated   {got:?}\n handwritten {want:?}",
                    feature.id
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn rust_samples_keep_their_module_make_arguments_and_skip_c_modinfo() {
    use lunar_core::build::feature::{load_v2, module_config_args};

    let dirs: Vec<_> = fixtures()
        .into_iter()
        .filter(|d| {
            d.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("tests-rust-")
        })
        .collect();
    assert_eq!(dirs.len(), 7);
    for dir in dirs {
        let f = feature(&dir);
        let spec = load_v2(
            &dir,
            &f.id,
            true,
            Vendors::OnDisk { runtime: None },
            &Default::default(),
        )
        .unwrap();
        let symbol = &f.options.get("enable").unwrap().symbol;
        assert_eq!(module_config_args(&spec), [format!("CONFIG_{symbol}=m")]);
        assert!(spec.v2.modinfo_appends().unwrap().is_empty());
        let module = f.module_kbuild("<version macros>").unwrap();
        assert_eq!(
            module.replacen("ccflags-y += <version macros>\n", "", 1),
            f.kbuild().unwrap()
        );
    }
}

#[test]
fn the_comparison_sees_real_differences() {
    assert_ne!(
        parse_kbuild("rustflags-y += --extern lunar --extern lunar_core\n"),
        parse_kbuild("rustflags-y += --extern other\n")
    );
    let guarded = "ifeq ($(VERSION).$(PATCHLEVEL),6.12)\nobj-y += a.o\nCFLAGS_a.o += -O2\nendif\n";
    assert_eq!(version_kbuild(guarded, "6.18"), Kbuild::default());
    assert_ne!(version_kbuild(guarded, "6.12"), Kbuild::default());
    assert_ne!(
        version_kbuild(guarded, "6.12"),
        version_kbuild(&guarded.replace("-O2", "-O3"), "6.12")
    );
    let prefix = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/rust-lunar/Makefile"),
    )
    .unwrap();
    for (from, to) in [
        ("--defined-only --extern-only", "--defined-only"),
        ("__llvm_fs_discriminator__", "other_marker"),
        ("^(__export_symbol_|__cfi_)?", "^"),
        ("if_changed,lunar_helper_prefix", "if_changed,wrong_command"),
    ] {
        assert_ne!(
            version_kbuild(&prefix, "6.12"),
            version_kbuild(&prefix.replace(from, to), "6.12")
        );
    }
    let a = parse_kconfig("config A\n\tbool \"x\"\n\tdepends on B && C\n\tdepends on D\n");
    let b = parse_kconfig("config A\n\tbool \"x\"\n\tdepends on D && (C)\n\tdepends on B\n");
    assert_ne!(a, b);
    let c = parse_kconfig("config A\n\tbool \"x\"\n\tdepends on D\n\tdepends on C && B\n");
    assert_eq!(a, c);
    let d = parse_kconfig("config A\n\tdef_bool B && C\n");
    let e = parse_kconfig("config A\n\tbool\n\tdefault y if C && B\n");
    assert_eq!(d, e);
    let one = parse_kbuild("obj-$(CONFIG_A) += a.o b.o\nb-y := x.o\n");
    let two = parse_kbuild("obj-$(CONFIG_A) += b.o\nobj-$(CONFIG_A) += a.o\nb-y := x.o\n");
    assert_ne!(one, two);
    // `:=` replaces what came before, `+=` appends.
    let set = parse_kbuild(
        "obj-y += a.o\nobj-y := b.o\nb-y := x.o\nb-y := y.o\nCFLAGS_y.o += -O2\nCFLAGS_y.o := -O3\n",
    );
    let append = parse_kbuild(
        "obj-y += a.o\nobj-y += b.o\nb-y := x.o\nb-y += y.o\nCFLAGS_y.o += -O2\nCFLAGS_y.o += -O3\n",
    );
    assert_ne!(set, append);
    assert_eq!(
        set,
        parse_kbuild("obj-y := b.o\nb-y := y.o\nCFLAGS_y.o := -O3\n")
    );
    // `=` expands late and `:=` at once: the operator is kept.
    assert_ne!(
        parse_kbuild("obj-y += b.o\nb-y = x.o\n"),
        parse_kbuild("obj-y += b.o\nb-y := x.o\n")
    );
    assert_ne!(
        parse_kbuild("CFLAGS_y.o = -O2\n"),
        parse_kbuild("CFLAGS_y.o := -O2\n")
    );
    assert_eq!(
        parse_kbuild("CFLAGS_y.o := -O2\nCFLAGS_y.o += -O3\n"),
        parse_kbuild("CFLAGS_y.o := -O2 -O3\n")
    );
    // `||` binds weaker than `&&`: a line with a top-level `||` is one term.
    assert_ne!(
        parse_kconfig("config A\n\tbool\n\tdepends on B || C && D\n"),
        parse_kconfig("config A\n\tbool\n\tdepends on B || C\n\tdepends on D\n")
    );
    // Only the last default may stand for a def_bool.
    assert_ne!(
        parse_kconfig("config A\n\tbool\n\tdefault B if C\n\tdefault y\n"),
        parse_kconfig("config A\n\tbool\n\tdefault y if B && C\n\tdefault y\n")
    );
}
