// SPDX-License-Identifier: Apache-2.0
//! `lunar mcp`: an MCP server over stdio that answers questions about a
//! project with lunar's own JSON documents.
//!
//! Most inspection tools run one lunar command. The project tool combines six commands.
//! check, build, verify_qemu, kmi_check, package, publish, clean and lock run as jobs;
//! the job tools read or update job state. Tools named `plugin_<command>` run a command
//! of a locked plugin. Results are summarized by default.
//! The server attempts to store non-error documents when it has a project root.
//! It gets project and vendor data from lunar's documents.
//! publish (to export), clean, trust_add and lock write; they ask the user first
//! (elicitation) and are listed only for a client that can ask. The other tools leave tracked project
//! files and lunar.lock alone. No tool accesses a device.
//! See `docs/en/spec/mcp.md` for the tool and job contracts.
//!
//! The server does not hand itself over to the pinned lunar; its children
//! do, like any lunar command, so the results are the pinned lunar's while
//! the tool list is this lunar's.

#![cfg(target_os = "linux")]

pub mod args;
mod child;
mod confirm;
mod error;
mod job;
mod plugins;
mod server;
mod store;
pub mod summary;
mod sys;
pub mod tools;

use std::ffi::OsString;
use std::path::PathBuf;

pub use child::Lunar;
pub use store::Store;

/// Serves MCP on stdin and stdout until the client closes stdin.
/// `program` is this lunar, `global` its global options (`--project=<dir>`
/// first when the server has a project), `root` the project root.
pub fn serve(program: PathBuf, global: Vec<OsString>, root: Option<PathBuf>) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        use rmcp::ServiceExt as _;
        let server = server::Server::new(Lunar::new(program, global), root);
        let running = server
            .serve(rmcp::transport::stdio())
            .await
            .map_err(|err| anyhow::anyhow!("MCP: {err}"))?;
        running
            .waiting()
            .await
            .map_err(|err| anyhow::anyhow!("MCP: {err}"))?;
        anyhow::Ok(())
    })
}

/// `lunar mcp run-job <id>`: the supervisor of a job.
pub fn run_job(
    program: PathBuf,
    global: Vec<OsString>,
    root: PathBuf,
    id: &str,
) -> Result<(), String> {
    let store = Store::new(&root);
    job::run_job(&store, &Lunar::new(program, global), id)
}
