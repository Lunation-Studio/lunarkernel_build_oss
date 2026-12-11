// SPDX-License-Identifier: Apache-2.0
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use lunar_style::{check, check_with_options, files, fix, fix_with_options};

static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

fn fixture_project() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/project")
}

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "lunar-style-test-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(path.join(".git")).unwrap();
        Self(path)
    }

    fn write(&self, name: &str, source: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, source).unwrap();
        path
    }

    fn run(&self, arguments: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_lunar-style"))
            .current_dir(&self.0)
            .args(arguments)
            .output()
            .unwrap()
    }

    fn pipeline(&self, arguments: &[&str]) -> Output {
        Command::new(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/toml-fmt.sh"))
            .current_dir(&self.0)
            .env("LUNAR_STYLE", env!("CARGO_BIN_EXE_lunar-style"))
            .args(arguments)
            .output()
            .unwrap()
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn repository_fixtures_and_profiles_preserve_values_and_converge() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let inputs = files::discover_with_options(&[
        root.join("tests/fixtures"),
        fixture_project().join("profiles"),
    ])
    .unwrap();
    assert!(inputs.len() >= 40);
    for input in inputs {
        let path = input.path;
        let source = fs::read_to_string(&path).unwrap();
        let before: toml::Table = source.parse().unwrap();
        let output = fix_with_options(&source, &input.options)
            .unwrap_or_else(|error| panic!("{}: {error:#}", path.display()));
        let after: toml::Table = output.parse().unwrap();
        assert_eq!(before, after, "{}", path.display());
        assert!(
            check_with_options(&output, &input.options)
                .unwrap()
                .is_empty(),
            "{}",
            path.display()
        );
        assert_eq!(
            fix_with_options(&output, &input.options).unwrap(),
            output,
            "{}",
            path.display()
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), source);
    }
}

#[test]
fn tombi_1_11_2_preserves_style_after_formatting_fixtures_and_profiles() {
    let Ok(version) = Command::new("tombi").arg("--version").output() else {
        return;
    };
    if !String::from_utf8_lossy(&version.stdout).contains("1.11.2") {
        return;
    }
    let temp = Temp::new();
    temp.write(
        "tombi.toml",
        "toml-version = \"v1.1.0\"\n[format.rules]\narray-bracket-space-width = 0\nkey-value-equals-sign-alignment = false\nline-width = 100\n",
    );
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let inputs = files::discover_with_options(&[
        root.join("tests/fixtures"),
        fixture_project().join("profiles"),
    ])
    .unwrap();
    let mut expected = Vec::new();
    for (index, input) in inputs.iter().enumerate() {
        let source = fs::read_to_string(&input.path).unwrap();
        let table: toml::Table = source.parse().unwrap();
        let output = fix_with_options(&source, &input.options).unwrap();
        let copy = temp.write(&format!("input/{index}.toml"), &output);
        expected.push((copy, table, input.options.clone()));
    }
    // Tombi sees a line below 100 columns; R8's final padding may exceed it.
    // Neither stage should force this array to wrap on a subsequent pass.
    let padding = format!("a = [\"{}\"]\nbbbbbbbbb = 2\n", "x".repeat(92));
    expected.push((
        temp.write("input/padding.toml", &padding),
        padding.parse().unwrap(),
        lunar_style::Options {
            align_max_padding: 8,
            ..lunar_style::Options::default()
        },
    ));
    let mut snapshot = None;
    for _ in 0..2 {
        for (path, _, options) in &expected {
            let source = fs::read_to_string(path).unwrap();
            fs::write(path, fix_with_options(&source, options).unwrap()).unwrap();
        }
        let formatted = Command::new("tombi")
            .current_dir(&temp.0)
            .args(["format", "--offline", "input"])
            .output()
            .unwrap();
        assert!(formatted.status.success(), "{formatted:?}");
        for (path, before, options) in &expected {
            let source = fs::read_to_string(path).unwrap();
            let output = fix_with_options(&source, options).unwrap();
            fs::write(path, &output).unwrap();
            let after: toml::Table = output.parse().unwrap();
            assert_eq!(*before, after, "{}", path.display());
            assert!(
                check_with_options(&output, options).unwrap().is_empty(),
                "{}:\n{output}",
                path.display()
            );
            assert_eq!(fix_with_options(&output, options).unwrap(), output);
        }
        let bytes: Vec<_> = expected
            .iter()
            .map(|(path, _, _)| fs::read(path).unwrap())
            .collect();
        if let Some(previous) = snapshot {
            assert_eq!(bytes, previous);
        }
        snapshot = Some(bytes);
    }
    let padding = fs::read_to_string(temp.0.join("input/padding.toml")).unwrap();
    assert_eq!(padding.lines().count(), 2);
    assert!(padding.lines().next().unwrap().chars().count() > 100);
}

