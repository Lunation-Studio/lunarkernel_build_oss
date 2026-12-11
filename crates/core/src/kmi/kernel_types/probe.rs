// SPDX-License-Identifier: Apache-2.0
//! The probe: the feature's formal bindgen command, as kbuild saved it in its `.cmd`
//! file, made recursive over the roots and stopped at the types that the lunar crate and
//! the including Rust module provide.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};

use crate::build::manifest::objects::FFI_BINDINGS_OUTPUT;

/// The directory of the kernel output tree that holds the probes, one subdirectory per
/// feature.
pub const PROBE_DIR: &str = ".lunar-kernel-types";
/// The longest regular expression one argument carries; Linux refuses an argument of
/// 128 KiB or more.
const MAX_ARGUMENT: usize = 60_000;
use super::NO_MATCH as NOTHING;

/// The target and command of a feature's bindgen output from its `savedcmd_<target>`
/// (or `cmd_<target>` on older kernels) line. The command must run bindgen and has
/// make's escapes undone.
pub(super) fn saved_command(text: &str) -> Result<(&Path, String)> {
    let suffix = format!("/{FFI_BINDINGS_OUTPUT}");
    let Some((target, value)) = text.lines().find_map(|line| {
        let rest = line
            .strip_prefix("savedcmd_")
            .or_else(|| line.strip_prefix("cmd_"))?;
        let (name, value) = rest.split_once(" := ")?;
        (name == FFI_BINDINGS_OUTPUT || name.ends_with(&suffix))
            .then(|| (Path::new(name), value.trim()))
    }) else {
        bail!("it has no savedcmd_ or cmd_ line for {FFI_BINDINGS_OUTPUT}");
    };
    let program = value.split([' ', '\t']).next().unwrap_or_default();
    if program.rsplit('/').next() != Some("bindgen") {
        bail!("its command runs {program:?}, not bindgen");
    }
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(c) = rest.chars().next() {
        if let Some(after) = rest.strip_prefix("$$") {
            out.push('$');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("$(pound)") {
            out.push('#');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("\\#") {
            out.push('#');
            rest = after;
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    Ok((target, out))
}

/// The host directory make ran in, inferred from the command file and its target.
pub(super) fn workdir(target: &Path, cmd: &Path, out: &Path) -> Result<PathBuf> {
    if target.is_absolute() {
        return Ok(out.to_path_buf());
    }
    let target_dir = target
        .parent()
        .context("the bindgen target has no parent")?;
    let cmd_dir = cmd.parent().context("the command file has no parent")?;
    let mut prefix = cmd_dir.components();
    for component in target_dir.components().rev() {
        ensure!(
            prefix.next_back() == Some(component),
            "the bindgen target directory {} does not match the end of the command file directory {}",
            target_dir.display(),
            cmd_dir.display(),
        );
    }
    Ok(prefix.as_path().to_path_buf())
}

/// The words of the simple shell command `command`: blanks separate them, single quotes
/// keep everything, double quotes keep everything but `\` before `$`, `` ` ``, `"`,
/// `\` or a newline, and `\` outside quotes keeps the next character. A character that
/// would make it more than one simple command or expand something is refused.
pub(super) fn shell_split(command: &str) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' => {
                if let Some(w) = word.take() {
                    words.push(w);
                }
            }
            '\'' => {
                let w = word.get_or_insert_with(String::new);
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => w.push(c),
                        None => bail!("unterminated single quote"),
                    }
                }
            }
            '"' => {
                let w = word.get_or_insert_with(String::new);
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(c @ ('$' | '`' | '"' | '\\' | '\n')) => w.push(c),
                            Some(c) => {
                                w.push('\\');
                                w.push(c);
                            }
                            None => bail!("unterminated double quote"),
                        },
                        Some(c @ ('$' | '`')) => bail!("{c:?} in double quotes"),
                        Some(c) => w.push(c),
                        None => bail!("unterminated double quote"),
                    }
                }
            }
            '\\' => {
                let Some(next) = chars.next() else {
                    bail!("a backslash at the end");
                };
                word.get_or_insert_with(String::new).push(next);
            }
            '$' | '`' | ';' | '|' | '&' | '<' | '>' | '(' | ')' | '*' | '?' | '[' | '~' => {
                bail!("{c:?} outside quotes; the command is not one simple command");
            }
            c => word.get_or_insert_with(String::new).push(c),
        }
    }
    if let Some(w) = word {
        words.push(w);
    }
    Ok(words)
}

