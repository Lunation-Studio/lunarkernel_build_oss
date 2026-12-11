// SPDX-License-Identifier: Apache-2.0
//! The development tools that `scripts/fmt.sh` (in both repositories) and
//! the pin check need. Builds do not need them, contributors do: `lunar
//! doctor` probes them, and `lunar check --all` turns a script's
//! `missing tool: <name>` line into a `tool.missing` problem with the hint
//! from here.

use std::process::Command;

use crate::infra::doctor::{CheckLevel, DoctorCheck};

/// The tombi release that formats every TOML file; another release formats
/// differently. CI installs the same one.
pub const TOMBI_VERSION: &str = "1.11.2";

/// The clang-format major version of the vendor repository's C format
/// (`clang_format_major` in its `scripts/format/format.toml`).
pub const CLANG_FORMAT_MAJOR: u32 = 18;

/// The oldest tomli that reads TOML 1.1; Python 3.15 and later read it with
/// the standard library's tomllib.
pub const TOMLI_MIN: &str = "2.4";

/// The marker that format and check scripts print, followed by the tool
/// name, when a tool they need is missing; they then exit with
/// [`MISSING_TOOL_EXIT`].
pub const MISSING_TOOL_MARKER: &str = "missing tool: ";

/// The exit status of a script that stops because a tool is missing (the
/// shell's own status for a command that is not found).
pub const MISSING_TOOL_EXIT: i32 = 127;

/// One sentence on how to install `tool`, a name that scripts print after
/// [`MISSING_TOOL_MARKER`].
pub fn install_hint(tool: &str) -> String {
    match tool {
        "cargo" | "rustc" => "install stable Rust with rustup (https://rustup.rs)".to_string(),
        "rustfmt" => "run `rustup component add rustfmt`".to_string(),
        "clippy" => "run `rustup component add clippy`".to_string(),
        "tombi" => format!(
            "install tombi {TOMBI_VERSION}: `pipx install tombi=={TOMBI_VERSION}` \
             (or `pip install tombi=={TOMBI_VERSION}`)"
        ),
        "clang-format" => format!(
            "install clang-format {CLANG_FORMAT_MAJOR} (for example `apt install \
             clang-format-{CLANG_FORMAT_MAJOR}`) and put it on PATH as clang-format, or set \
             CLANG_FORMAT=clang-format-{CLANG_FORMAT_MAJOR}"
        ),
        "perl" => "install perl; the vendor C check runs checkpatch.pl with it".to_string(),
        "python3" => "install Python 3.11 or later as python3".to_string(),
        "tomli" => format!(
            "run `python3 -m pip install --user \"tomli>={TOMLI_MIN}\"` (Python 3.15 and later \
             need nothing)"
        ),
        "lunar-style" => "run `cargo build -p lunar-style` in the build repository, or set \
                          LUNAR_STYLE to a lunar-style binary"
            .to_string(),
        _ => format!("install {tool} and put it on PATH, then run `lunar doctor`"),
    }
}

/// The tool names that `text` (a script's output) reports as missing, in
/// order and without duplicates. A name is the first word after the marker.
pub fn missing_tools(text: &str) -> Vec<String> {
    let mut tools: Vec<String> = Vec::new();
    for line in text.lines() {
        let Some((_, rest)) = line.split_once(MISSING_TOOL_MARKER) else {
            continue;
        };
        let Some(name) = rest.split_whitespace().next() else {
            continue;
        };
        if !tools.iter().any(|t| t == name) {
            tools.push(name.to_string());
        }
    }
    tools
}

/// The `lunar doctor` checks of the development tools. A missing tool is a
/// warning: builds work without it.
pub fn checks() -> Vec<DoctorCheck> {
    vec![
        simple("rustfmt", "rustfmt", &["--version"]),
        simple("clippy", "cargo", &["clippy", "--version"]),
        tombi(),
        clang_format(),
        simple("perl", "perl", &["-e", "print \"perl $^V\\n\""]),
        python(),
        tomli(),
    ]
}

/// Runs `program` and returns the first non-empty line of its output, or
/// why it could not.
fn probe(program: &str, args: &[&str]) -> Result<String, String> {
    match Command::new(program).args(args).output() {
        Ok(output) if output.status.success() => {
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(text
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("")
                .to_string())
        }
        Ok(output) => Err(format!(
            "`{program} {}` exited with {}",
            args.join(" "),
            output.status
        )),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            Err(format!("{program}: not found in PATH"))
        }
        Err(err) => Err(format!("{program}: {err}")),
    }
}