#[test]
fn tombi_1_11_2_preserves_r7_comment_attachments_without_schema_sorting() {
    let Ok(version) = Command::new("tombi").arg("--version").output() else {
        return;
    };
    if !String::from_utf8_lossy(&version.stdout).contains("1.11.2") {
        return;
    }
    let temp = Temp::new();
    temp.write(
        "tombi.toml",
        "toml-version = \"v1.1.0\"\n[format.rules]\narray-bracket-space-width = 0\nkey-value-equals-sign-alignment = false\nline-width = 100\n",
    );
    let input = "[s]\nt = {\n  # about z\n  z = 1,\n  # about a\n  a = 2,\n}\n";
    let fixed = fix(input).unwrap();
    assert!(fixed.contains("# about a\n  a = 2,"), "{fixed}");
    let path = temp.write("input/repro.toml", &fixed);
    let formatted = Command::new("tombi")
        .current_dir(&temp.0)
        .args(["format", "--offline", "input"])
        .output()
        .unwrap();
    assert!(formatted.status.success(), "{formatted:?}");
    let source = fs::read_to_string(&path).unwrap();
    assert!(source.contains("# about a\n  a = 2,"), "{source}");
    assert!(source.contains("# about z\n  z = 1,"), "{source}");
    assert!(check(&source).unwrap().is_empty());
    assert_eq!(fix(&source).unwrap(), source);
}

#[test]
fn tombi_1_11_2_keeps_r1c_and_pattern_order_at_a_fixed_point() {
    let Ok(version) = Command::new("tombi").arg("--version").output() else {
        return;
    };
    if !String::from_utf8_lossy(&version.stdout).contains("1.11.2") {
        return;
    }
    let temp = Temp::new();
    temp.write(
        "tombi.toml",
        "toml-version = \"v1.1.0\"\n[format.rules]\narray-bracket-space-width = 0\nkey-value-equals-sign-alignment = false\nline-width = 100\n",
    );
    let cases = [
        (
            "example",
            "cond = [ { config = \"X\", on = [ \"a.c\", \"b.c\" ] } ]\n",
        ),
        ("single", "cond = [{ on = [\"a\"] }]\n"),
        (
            "recursive",
            "x = [[{ nested = { matrix = [[1], [2, 3]], values = [4] } }]]\n",
        ),
        (
            "comments",
            "x = [\n  {\n    # About z.\n    z = [\"last\"], # More about z.\n    # About a.\n    a = [\"first\", # About first.\n      # About second.\n      \"second\"],\n  },\n]\n",
        ),
        (
            "headers",
            "[[cond]]\non = [\"a\"]\n[cond.child]\nmore = [[1]]\n",
        ),
        (
            "pattern",
            "a = 1\n# About pattern.\npattern = \"p\"\nkernels = []\nkind = \"k\"\nname = \"n\"\nx = [{ a = 2, pattern = \"q\", values = [3] }]\n",
        ),
        (
            "config",
            "z = [{ z = [1], pattern = \"p\", a = [2] }]\na = 3\n",
        ),
    ];
    let mut expected = Vec::new();
    for (name, source) in cases {
        let path = temp.write(&format!("input/{name}.toml"), source);
        expected.push((path, source.parse::<toml::Table>().unwrap()));
    }
    let mut snapshot = None;
    for round in 0..2 {
        let fixed = temp.run(&["fix", "input"]);
        assert!(fixed.status.success(), "{fixed:?}");
        let formatted = Command::new("tombi")
            .current_dir(&temp.0)
            .args(["format", "--offline", "input"])
            .output()
            .unwrap();
        assert!(formatted.status.success(), "{formatted:?}");
        let fixed = temp.run(&["fix", "input"]);
        assert!(fixed.status.success(), "{fixed:?}");
        let checked = temp.run(&["check", "--json", "input"]);
        assert!(checked.status.success(), "{checked:?}");
        assert_eq!(checked.stdout, b"[]\n");
        for (path, before) in &expected {
            let source = fs::read_to_string(path).unwrap();
            assert_eq!(*before, source.parse::<toml::Table>().unwrap());
            let input = files::discover_with_options(std::slice::from_ref(path)).unwrap();
            assert_eq!(
                fix_with_options(&source, &input[0].options).unwrap(),
                source,
                "{} in round {round}",
                path.display()
            );
        }
        let bytes: Vec<_> = expected
            .iter()
            .map(|(path, _)| fs::read(path).unwrap())
            .collect();
        if let Some(previous) = snapshot {
            assert_eq!(bytes, previous);
        }
        snapshot = Some(bytes);
    }
    let comments = fs::read_to_string(temp.0.join("input/comments.toml")).unwrap();
    assert!(
        comments.contains("# About first.\n      \"first\","),
        "{comments}"
    );
    assert!(
        comments.contains("# About second.\n      \"second\","),
        "{comments}"
    );
    assert!(
        comments.contains("# About z.\n    # More about z.\n    z = ["),
        "{comments}"
    );
    let ordered = fs::read_to_string(temp.0.join("input/config.toml")).unwrap();
    let keys: Vec<_> = ordered
        .lines()
        .filter_map(|line| line.split_once('=').map(|(key, _)| key.trim()))
        .collect();
    assert_eq!(keys, ["z", "z", "pattern", "a", "a"]);
}