/// `names` joined with `|` into arguments of at most [`MAX_ARGUMENT`] bytes. The names
/// are C identifiers, which need no escape in a regular expression.
fn chunks(names: &BTreeSet<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in names {
        match out.last_mut() {
            Some(last) if last.len() + 1 + name.len() <= MAX_ARGUMENT => {
                last.push('|');
                last.push_str(name);
            }
            _ => out.push(name.clone()),
        }
    }
    out
}

/// The probe of the formal bindgen command `argv`: recursive, generating types,
/// variables and functions, with the types `allowlist` instead of the formal ones (the
/// variables and functions stay), blocking and keeping opaque the types `block` (a
/// blocklisted type alone would still be walked through), writing `output` and the
/// dependency file `depfile` instead of the formal ones.
pub(super) fn rewrite(
    argv: &[String],
    allowlist: &BTreeSet<String>,
    block: &BTreeSet<String>,
    output: &str,
    depfile: &str,
) -> Result<Vec<String>> {
    let Some(end) = argv.iter().position(|a| a == "--") else {
        bail!("the bindgen command has no -- before the compiler flags");
    };
    let mut out = Vec::new();
    let mut i = 0;
    let mut wrote_output = false;
    while i < end {
        let arg = argv[i].as_str();
        match arg {
            "--no-recursive-allowlist" => i += 1,
            "--allowlist-type" => i += 2,
            "--generate" => {
                out.extend(["--generate".to_string(), "types,vars,functions".to_string()]);
                i += 2;
            }
            "-o" | "--output" => {
                out.extend(["-o".to_string(), output.to_string()]);
                wrote_output = true;
                i += 2;
            }
            _ => {
                out.push(arg.to_string());
                i += 1;
            }
        }
    }
    if i > end {
        bail!("the bindgen command ends an option without its value before --");
    }
    if !wrote_output {
        bail!("the bindgen command has no -o");
    }
    let allowlist = if allowlist.is_empty() {
        BTreeSet::from([NOTHING.to_string()])
    } else {
        allowlist.clone()
    };
    for chunk in chunks(&allowlist) {
        out.extend(["--allowlist-type".to_string(), chunk]);
    }
    for chunk in chunks(block) {
        out.extend([
            "--blocklist-type".to_string(),
            chunk.clone(),
            "--opaque-type".to_string(),
            chunk,
        ]);
    }
    for arg in &argv[end..] {
        if arg.starts_with("-Wp,-MMD,") || arg.starts_with("-Wp,-MD,") {
            out.push(format!("-Wp,-MMD,{depfile}"));
        } else {
            out.push(arg.clone());
        }
    }
    Ok(out)
}

