// SPDX-License-Identifier: Apache-2.0
//! Embeds the commit of the build checkout lunar is compiled from, and
//! whether the files that make up the tool differ from it, so that
//! `lunar.lock [lunar]` can pin the tool.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The paths of the workspace that make up the tool: what is compiled in.
const TOOL_PATHS: &[&str] = &["crates", "assets", "templates", "Cargo.toml", "Cargo.lock"];

fn main() {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let workspace = manifest.join("../..");
    for path in TOOL_PATHS {
        println!("cargo:rerun-if-changed={}", workspace.join(path).display());
    }
    // Watch Git refs because the commit can change without any build inputs changing.
    for dir in ["--absolute-git-dir", "--git-common-dir"] {
        if let Some(dir) = git(&workspace, &["rev-parse", dir]) {
            let dir = workspace.join(dir.trim());
            // A missing path would rerun the script on every build.
            for file in ["HEAD", "refs", "packed-refs"] {
                let path = dir.join(file);
                if path.exists() {
                    println!("cargo:rerun-if-changed={}", path.display());
                }
            }
        }
    }
    let commit = git(&workspace, &["rev-parse", "HEAD"])
        .map(|out| out.trim().to_string())
        .filter(|sha| sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()));
    let dirty = commit.as_ref().and_then(|_| {
        let mut args = vec!["status", "--porcelain", "--"];
        args.extend(TOOL_PATHS);
        git(&workspace, &args).map(|out| !out.trim().is_empty())
    });
    println!(
        "cargo:rustc-env=LUNAR_TOOL_COMMIT={}",
        commit.unwrap_or_default()
    );
    println!(
        "cargo:rustc-env=LUNAR_TOOL_DIRTY={}",
        match dirty {
            Some(true) => "1",
            Some(false) => "0",
            None => "",
        }
    );
}

/// The standard output of `git args` in `dir`; `None` when git is missing
/// or fails (a source tarball without `.git`).
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}