#[test]
fn cli_check_fix_json_and_default_directory() {
    let temp = Temp::new();
    let path = temp.write(
        "sample.toml",
        "x = { name = 'demo', value = 0xFF } # Keep.\n",
    );
    let result = temp.run(&["check", "--json"]);
    assert_eq!(result.status.code(), Some(3));
    let json = String::from_utf8(result.stdout).unwrap();
    assert!(json.starts_with("[{\"path\":"));
    assert!(json.contains("\"line\":1,\"column\":5,\"rule\":\"R1\""));
    assert!(json.contains("\"message\":"));
    assert!(json.ends_with("]\n"));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "x = { name = 'demo', value = 0xFF } # Keep.\n"
    );

    let result = temp.run(&["fix", "sample.toml"]);
    assert_eq!(result.status.code(), Some(0), "{:?}", result);
    let output = fs::read_to_string(&path).unwrap();
    assert!(output.starts_with("# Keep.\n[x]\n"), "{output}");
    let result = temp.run(&["--json", "check", "sample.toml", "."]);
    assert_eq!(result.status.code(), Some(0));
    assert_eq!(result.stdout, b"[]\n");
    assert_eq!(temp.run(&["fix"]).status.code(), Some(0));
    assert_eq!(fs::read_to_string(&path).unwrap(), output);
}

