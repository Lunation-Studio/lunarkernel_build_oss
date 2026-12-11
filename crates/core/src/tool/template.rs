// SPDX-License-Identifier: Apache-2.0
//! The fixed text files that lunar uses at run time, under `assets/` in the
//! build repository, compiled into the binary so that lunar runs from any
//! directory and a project needs none of them. Text generated from data
//! (Kconfig, Kbuild, C glue) stays in code. The files of a new project are
//! under `templates/` ([`super::project_template`]).
//!
//! A template names its parameters as `{{name}}` (lower-case letters, digits
//! and `_`); [`render`] replaces them. Single braces are left alone, so shell
//! `${var}` needs no escaping.

use std::collections::BTreeSet;

/// The build environment image of the container runner.
pub const CONTAINERFILE: &str = include_str!("../../../../assets/Containerfile");

/// The smoke test of `lunar runner check`, run with `sh -c`; `$1` is the
/// source directory and `$2` the output directory as the runner sees them.
pub const RUNNER_CHECK: &str = include_str!("../../../../assets/runner-check.sh");

/// The start of the QEMU `/init` script, up to the first module.
/// Parameter: `serial_device`.
pub const QEMU_INIT: &str = include_str!("../../../../assets/qemu-init.sh");

/// The part of the QEMU `/init` script that loads a module set in order
/// and samples the memory before and after. Parameters: `start_parameter`,
/// `replay_file`, `order_file`, `module_dir`, `timeout_secs`.
pub const QEMU_MODULES: &str = include_str!("../../../../assets/qemu-modules.sh");

/// The Python wrapper around `make` that records the peak RSS, run with
/// `python3 -c`.
pub const RSS_WRAPPER: &str = include_str!("../../../../assets/rss-wrapper.py");

/// `template` with each `{{name}}` replaced by the value of `name` in
/// `params`.
///
/// # Panics
///
/// When the template names a parameter that `params` lacks, or `params`
/// has one the template does not name. The templates are fixed at compile
/// time and each has a test that renders it, so this is a programming
/// error.
pub fn render(template: &str, params: &[(&str, &str)]) -> String {
    let named = placeholders(template);
    let given: BTreeSet<&str> = params.iter().map(|(name, _)| *name).collect();
    assert!(
        named == given,
        "template parameters {named:?} do not match the given {given:?}"
    );
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some((start, name, end)) = next_placeholder(rest) {
        out.push_str(&rest[..start]);
        let value = params
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| *v)
            .unwrap_or_default();
        out.push_str(value);
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// The parameter names `template` uses.
pub fn placeholders(template: &str) -> BTreeSet<&str> {
    let mut names = BTreeSet::new();
    let mut rest = template;
    while let Some((_, name, end)) = next_placeholder(rest) {
        names.insert(name);
        rest = &rest[end..];
    }
    names
}

/// The first `{{name}}` in `text`: its start, the name and its end.
fn next_placeholder(text: &str) -> Option<(usize, &str, usize)> {
    let mut from = 0;
    while let Some(offset) = text[from..].find("{{") {
        let start = from + offset;
        let inner = &text[start + 2..];
        let len = inner
            .bytes()
            .take_while(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
            .count();
        if len > 0 && inner[len..].starts_with("}}") {
            return Some((start, &inner[..len], start + 2 + len + 2));
        }
        from = start + 2;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_replaces_named_parameters_only() {
        assert_eq!(
            render("a {{x}} ${y} {{x}} {z} {{ q }}", &[("x", "1")]),
            "a 1 ${y} 1 {z} {{ q }}"
        );
        assert_eq!(render("plain", &[]), "plain");
    }

    #[test]
    #[should_panic(expected = "do not match")]
    fn a_missing_parameter_panics() {
        render("{{x}} {{y}}", &[("x", "1")]);
    }

    #[test]
    #[should_panic(expected = "do not match")]
    fn an_unused_parameter_panics() {
        render("{{x}}", &[("x", "1"), ("y", "2")]);
    }

    #[test]
    fn the_templates_name_the_parameters_their_callers_pass() {
        let none: BTreeSet<&str> = BTreeSet::new();
        assert_eq!(placeholders(CONTAINERFILE), none);
        assert_eq!(placeholders(RUNNER_CHECK), none);
        assert_eq!(placeholders(RSS_WRAPPER), none);
        assert_eq!(placeholders(QEMU_INIT), BTreeSet::from(["serial_device"]));
        assert_eq!(
            placeholders(QEMU_MODULES),
            BTreeSet::from([
                "module_dir",
                "order_file",
                "replay_file",
                "start_parameter",
                "timeout_secs"
            ])
        );
    }
}
