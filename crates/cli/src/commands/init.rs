// SPDX-License-Identifier: Apache-2.0
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Serialize;

use crate::output::Output;
use lunar_core::config::PROJECT_FILE;
use lunar_core::config::init::{self, Init};
use lunar_core::infra::report::EXIT_OK;

#[derive(Serialize)]
struct InitDocument<'a> {
    schema_version: u32,
    #[serde(flatten)]
    init: &'a Init,
    next: Vec<String>,
}

/// `lunar init [DIR] [--source <id>]...`: DIR, else `--project`, else the
/// current directory.
pub(crate) fn cmd_init(
    out: &Output,
    dir: Option<&Path>,
    project: Option<&Path>,
    sources: &[String],
) -> Result<u8> {
    let root: PathBuf = dir.or(project).unwrap_or(Path::new(".")).to_path_buf();
    let done = init::init(&root, sources)?;
    let new_project = done.written.iter().any(|file| file == PROJECT_FILE);
    let mut next = Vec::new();
    if new_project {
        next.push("lunar vendor add lunar lunar-plugins".to_string());
        next.push(format!(
            "or name the vendor repository in {PROJECT_FILE} by hand (vendor = [...], see the comment there), trust its URL with `lunar trust add <url>` and run `lunar vendor lock`"
        ));
    }
    next.push("lunar lock".to_string());
    next.push("lunar doctor".to_string());
    let document = InitDocument {
        schema_version: 1,
        init: &done,
        next: next.clone(),
    };
    out.emit(&document, || {
        let mut text = String::new();
        for file in &done.written {
            text.push_str(&format!("wrote {file}\n"));
        }
        for file in &done.kept {
            text.push_str(&format!(
                "kept  {file} (exists; lunar init never replaces a file)\n"
            ));
        }
        text.push_str("\nnext:\n");
        for step in &next {
            text.push_str(&format!("  {step}\n"));
        }
        text
    })?;
    Ok(EXIT_OK)
}