#[test]
fn discovery_excludes_tombi_and_tool_exclusions_and_git() {
    let temp = Temp::new();
    temp.write(
        "tombi.toml",
        "toml-version = \"v1.1.0\"\n\n[files]\nexclude = [\n  \"**/Cargo.toml\",\n  \"target/**\",\n]\n\n[format]\nrules = {\n  line-width = 100,\n}\n",
    );
    temp.write("Cargo.toml", "not TOML");
    temp.write("nested/Cargo.toml", "not TOML");
    temp.write(".git/hidden.toml", "not TOML");
    temp.write("target/hidden.toml", "not TOML");
    temp.write("target/debug/hidden.toml", "not TOML");
    temp.write("generated/nested/skip.toml", "not TOML");
    temp.write("generated/skip.toml", "not TOML");
    temp.write(".lunar-style.toml", "exclude = [\"generated/**/*.toml\"]\n");
    let included = temp.write("nested/keep.toml", "x = 1\n");
    // Only the build directory at the root is excluded, as tombi.toml says.
    let nested_target = temp.write("nested/target/keep.toml", "x = 1\n");
    let paths =
        files::discover(&[temp.0.clone(), included.clone(), temp.0.join("Cargo.toml")]).unwrap();
    assert_eq!(
        paths,
        vec![included.clone(), nested_target, temp.0.join("tombi.toml")]
    );
    assert_eq!(temp.run(&["check"]).status.code(), Some(0));
    assert_eq!(
        temp.run(&["check", ".git", "target", "target/hidden.toml"])
            .status
            .code(),
        Some(0)
    );

    // Root configuration is still found when invoked from a nested directory.
    let result = Command::new(env!("CARGO_BIN_EXE_lunar-style"))
        .current_dir(included.parent().unwrap())
        .args(["check", "../generated"])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(0), "{result:?}");
}

#[test]
fn without_tombi_exclusions_the_built_in_ones_apply() {
    let temp = Temp::new();
    temp.write("Cargo.toml", "not TOML");
    temp.write("nested/Cargo.toml", "not TOML");
    temp.write("target/x.toml", "not TOML");
    temp.write("nested/target/x.toml", "not TOML");
    let included = temp.write("keep.toml", "x = 1\n");
    // No tombi.toml, then a tombi.toml without [files] exclude.
    for config in [
        None,
        Some("toml-version = \"v1.1.0\"\n\n[files]\ninclude = [\"**/*.toml\"]\n"),
    ] {
        let mut expected = vec![included.clone()];
        if let Some(config) = config {
            expected.push(temp.write("tombi.toml", config));
        }
        assert_eq!(
            files::discover(std::slice::from_ref(&temp.0)).unwrap(),
            expected
        );
        assert_eq!(
            temp.run(&["check", ".", "Cargo.toml", "target/x.toml", "nested/target"])
                .status
                .code(),
            Some(0)
        );
    }
    for config in [
        "files = 1\n",
        "[files]\nexclude = \"Cargo.toml\"\n",
        "[files]\nexclude = [1]\n",
        "[files]\nexclude = [\"../outside\"]\n",
        "[files\n",
    ] {
        temp.write("tombi.toml", config);
        assert_eq!(temp.run(&["check"]).status.code(), Some(4), "{config}");
    }
}

#[test]
fn cli_distinguishes_usage_configuration_and_input_errors() {
    let temp = Temp::new();
    for arguments in [&[][..], &["unknown"][..], &["check", "--unknown"][..]] {
        assert_eq!(temp.run(arguments).status.code(), Some(4));
    }
    assert_eq!(temp.run(&["--help"]).status.code(), Some(0));
    assert_eq!(temp.run(&["check", "missing.toml"]).status.code(), Some(1));
    let invalid = temp.write("invalid.toml", "x = [\n");
    assert_eq!(temp.run(&["check"]).status.code(), Some(1));
    assert_eq!(temp.run(&["fix"]).status.code(), Some(1));
    assert_eq!(fs::read_to_string(invalid).unwrap(), "x = [\n");
    for config in [
        "exclude = 1\n",
        "exclude = [1]\n",
        "exclude = [\"[\"]\n",
        "keep_order_files = 1\n",
        "keep_order_files = [1]\n",
        "keep_order_files = [\"[\"]\n",
        "keep_order_files = [\"../outside.toml\"]\n",
        "keep_order_keys = 1\n",
        "keep_order_keys = [1]\n",
        "align_max_padding = -1\n",
        "align_max_padding = 1.5\n",
        "align_max_padding = true\n",
        "align_max_padding = [8]\n",
        "align_max_padding = \"8\"\n",
        "inline_array_keys = true\n",
        "inline_array_keys = [\"range\", 1]\n",
        "unknown = []\n",
        "not TOML",
    ] {
        temp.write(".lunar-style.toml", config);
        assert_eq!(temp.run(&["check"]).status.code(), Some(4), "{config}");
    }
}

