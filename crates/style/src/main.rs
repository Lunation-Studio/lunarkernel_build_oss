// SPDX-License-Identifier: Apache-2.0
//! Standalone TOML style command; it does not invoke tombi or the lunar CLI.

use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use lunar_style::{Diagnostic, Options, check_with_options, files, fix_with_options};

#[derive(Parser)]
#[command(version, about = "Check or fix LunarKernel TOML style")]
struct Cli {
    /// Emit a JSON array of diagnostics.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Report violations (exit 3), without writing files.
    Check { paths: Vec<PathBuf> },
    /// Fix violations after validating values and comments.
    Fix { paths: Vec<PathBuf> },
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            let code = if error.use_stderr() { 4 } else { 0 };
            let _ = error.print();
            return ExitCode::from(code);
        }
    };
    let (paths, fixing) = match &cli.command {
        Command::Check { paths } => (paths, false),
        Command::Fix { paths } => (paths, true),
    };
    let inputs = match files::discover_with_options(paths) {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("{:#}", error.error);
            return ExitCode::from(if error.configuration { 4 } else { 1 });
        }
    };
    let mut findings = Vec::new();
    let mut failed = false;
    for input in inputs {
        let path = input.path;
        match process(&path, fixing, &input.options) {
            Ok(diagnostics) => {
                findings.extend(
                    diagnostics
                        .into_iter()
                        .map(|diagnostic| (path.clone(), diagnostic)),
                );
            }
            Err(error) => {
                eprintln!("{}: {error:#}", path.display());
                failed = true;
            }
        }
    }
    if let Err(error) = print_findings(&findings, cli.json) {
        eprintln!("cannot write diagnostics: {error}");
        return ExitCode::from(1);
    }
    ExitCode::from(if failed {
        1
    } else if !fixing && !findings.is_empty() {
        3
    } else {
        0
    })
}

fn process(path: &Path, fixing: bool, options: &Options) -> Result<Vec<Diagnostic>> {
    let source = fs::read_to_string(path).context("cannot read TOML file")?;
    let diagnostics = check_with_options(&source, options)?;
    if fixing {
        let output = fix_with_options(&source, options)?;
        if output != source {
            fs::write(path, output).context("cannot write TOML file")?;
        }
    }
    Ok(diagnostics)
}

fn print_findings(findings: &[(PathBuf, Diagnostic)], json: bool) -> io::Result<()> {
    let mut output = io::BufWriter::new(io::stdout().lock());
    if json {
        writeln!(output, "{}", json_findings(findings))?;
    } else {
        for (path, diagnostic) in findings {
            writeln!(
                output,
                "{}:{}:{}: {} {}",
                path.display(),
                diagnostic.line,
                diagnostic.column,
                diagnostic.rule,
                diagnostic.message
            )?;
        }
    }
    output.flush()
}

fn json_findings(findings: &[(PathBuf, Diagnostic)]) -> String {
    let mut output = String::from("[");
    for (index, (path, diagnostic)) in findings.iter().enumerate() {
        if index > 0 {
            output.push(',');
        }
        let _ = write!(
            output,
            "{{\"path\":{},\"line\":{},\"column\":{},\"rule\":{},\"message\":{}}}",
            json_string(&path.to_string_lossy()),
            diagnostic.line,
            diagnostic.column,
            json_string(diagnostic.rule),
            json_string(diagnostic.message)
        );
    }
    output.push(']');
    output
}

fn json_string(value: &str) -> String {
    let mut output = String::from("\"");
    for ch in value.chars() {
        match ch {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            ch if ch <= '\u{1f}' => {
                let _ = write!(output, "\\u{:04x}", ch as u32);
            }
            _ => output.push(ch),
        }
    }
    output.push('"');
    output
}

#[cfg(test)]
mod tests {
    use super::json_string;

    #[test]
    fn json_escapes_paths_and_controls() {
        assert_eq!(
            json_string("quote\" slash\\\n\r\t\0é"),
            "\"quote\\\" slash\\\\\\n\\r\\t\\u0000é\""
        );
    }
}