/// The shell script that runs `argv`.
pub(super) fn script(argv: &[String]) -> String {
    format!(
        "#!/bin/sh\n# {}\nexec {}\n",
        crate::infra::generated::BUILD_MARKER,
        crate::infra::progress::shell_words(argv)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| (*n).to_string()).collect()
    }

    #[test]
    fn the_saved_command_is_unescaped() {
        let text = "savedcmd_lunar/x/ffi/ffi_bindings_generated.rs := bindgen a.h -o x.rs -- -DA='\"$$x\"' -DB=$(pound) -DC=\\#\n\
                    source_x := y\n";
        assert_eq!(
            saved_command(text).unwrap(),
            (
                Path::new("lunar/x/ffi/ffi_bindings_generated.rs"),
                "bindgen a.h -o x.rs -- -DA='\"$x\"' -DB=# -DC=#".to_string(),
            )
        );
        assert_eq!(
            saved_command("cmd_/a/ffi/ffi_bindings_generated.rs := /p/bindgen y\n").unwrap(),
            (
                Path::new("/a/ffi/ffi_bindings_generated.rs"),
                "/p/bindgen y".to_string(),
            )
        );
        assert!(saved_command("deps_x := \\\n").is_err());
        // Only the command of the bindgen output, and only one that runs bindgen.
        assert!(saved_command("savedcmd_a/x.o := bindgen y\n").is_err());
        assert!(saved_command("savedcmd_a/ffi/ffi_bindings_generated.rs := sh -c y\n").is_err());
    }

    #[test]
    fn a_relative_module_target_uses_the_module_directory() {
        for boundary in ["ffi", "common/ffi"] {
            let target = Path::new(boundary).join(FFI_BINDINGS_OUTPUT);
            let cmd = Path::new("/build/modules/oems/demo")
                .join(boundary)
                .join(".ffi_bindings_generated.rs.cmd");
            assert_eq!(
                workdir(&target, &cmd, Path::new("/build/out")).unwrap(),
                Path::new("/build/modules/oems/demo"),
            );
        }
    }

    #[test]
    fn an_in_tree_target_uses_the_output_tree() {
        let target = Path::new("lunar/sched/demo/ffi/ffi_bindings_generated.rs");
        let cmd = Path::new("/build/out/lunar/sched/demo/ffi/.ffi_bindings_generated.rs.cmd");
        let out = Path::new("/build/out");
        assert_eq!(workdir(target, cmd, out).unwrap(), out);
    }

    #[test]
    fn an_absolute_target_uses_the_output_tree() {
        let target = Path::new("/modules/demo/ffi/ffi_bindings_generated.rs");
        let cmd = Path::new("/build/modules/demo/ffi/.ffi_bindings_generated.rs.cmd");
        let out = Path::new("/build/out");
        assert_eq!(workdir(target, cmd, out).unwrap(), out);
    }

    #[test]
    fn a_relative_target_must_match_the_command_file_directory_suffix() {
        let target = Path::new("lunar/sched/other/ffi/ffi_bindings_generated.rs");
        let cmd = Path::new("/build/out/lunar/sched/demo/ffi/.ffi_bindings_generated.rs.cmd");
        let err = workdir(target, cmd, Path::new("/build/out")).unwrap_err();
        assert!(err.to_string().contains(
            "lunar/sched/other/ffi does not match the end of the command file directory /build/out/lunar/sched/demo/ffi"
        ));
    }

    #[test]
    fn shell_words_are_split_like_sh() {
        assert_eq!(
            shell_split("bindgen  'a b' \"c\\\"d\" e\\ f -DX='\"y\"' ''").unwrap(),
            ["bindgen", "a b", "c\"d", "e f", "-DX=\"y\"", ""]
        );
        for bad in ["a; b", "a $(b)", "a | b", "'open", "\"$x\"", "a > b"] {
            assert!(shell_split(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_probe_is_recursive_over_the_roots_and_blocks_the_provided_types() {
        let argv: Vec<String> =
            "bindgen h.h --use-core --no-recursive-allowlist --generate types,functions \
             --allowlist-type a|b --allowlist-function f -o lunar/x/ffi/ffi_bindings_generated.rs \
             -- -Wp,-MMD,lunar/x/ffi/.ffi_bindings_generated.rs.d -I./include"
                .split(' ')
                .map(str::to_string)
                .collect();
        let probe = rewrite(
            &argv,
            &set(&["r1", "r2"]),
            &set(&["task_struct", "rq"]),
            "p/probe.rs",
            "p/probe.d",
        )
        .unwrap();
        assert_eq!(
            probe.join(" "),
            "bindgen h.h --use-core --generate types,vars,functions --allowlist-function f -o p/probe.rs \
             --allowlist-type r1|r2 --blocklist-type rq|task_struct --opaque-type rq|task_struct \
             -- -Wp,-MMD,p/probe.d -I./include"
        );
        // Without a root, the allowlist matches nothing rather than everything.
        let probe = rewrite(&argv, &BTreeSet::new(), &BTreeSet::new(), "p.rs", "p.d").unwrap();
        assert!(
            probe
                .join(" ")
                .contains(&format!("--allowlist-type {NOTHING} --"))
        );
        let no_dashes: Vec<String> = argv.iter().take(5).cloned().collect();
        assert!(
            rewrite(
                &no_dashes,
                &BTreeSet::new(),
                &BTreeSet::new(),
                "p.rs",
                "p.d"
            )
            .is_err()
        );
    }

    #[test]
    fn long_regular_expressions_come_in_chunks() {
        let names: BTreeSet<String> = (0..20_000).map(|i| format!("type_{i:05}")).collect();
        let parts = chunks(&names);
        assert!(parts.len() > 1);
        assert!(parts.iter().all(|p| p.len() <= MAX_ARGUMENT));
        let back: BTreeSet<String> = parts
            .iter()
            .flat_map(|p| p.split('|').map(str::to_string))
            .collect();
        assert_eq!(back, names);
        let text = script(&["bindgen".to_string(), "a|b".to_string()]);
        assert!(text.ends_with("exec bindgen 'a|b'\n"), "{text}");
    }
}