#[test]
fn cli_default_file_exceptions_keep_order_at_every_level_and_still_fix_layout() {
    let temp = Temp::new();
    let source = "z = { z = 1, a = 2 }\na = 3\n[ordinary]\nz = 4\na = 5\n";
    let root = temp.write("config.toml", source);
    let nested = temp.write("nested/config.toml", source);
    let ordinary = temp.write("manifest.toml", source);
    let result = temp.run(&["check", "--json", "config.toml", "nested/config.toml"]);
    assert_eq!(result.status.code(), Some(3));
    assert!(!String::from_utf8(result.stdout).unwrap().contains("R7"));
    let result = temp.run(&["check", "--json", "manifest.toml"]);
    assert_eq!(result.status.code(), Some(3));
    assert!(String::from_utf8(result.stdout).unwrap().contains("R7"));
    let result = temp.run(&["fix"]);
    assert_eq!(result.status.code(), Some(0), "{result:?}");
    let expected = "a = 3\n\n[z]\nz = 1\na = 2\n\n[ordinary]\nz = 4\na = 5\n";
    assert_eq!(fs::read_to_string(&root).unwrap(), expected);
    assert_eq!(fs::read_to_string(&nested).unwrap(), expected);
    let sorted = fs::read_to_string(&ordinary).unwrap();
    assert!(
        sorted.starts_with("a = 3\n\n[z]\na = 2\nz = 1\n"),
        "{sorted}"
    );
    assert!(sorted.contains("[ordinary]\na = 5\nz = 4\n"), "{sorted}");
    assert_eq!(temp.run(&["check"]).status.code(), Some(0));
    assert_eq!(temp.run(&["fix"]).status.code(), Some(0));
    assert_eq!(fs::read_to_string(&root).unwrap(), expected);
    assert_eq!(fs::read_to_string(&nested).unwrap(), expected);
    assert_eq!(fs::read_to_string(&ordinary).unwrap(), sorted);
}

#[test]
fn cli_custom_ordering_configuration_is_found_from_nested_directories() {
    let temp = Temp::new();
    temp.write(
        ".lunar-style.toml",
        "keep_order_files = [\"ordered/**/*.toml\"]\nkeep_order_keys = [\"steps\"]\n",
    );
    let ordered = temp.write("ordered/deep/sequence.toml", "z = 1\na = 2\n");
    let config = temp.write("nested/config.toml", "z = 1\na = 2\n");
    let keys = temp.write(
        "nested/keys.toml",
        "[steps]\nz = { z = 1, a = 2 }\na = 3\n[preset]\nz = 4\na = 5\n",
    );
    let result = Command::new(env!("CARGO_BIN_EXE_lunar-style"))
        .current_dir(temp.0.join("nested"))
        .args(["fix", ".", "../ordered"])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(0), "{result:?}");
    assert_eq!(fs::read_to_string(ordered).unwrap(), "z = 1\na = 2\n");
    assert_eq!(fs::read_to_string(config).unwrap(), "a = 2\nz = 1\n");
    assert_eq!(
        fs::read_to_string(keys).unwrap(),
        "[steps]\nz = {\n  z = 1,\n  a = 2,\n}\na = 3\n\n[preset]\na = 5\nz = 4\n"
    );
    assert_eq!(temp.run(&["check"]).status.code(), Some(0));
}

#[test]
fn cli_empty_ordering_exceptions_disable_both_defaults() {
    let temp = Temp::new();
    temp.write(
        ".lunar-style.toml",
        "keep_order_files = []\nkeep_order_keys = []\n",
    );
    let path = temp.write("config.toml", "z = 1\na = 2\n[preset]\nz = 3\na = 4\n");
    assert_eq!(temp.run(&["check"]).status.code(), Some(3));
    assert_eq!(temp.run(&["fix"]).status.code(), Some(0));
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        "a = 2\nz = 1\n\n[preset]\na = 4\nz = 3\n"
    );
    assert_eq!(temp.run(&["check"]).status.code(), Some(0));
}