fn check(name: &str, found: Result<String, String>) -> DoctorCheck {
    match found {
        Ok(detail) => DoctorCheck {
            name: name.to_string(),
            status: CheckLevel::Ok,
            detail,
            hint: None,
        },
        Err(detail) => DoctorCheck {
            name: name.to_string(),
            status: CheckLevel::Warn,
            detail,
            hint: Some(install_hint(name)),
        },
    }
}

fn simple(name: &str, program: &str, args: &[&str]) -> DoctorCheck {
    check(name, probe(program, args))
}

fn tombi() -> DoctorCheck {
    let found = probe("tombi", &["--version"]).and_then(|line| {
        if line.split_whitespace().any(|w| w == TOMBI_VERSION) {
            Ok(line)
        } else {
            Err(format!("found `{line}`, need tombi {TOMBI_VERSION}"))
        }
    });
    check("tombi", found)
}

/// The major version in `clang-format --version` output.
fn clang_major(line: &str) -> Option<u32> {
    let (_, rest) = line.split_once("version ")?;
    rest.split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

fn clang_format() -> DoctorCheck {
    // The vendor format script runs $CLANG_FORMAT, else clang-format.
    let program = std::env::var("CLANG_FORMAT")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "clang-format".to_string());
    let found = probe(&program, &["--version"]).and_then(|line| match clang_major(&line) {
        Some(major) if major == CLANG_FORMAT_MAJOR => Ok(line),
        _ => Err(format!(
            "{program}: found `{line}`, need clang-format {CLANG_FORMAT_MAJOR}"
        )),
    });
    let mut result = check("clang-format", found);
    let versioned = format!("clang-format-{CLANG_FORMAT_MAJOR}");
    if result.status != CheckLevel::Ok && probe(&versioned, &["--version"]).is_ok() {
        result.hint = Some(format!(
            "{versioned} is installed: set CLANG_FORMAT={versioned} or link it as clang-format"
        ));
    }
    result
}

/// Python 3.11 or later: the vendor format script reads TOML with tomllib.
fn python() -> DoctorCheck {
    let found = probe(
        "python3",
        &[
            "-c",
            "import sys; print('Python %d.%d.%d' % sys.version_info[:3]); \
             sys.exit(sys.version_info < (3, 11))",
        ],
    );
    let found = match found {
        Err(why) if why.contains("exited with") => Err("Python 3.11 or later required".to_string()),
        other => other,
    };
    check("python3", found)
}

/// A TOML 1.1 reader for the Python scripts: tomllib from Python 3.15, else
/// tomli 2.4 or later.
fn tomli() -> DoctorCheck {
    const SCRIPT: &str = "import sys
if sys.version_info >= (3, 15):
    print('tomllib (Python 3.15 or later)')
    sys.exit(0)
import tomli
tomli.loads('t = {\\n  a = 1,\\n}\\n')
print('tomli', getattr(tomli, '__version__', ''))
";
    let found = probe("python3", &["-c", SCRIPT]).map_err(|_| {
        format!("python3 cannot read TOML 1.1: needs tomli >= {TOMLI_MIN} or Python 3.15")
    });
    check("tomli", found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn missing_tools_reads_the_marker_lines_once() {
        let text = "fmt.sh: missing tool: tombi\nnoise\n\
                    toml-fmt.sh: missing tool: tombi (executable not found)\n\
                    fmt.sh: missing tool: clang-format 18 (found 17)\n";
        assert_eq!(missing_tools(text), ["tombi", "clang-format"]);
        assert!(missing_tools("all good\n").is_empty());
    }

    #[test]
    fn hints_name_the_pinned_versions() {
        assert!(install_hint("tombi").contains("tombi==1.11.2"));
        assert!(install_hint("clang-format").contains("clang-format-18"));
        assert!(install_hint("tomli").contains("tomli>=2.4"));
        assert!(install_hint("frobnicate").contains("frobnicate"));
    }

    #[test]
    fn clang_major_reads_distribution_banners() {
        assert_eq!(
            clang_major("Ubuntu clang-format version 18.1.3 (1ubuntu1)"),
            Some(18)
        );
        assert_eq!(clang_major("clang-format version 17.0.6"), Some(17));
        assert_eq!(clang_major("no version here"), None);
    }

    /// The tombi version here must match what this repository's CI installs.
    /// clang-format and tomli serve `lunar check --all`, which runs in the CI
    /// of the project and vendor repositories, so those pins are kept in step
    /// with their workflows by hand. A copy of the repository without its CI
    /// (the public snapshot leaves `.github/` out) has nothing to compare.
    #[test]
    fn pins_match_ci() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        if !root.join(".github").exists() {
            return;
        }
        let ci = std::fs::read_to_string(root.join(".github/workflows/ci.yml")).unwrap();
        assert!(ci.contains(&format!("tombi=={TOMBI_VERSION}")), "tombi pin");
    }
}