#[test]
fn cli_ordering_policies_are_resolved_per_repository() {
    let first = Temp::new();
    let second = Temp::new();
    first.write(".lunar-style.toml", "keep_order_files = [\"**/*.toml\"]\n");
    second.write(".lunar-style.toml", "keep_order_files = []\n");
    let first_path = first.write("config.toml", "z = 1\na = 2\n");
    let second_path = second.write("config.toml", "z = 1\na = 2\n");
    let result = first.run(&[
        "fix",
        first_path.to_str().unwrap(),
        second_path.to_str().unwrap(),
    ]);
    assert_eq!(result.status.code(), Some(0), "{result:?}");
    assert_eq!(fs::read_to_string(first_path).unwrap(), "z = 1\na = 2\n");
    assert_eq!(fs::read_to_string(second_path).unwrap(), "a = 2\nz = 1\n");
}

#[test]
fn discovery_accepts_multiple_files_and_deduplicates_paths() {
    let temp = Temp::new();
    temp.write("a.toml", "x = 0xFF\n");
    temp.write("nested/b.toml", "x = 'text'\n");
    temp.write("ignore.txt", "not TOML");
    let result = temp.run(&["check", "a.toml", ".", "nested"]);
    assert_eq!(result.status.code(), Some(3));
    assert_eq!(String::from_utf8(result.stdout).unwrap().lines().count(), 2);
}

#[cfg(unix)]
#[test]
fn directory_symlinks_do_not_recurse_or_escape_the_input() {
    let temp = Temp::new();
    temp.write("a.toml", "x = 1\n");
    std::os::unix::fs::symlink(&temp.0, temp.0.join("loop")).unwrap();
    assert_eq!(
        files::discover(std::slice::from_ref(&temp.0))
            .unwrap()
            .len(),
        1
    );
    assert_eq!(temp.run(&["check"]).status.code(), Some(0));
}

#[test]
fn cli_alignment_thresholds_are_resolved_per_repository() {
    let first = Temp::new();
    let second = Temp::new();
    let third = Temp::new();
    first.write(".lunar-style.toml", "align_max_padding = 0\n");
    second.write(".lunar-style.toml", "align_max_padding = 2\n");
    third.write(".lunar-style.toml", "align_max_padding = 8\n");
    let source = "a=1\nbbb=2\ncccc=3\n";
    let paths = [
        first.write("nested/a.toml", source),
        second.write("nested/b.toml", source),
        third.write("nested/c.toml", source),
    ];
    let result = Command::new(env!("CARGO_BIN_EXE_lunar-style"))
        .current_dir(first.0.join("nested"))
        .args([
            "fix",
            paths[0].to_str().unwrap(),
            paths[1].to_str().unwrap(),
            paths[2].to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    for (path, expected) in paths.iter().zip([
        "a = 1\nbbb = 2\ncccc = 3\n",
        "a   = 1\nbbb = 2\ncccc = 3\n",
        "a    = 1\nbbb  = 2\ncccc = 3\n",
    ]) {
        assert_eq!(fs::read_to_string(path).unwrap(), expected);
    }
}

#[test]
fn cli_inline_array_keys_replace_defaults_and_allow_an_empty_list() {
    let temp = Temp::new();
    let source = "authors = [1, 2]\nmeta.\"ch\\u006fices\" = [3, 4]\n";
    let path = temp.write("nested/input.toml", source);
    for (policy, expected) in [
        (
            "inline_array_keys = [\"choices\"]\n",
            "authors = [\n  1,\n  2,\n]\n\n[meta]\n\"ch\\u006fices\" = [3, 4]\n",
        ),
        (
            "inline_array_keys = []\n",
            "authors = [\n  1,\n  2,\n]\n\n[meta]\n\"ch\\u006fices\" = [\n  3,\n  4,\n]\n",
        ),
    ] {
        temp.write(".lunar-style.toml", policy);
        fs::write(&path, source).unwrap();
        let findings = temp.run(&["check", "nested"]);
        assert_eq!(findings.status.code(), Some(3), "{findings:?}");
        let diagnostics = String::from_utf8(findings.stdout).unwrap();
        assert_eq!(
            diagnostics.matches(" R9 ").count(),
            if policy.contains("choices") { 1 } else { 2 }
        );
        let fixed = temp.run(&["fix", "nested"]);
        assert!(fixed.status.success(), "{fixed:?}");
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        assert!(temp.run(&["check", "nested"]).status.success());
    }
}

#[test]
fn tombi_1_11_2_keeps_r9_at_a_fixed_point() {
    let Ok(version) = Command::new("tombi").arg("--version").output() else {
        return;
    };
    if !String::from_utf8_lossy(&version.stdout).contains("1.11.2") {
        return;
    }
    let temp = Temp::new();
    temp.write("tombi.toml", include_str!("../../../tombi.toml"));
    temp.write(".lunar-style.toml", "inline_array_keys = [\"choices\"]\n");
    let long = "x".repeat(93);
    let source = format!(
        "choices = [\n  1,\n  2,\n]\nempty = [ ]\nlong = [\"{long}\"]\nmatrix = [[1, 2], [3]]\nsingle = [ # keep inside\n  \"lunar\",\n]\nshort = [\n  \"lunar\",\n]\n"
    );
    let path = temp.write("input.toml", &source);
    let expected = format!(
        "choices = [1, 2]\nempty = []\nlong = [\n  \"{long}\",\n]\nmatrix = [\n  [\n    1,\n    2,\n  ],\n  [3],\n]\nshort = [\"lunar\"]\nsingle = [\n  # keep inside\n  \"lunar\",\n]\n"
    );
    for _ in 0..2 {
        let fixed = temp.pipeline(&["input.toml"]);
        assert!(fixed.status.success(), "{fixed:?}");
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        assert!(temp.run(&["check", "input.toml"]).status.success());
    }
    assert_eq!(
        source.parse::<toml::Table>().unwrap(),
        expected.parse::<toml::Table>().unwrap()
    );
}

#[test]
fn pipeline_wrapper_checks_copies_and_preserves_configuration_and_exclusions() {
    let Ok(version) = Command::new("tombi").arg("--version").output() else {
        return;
    };
    if !String::from_utf8_lossy(&version.stdout).contains("1.11.2") {
        return;
    }
    let temp = Temp::new();
    temp.write(
        "tombi.toml",
        "toml-version = \"v1.1.0\"\n[files]\nexclude = [\"**/Cargo.toml\", \"**/generated/**\"]\n[format.rules]\narray-bracket-space-width = 0\nkey-value-equals-sign-alignment = false\nline-width = 100\n",
    );
    temp.write(
        ".lunar-style.toml",
        "align_max_padding = 2\nkeep_order_files = [\"input/**\"]\nexclude = [\"input/generated/**\"]\n",
    );
    let source = "zzzzz=1\na=2\narray=[1,2]\n";
    let path = temp.write("input/with space.toml", source);
    let cargo = temp.write("input/Cargo.toml", "invalid TOML");
    let excluded = temp.write("input/generated/skip.toml", "invalid TOML");
    let result = temp.pipeline(&[
        "--check",
        "--tombi",
        "tombi",
        "input",
        "input/with space.toml",
    ]);
    assert_eq!(result.status.code(), Some(3), "{result:?}");
    assert_eq!(
        String::from_utf8(result.stdout).unwrap(),
        format!("Would reformat: {}\n", path.display())
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), source);
    assert!(temp.pipeline(&["input"]).status.success());
    let output = fs::read_to_string(&path).unwrap();
    assert_eq!(output, "zzzzz = 1\na = 2\narray = [\n  1,\n  2,\n]\n");
    assert_eq!(
        source.parse::<toml::Table>().unwrap(),
        output.parse::<toml::Table>().unwrap()
    );
    assert!(temp.pipeline(&["--check", "input"]).status.success());
    assert!(temp.pipeline(&["input"]).status.success());
    assert_eq!(fs::read_to_string(path).unwrap(), output);
    for path in [cargo, excluded] {
        assert_eq!(fs::read_to_string(path).unwrap(), "invalid TOML");
    }
    // Run from below the root, with a second repository and a different policy.
    let other = Temp::new();
    let other_path = other.write("other.toml", "a=1\nbbbb=2\n");
    let result = Command::new(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/toml-fmt.sh"))
        .current_dir(temp.0.join("input"))
        .env("LUNAR_STYLE", env!("CARGO_BIN_EXE_lunar-style"))
        .args(["--check", "with space.toml", other_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(3), "{result:?}");
    assert_eq!(fs::read_to_string(other_path).unwrap(), "a=1\nbbbb=2\n");
}

#[cfg(unix)]
#[test]
fn pipeline_wrapper_maps_tool_errors_without_touching_checked_inputs() {
    use std::os::unix::fs::PermissionsExt;

    let temp = Temp::new();
    let path = temp.write("input.toml", "x = { z = 1, a = 2 }\n");
    // A tool returning the same status as a style finding is still a tool error.
    let failing = temp.write("failing-tombi", "#!/bin/sh\nexit 3\n");
    fs::set_permissions(&failing, fs::Permissions::from_mode(0o755)).unwrap();
    let result = temp.pipeline(&[
        "--check",
        "--tombi",
        failing.to_str().unwrap(),
        "input.toml",
    ]);
    assert_eq!(result.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&result.stderr).contains("exited 3"));
    // A missing tool exits 127 with the marker that `lunar check --all` reads.
    let result = temp.pipeline(&["--check", "--tombi", "missing-tombi-binary", "input.toml"]);
    assert_eq!(result.status.code(), Some(127));
    assert!(String::from_utf8_lossy(&result.stderr).contains("missing tool: missing-tombi-binary"));
    temp.write("invalid.toml", "x = [\n");
    let result = temp.pipeline(&["--check", "--tombi", "/bin/false", "invalid.toml"]);
    assert_eq!(result.status.code(), Some(1));
    assert_eq!(fs::read_to_string(path).unwrap(), "x = { z = 1, a = 2 }\n");
}

#[test]
fn check_reports_root_tables_and_dotted_keys_and_the_pipeline_fixes_them() {
    let temp = Temp::new();
    let source = "name = \"Demo\"\nlicense = {\n  spdx = \"GPL-2.0-only\",\n}\nschema = 2\n\n[support]\nmodes.default = \"builtin\"\n";
    let path = temp.write("manifest.toml", source);
    let result = temp.run(&["check", "manifest.toml"]);
    assert_eq!(result.status.code(), Some(3), "{result:?}");
    let diagnostics = String::from_utf8(result.stdout).unwrap();
    assert!(diagnostics.contains(":2:1: R11 "), "{diagnostics}");
    assert!(diagnostics.contains(":8:1: R12 "), "{diagnostics}");
    assert_eq!(fs::read_to_string(&path).unwrap(), source);
    let expected = "name = \"Demo\"\nschema = 2\n\n[license]\nspdx = \"GPL-2.0-only\"\n\n[support]\nmodes = {\n  default = \"builtin\",\n}\n";
    // lunar-style fix alone needs no tombi.
    let fixed = temp.write("fixed/manifest.toml", source);
    assert_eq!(
        temp.run(&["fix", "fixed/manifest.toml"]).status.code(),
        Some(0)
    );
    assert_eq!(fs::read_to_string(&fixed).unwrap(), expected);
    let Ok(version) = Command::new("tombi").arg("--version").output() else {
        return;
    };
    if !String::from_utf8_lossy(&version.stdout).contains("1.11.2") {
        return;
    }
    temp.write(
        "tombi.toml",
        "toml-version = \"v1.1.0\"\n[format.rules]\narray-bracket-space-width = 0\nkey-value-equals-sign-alignment = false\nline-width = 100\n",
    );
    let result = temp.pipeline(&["--check", "manifest.toml"]);
    assert_eq!(result.status.code(), Some(3), "{result:?}");
    assert_eq!(
        String::from_utf8(result.stdout).unwrap(),
        format!("Would reformat: {}\n", path.display())
    );
    assert!(temp.pipeline(&["manifest.toml"]).status.success());
    assert_eq!(fs::read_to_string(&path).unwrap(), expected);
    assert!(
        temp.pipeline(&["--check", "manifest.toml"])
            .status
            .success()
    );
}
