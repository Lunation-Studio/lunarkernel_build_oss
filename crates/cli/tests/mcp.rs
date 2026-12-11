// SPDX-License-Identifier: Apache-2.0
//! `lunar mcp` driven over stdio by a minimal JSON-RPC client.
#![cfg(all(target_os = "linux", feature = "mcp"))]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn tmp(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("mcp-tests")
        .join(name)
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// A copy of the fixture project, so that `.lunar/mcp/` lands outside the tree.
fn project(name: &str) -> PathBuf {
    let root = tmp(name);
    let _ = fs::remove_dir_all(&root);
    copy_dir(&workspace().join("tests/fixtures/project"), &root);
    root.canonicalize().unwrap()
}

struct Client {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: u64,
    /// The `_meta` of every request of a client of protocol 2026-07-28.
    meta: Option<Value>,
}

impl Client {
    fn start(project: Option<&Path>, name: &str, capabilities: Value) -> Self {
        Self::start_with(project, name, capabilities, &[])
    }

    /// A client of protocol 2026-07-28: no `initialize`; every request
    /// carries the version and the capabilities in `_meta`.
    fn start_stateless(project: &Path, name: &str, capabilities: Value) -> Self {
        let mut client = Self::spawn(Some(project), name, &[]);
        client.meta = Some(json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": capabilities,
            "io.modelcontextprotocol/clientInfo": { "name": "test", "version": "0" },
        }));
        client
    }

    /// [`Client::start`] with more global options for `lunar`.
    fn start_with(
        project: Option<&Path>,
        name: &str,
        capabilities: Value,
        global: &[&str],
    ) -> Self {
        let mut client = Self::spawn(project, name, global);
        let init = client.request(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": capabilities,
                "clientInfo": { "name": "test", "version": "0" },
            }),
        );
        assert_eq!(init["result"]["serverInfo"]["name"], "lunar", "{init}");
        client.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        client
    }

    fn spawn(project: Option<&Path>, name: &str, global: &[&str]) -> Self {
        let home = tmp(&format!("{name}-home"));
        let mut command = Command::new(env!("CARGO_BIN_EXE_lunar"));
        command.args(global);
        if let Some(project) = project {
            command.arg("--project").arg(project);
            command.current_dir(project);
        } else {
            let dir = tmp(&format!("{name}-nowhere"));
            fs::create_dir_all(&dir).unwrap();
            command.current_dir(dir);
        }
        let mut child = command
            .arg("--home")
            .arg(home)
            .arg("mcp")
            .env_remove("LUNAR_HOME")
            .env_remove("CI")
            .env_remove("LUNAR_WARN")
            .env_remove("LUNAR_ALLOW")
            .env_remove("LUNAR_DELEGATED")
            .env("XDG_DATA_HOME", tmp("no-installed-lunars"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
            next: 0,
            meta: None,
        }
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.request_answering(method, params, &Value::Null).0
    }

    /// [`Client::request`] that answers each `elicitation/create` of the
    /// server with `answer` (none when it is null); also returns the
    /// questions.
    fn request_answering(
        &mut self,
        method: &str,
        mut params: Value,
        answer: &Value,
    ) -> (Value, Vec<Value>) {
        self.next += 1;
        let id = self.next;
        if let Some(meta) = &self.meta {
            params["_meta"] = meta.clone();
        }
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let mut questions = Vec::new();
        loop {
            let mut line = String::new();
            assert!(
                self.stdout.read_line(&mut line).unwrap() > 0,
                "the server closed stdout"
            );
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["method"] == "elicitation/create" {
                questions.push(message["params"].clone());
                if !answer.is_null() {
                    let reply = json!({ "jsonrpc": "2.0", "id": message["id"], "result": answer });
                    self.send(&reply);
                }
            } else if message.get("method").is_none() && message["id"] == id {
                return (message, questions);
            }
        }
    }

    /// The result of a tools/call: (isError, structuredContent, whole result).
    fn call(&mut self, tool: &str, arguments: Value) -> (bool, Value, Value) {
        let response = self.request(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        );
        let result = response["result"].clone();
        assert!(result.is_object(), "{tool}: {response}");
        let error = result["isError"].as_bool().unwrap_or(false);
        (error, result["structuredContent"].clone(), result)
    }

    fn tool_names(&mut self) -> Vec<String> {
        let list = self.request("tools/list", json!({}));
        list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_string())
            .collect()
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn vendor() -> String {
    workspace()
        .join("tests/fixtures/vendor-v2")
        .display()
        .to_string()
}

fn compact_len(value: &Value) -> usize {
    serde_json::to_string(value).unwrap().len()
}

#[test]
fn tools_are_listed_with_what_they_may_change() {
    let root = project("list");
    let mut client = Client::start(Some(&root), "list", json!({}));
    let list = client.request("tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap();
    let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "project",
            "plan",
            "explain",
            "profile",
            "features",
            "feature_check",
            "device",
            "device_gaps",
            "render",
            "check",
            "build",
            "verify_qemu",
            "kmi_check",
            "package",
            "job_status",
            "job_result",
            "job_cancel",
        ]
    );
    for tool in tools {
        let hints = &tool["annotations"];
        // These write below the project's .lunar/ (and never lunar.lock).
        let writes = ["build", "verify_qemu", "kmi_check", "package"]
            .contains(&tool["name"].as_str().unwrap());
        assert_eq!(hints["readOnlyHint"], !writes, "{tool}");
        assert_eq!(hints["destructiveHint"], false, "{tool}");
        assert_eq!(tool["inputSchema"]["additionalProperties"], false, "{tool}");
    }
}

#[test]
fn a_server_started_locked_runs_the_tools_that_write() {
    let root = project("locked");
    let mut client = Client::start_with(Some(&root), "locked", json!({}), &["--locked"]);
    let (error, doc, _) = client.call(
        "package",
        json!({ "build_id": "nothing", "wait_seconds": 50 }),
    );
    // lunar ran the command (and found no such build) instead of refusing
    // its command line.
    assert!(error, "{doc}");
    assert_eq!(doc["error"]["code"], "build.not_found", "{doc}");
}

#[test]
fn a_client_with_tasks_gets_no_job_tools() {
    let root = project("tasks-list");
    let capabilities = json!({ "extensions": { "io.modelcontextprotocol/tasks": {} } });
    let mut client = Client::start(Some(&root), "tasks-list", capabilities);
    let names = client.tool_names();
    assert!(names.contains(&"check".to_string()));
    assert!(
        !names.iter().any(|name| name.starts_with("job_")),
        "{names:?}"
    );
}

#[test]
fn without_a_project_check_and_jobs_are_hidden() {
    let mut client = Client::start(None, "no-project", json!({}));
    let names = client.tool_names();
    assert!(names.contains(&"explain".to_string()));
    assert!(!names.contains(&"check".to_string()), "{names:?}");
    assert!(
        !names.iter().any(|name| name.starts_with("job_")),
        "{names:?}"
    );
    let (error, doc, _) = client.call("profile", json!({ "profile": "p" }));
    assert!(error);
    assert_eq!(doc["error"]["code"], "project.not_found", "{doc}");
    assert!(doc["mcp"].get("full_document").is_none(), "{doc}");
}

#[test]
fn project_summary_is_stored_whole_and_readable() {
    let root = project("summary");
    let mut client = Client::start(Some(&root), "summary", json!({}));
    let (error, doc, result) = client.call("project", json!({}));
    assert!(!error, "{doc}");
    assert_eq!(doc["schema_version"], 1);
    assert_eq!(doc["view"], "summary");
    assert_eq!(doc["project"], root.display().to_string());
    assert!(doc["profiles"].as_array().unwrap().len() > 3, "{doc}");
    assert!(compact_len(&doc) <= 16 * 1024);
    assert_eq!(doc["mcp"]["exit_code"], 0, "{doc}");

    let full = doc["mcp"]["full_document"].as_str().unwrap();
    assert!(full.starts_with(&root.join(".lunar/mcp/out/project-").display().to_string()));
    let stored: Value = serde_json::from_str(&fs::read_to_string(full).unwrap()).unwrap();
    assert!(stored["config"].is_object(), "{stored}");
    assert_eq!(
        fs::read_to_string(root.join(".lunar/mcp/.gitignore")).unwrap(),
        "*\n"
    );

    let link = result["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|block| block["type"] == "resource_link")
        .unwrap();
    let uri = link["uri"].as_str().unwrap();
    assert!(uri.starts_with("lunar://out/project-"), "{link}");
    let read = client.request("resources/read", json!({ "uri": uri }));
    let text = read["result"]["contents"][0]["text"].as_str().unwrap();
    assert_eq!(serde_json::from_str::<Value>(text).unwrap(), stored);

    let bad = client.request(
        "resources/read",
        json!({ "uri": "lunar://out/../lunar.toml" }),
    );
    assert!(bad.get("error").is_some(), "{bad}");
}

#[test]
fn errors_and_arguments() {
    let root = project("errors");
    let mut client = Client::start(Some(&root), "errors", json!({}));

    let (error, doc, _) = client.call("device", json!({ "device": "x", "branch": "y" }));
    assert!(error);
    assert_eq!(doc["error"]["code"], "config.invalid", "{doc}");
    assert_eq!(doc["mcp"]["exit_code"], 4, "{doc}");

    let (error, doc, _) = client.call("device", json!({ "device": "x", "branc": "y" }));
    assert!(error);
    assert_eq!(doc["error"]["code"], "cli.argument_invalid", "{doc}");
    assert_eq!(doc["error"]["exit_code"], 4);

    let (error, doc, _) = client.call("device", json!({ "device": "--help", "branch": "y" }));
    assert!(error);
    assert_eq!(doc["error"]["code"], "cli.argument_invalid", "{doc}");

    let (error, doc, _) = client.call("job_status", json!({ "job_id": "20990101T000000Z-0000" }));
    assert!(error);
    assert_eq!(doc["error"]["code"], "mcp.job_unknown", "{doc}");
}

#[test]
fn views_of_a_paged_tool() {
    let root = project("views");
    let mut client = Client::start(Some(&root), "views", json!({}));
    let vendor = vendor();

    let (error, doc, _) = client.call(
        "feature_check",
        json!({ "vendor_dir": vendor, "min_level": "note" }),
    );
    assert!(!error, "{doc}");
    assert_eq!(doc["view"], "summary");
    assert!(doc["counts"]["by_level"].is_object(), "{doc}");
    let listed = doc["features"].as_array().unwrap().len();
    assert!(listed > 0, "{doc}");

    let (_, page, _) = client.call(
        "feature_check",
        json!({ "vendor_dir": vendor, "min_level": "note", "limit": 1 }),
    );
    assert_eq!(page["features"].as_array().unwrap().len(), 1, "{page}");
    if listed > 1 {
        assert_eq!(page["next_offset"], 1, "{page}");
    }

    let (_, full, _) = client.call(
        "feature_check",
        json!({ "vendor_dir": vendor, "view": "full" }),
    );
    // The whole document is lunar's own, with only `mcp` added.
    assert!(full.get("view").is_none(), "{full}");
    assert!(full["mcp"]["full_document"].is_string(), "{full}");
    assert!(full["features"].as_array().unwrap().len() >= listed);

    let (_, sections, _) = client.call(
        "feature_check",
        json!({ "vendor_dir": vendor, "sections": ["features", "nothing"] }),
    );
    assert_eq!(sections["view"], "sections", "{sections}");
    assert_eq!(
        sections["sections"]["features"], full["features"],
        "{sections}"
    );
    assert_eq!(sections["missing"], json!(["nothing"]), "{sections}");

    let (_, sections, _) = client.call(
        "feature_check",
        json!({ "vendor_dir": vendor, "sections": ["features"], "offset": 1, "limit": 2 }),
    );
    let page = &sections["sections"]["features"];
    assert_eq!(page["offset"], 1, "{sections}");
    assert_eq!(page["count"], full["features"].as_array().unwrap().len());
    assert_eq!(page["items"].as_array().unwrap().len(), 2, "{sections}");
    assert_eq!(page["items"][0], full["features"][1]);
}

#[test]
fn a_short_check_finishes_within_the_call() {
    let root = project("check");
    let mut client = Client::start(Some(&root), "check", json!({}));
    let (error, doc, _) = client.call("check", json!({ "only": ["allow"], "wait_seconds": 50 }));
    assert!(!error, "{doc}");
    assert_eq!(doc["view"], "summary", "{doc}");
    assert_eq!(doc["sections"][0]["name"], "allow", "{doc}");
    assert!(doc["allow"]["total"].is_number(), "{doc}");
    let jobs: Vec<_> = fs::read_dir(root.join(".lunar/mcp/jobs"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name != "lock")
        .collect();
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    let job = jobs[0].to_str().unwrap();
    let (error, status, _) = client.call("job_status", json!({ "job_id": job }));
    assert!(!error, "{status}");
    assert_eq!(status["status"], "succeeded", "{status}");
    assert_eq!(status["mcp"]["exit_code"], 0, "{status}");
}

#[test]
fn the_skill_is_served() {
    let root = project("skill");
    let capabilities = json!({ "extensions": { "io.modelcontextprotocol/skills": {} } });
    let mut client = Client::start(Some(&root), "skill", capabilities);
    let skills = client.request("skills/list", json!({}));
    let uri = skills["result"]["skills"][0]["uri"].as_str().unwrap();
    assert_eq!(uri, "lunar://skills/lunar/SKILL.md");
    let read = client.request("resources/read", json!({ "uri": uri }));
    let text = read["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("---\nname: lunar\n"), "{text}");
    let read = client.request("resources/read", json!({ "uri": "lunar://docs/errors.md" }));
    assert!(
        read["result"]["contents"][0]["text"]
            .as_str()
            .unwrap()
            .contains("mcp.job_busy")
    );
}

/// A copy of the fixture project whose format check runs `script` (sh).
fn project_with_format(name: &str, script: &str) -> PathBuf {
    let root = project(name);
    fs::create_dir_all(root.join("scripts")).unwrap();
    fs::write(root.join("scripts/fmt.sh"), script).unwrap();
    root
}

/// Waits up to 30 s for the file `path` and returns the process ID in it.
fn wait_for_pid(path: &Path) -> i32 {
    let limit = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        if let Ok(text) = fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse()
        {
            return pid;
        }
        assert!(std::time::Instant::now() < limit, "no {}", path.display());
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Whether the process `pid` runs (a zombie has ended).
fn alive(pid: i32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        let state = stat.rsplit(')').next().unwrap_or("").trim_start();
        !state.starts_with('Z') && !state.starts_with('X')
    })
}

fn kill(pid: i32) {
    let _ = Command::new("kill").arg("-9").arg(pid.to_string()).status();
}

#[test]
fn a_job_outlives_its_server_and_a_cancel_ends_all_of_it() {
    let root = project_with_format(
        "cancel",
        // The subshell ends at once, so the sleep leaves the job's
        // process tree.
        "(sleep 300 >/dev/null 2>&1 & echo $! > leftover.pid)\necho $$ > fmt.pid\nsleep 300\n",
    );
    let mut first = Client::start(Some(&root), "cancel", json!({}));
    let (error, doc, _) = first.call("check", json!({ "only": ["format"], "wait_seconds": 0 }));
    assert!(!error, "{doc}");
    assert_eq!(doc["status"], "running", "{doc}");
    let job = doc["job_id"].as_str().unwrap().to_string();
    let script = wait_for_pid(&root.join("fmt.pid"));
    let leftover = wait_for_pid(&root.join("leftover.pid"));
    drop(first);

    // A new server finds the job, joins it with the same arguments and
    // refuses another one.
    let mut client = Client::start(Some(&root), "cancel", json!({}));
    let (_, status, _) = client.call("job_status", json!({ "job_id": job }));
    assert_eq!(status["status"], "running", "{status}");
    let (_, same, _) = client.call("check", json!({ "only": ["format"], "wait_seconds": 0 }));
    assert_eq!(same["job_id"], job.as_str(), "{same}");
    let (error, other, _) = client.call("check", json!({ "only": ["allow"], "wait_seconds": 0 }));
    assert!(error);
    assert_eq!(other["error"]["code"], "mcp.job_busy", "{other}");

    let (_, cancelled, _) = client.call("job_cancel", json!({ "job_id": job }));
    let (alive_script, alive_leftover) = (alive(script), alive(leftover));
    kill(script);
    kill(leftover);
    assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
    assert!(!alive_script, "the job's script still runs");
    assert!(!alive_leftover, "a process the job left behind still runs");
    let (_, result, _) = client.call("job_result", json!({ "job_id": job }));
    assert_eq!(result["status"], "cancelled", "{result}");

    // The lock went with the job.
    let (error, doc, _) = client.call("check", json!({ "only": ["allow"], "wait_seconds": 50 }));
    assert!(!error, "{doc}");
    assert_eq!(doc["view"], "summary", "{doc}");
}

#[test]
fn a_process_left_behind_does_not_keep_the_project_busy() {
    let root = project_with_format(
        "leftover",
        "sleep 300 >/dev/null 2>&1 &\necho $! > leftover.pid\n",
    );
    let mut client = Client::start(Some(&root), "leftover", json!({}));
    let (error, doc, _) = client.call("check", json!({ "only": ["format"], "wait_seconds": 50 }));
    let leftover = wait_for_pid(&root.join("leftover.pid"));
    let still = alive(leftover);
    let (other_error, other, _) =
        client.call("check", json!({ "only": ["allow"], "wait_seconds": 50 }));
    kill(leftover);
    assert!(!error, "{doc}");
    assert_eq!(doc["view"], "summary", "{doc}");
    assert!(still, "the test needs a process that outlives the job");
    assert!(!other_error, "{other}");
    assert_eq!(other["sections"][0]["name"], "allow", "{other}");
}

#[test]
fn a_task_result_keeps_the_shape_it_was_asked_in() {
    let root = project("task-shape");
    let capabilities = json!({ "extensions": { "io.modelcontextprotocol/tasks": {} } });
    let mut client = Client::start(Some(&root), "task-shape", capabilities);
    let response = client.request(
        "tools/call",
        json!({ "name": "check", "arguments": { "only": ["allow"], "sections": ["sections"] } }),
    );
    let task = response["result"]["taskId"].as_str().unwrap().to_string();
    let limit = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let done = loop {
        let got = client.request("tasks/get", json!({ "taskId": task }));
        if got["result"]["status"] != "working" {
            break got;
        }
        assert!(std::time::Instant::now() < limit, "{got}");
        std::thread::sleep(std::time::Duration::from_millis(200));
    };
    assert_eq!(done["result"]["status"], "completed", "{done}");
    let content = &done["result"]["result"]["structuredContent"];
    assert_eq!(content["view"], "sections", "{done}");
    assert_eq!(
        content["sections"]["sections"][0]["name"], "allow",
        "{done}"
    );
    // Read twice, the document is stored once.
    let again = client.request("tasks/get", json!({ "taskId": task }));
    assert_eq!(
        again["result"]["result"]["structuredContent"]["mcp"]["full_document"],
        content["mcp"]["full_document"]
    );
    let stored = fs::read_dir(root.join(".lunar/mcp/out")).unwrap().count();
    assert_eq!(stored, 1);
}

/// The process IDs whose command line contains every word of `words`.
fn processes_with(words: &[&str]) -> Vec<i32> {
    fs::read_dir("/proc")
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<i32>().ok())
        .filter(|pid| {
            fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|line| {
                let line = String::from_utf8_lossy(&line).replace('\0', " ");
                words.iter().all(|word| line.contains(word))
            }) && alive(*pid)
        })
        .collect()
}

#[test]
fn lunar_ends_with_a_killed_supervisor_and_the_next_job_ends_the_rest() {
    let root = project_with_format(
        "supervisor",
        // The subshell ends at once, so the sleep leaves the job's
        // process tree.
        "(sleep 300 >/dev/null 2>&1 & echo $! > leftover.pid)\necho $$ > fmt.pid\nsleep 300\n",
    );
    let mut client = Client::start(Some(&root), "supervisor", json!({}));
    let (_, doc, _) = client.call("check", json!({ "only": ["format"], "wait_seconds": 0 }));
    let job = doc["job_id"].as_str().unwrap().to_string();
    let script = wait_for_pid(&root.join("fmt.pid"));
    let leftover = wait_for_pid(&root.join("leftover.pid"));
    let project = format!("--project={}", root.display());
    let supervisors = processes_with(&["mcp", "run-job", &job]);
    let checks = processes_with(&[&project, "check", "--all"]);
    assert_eq!(supervisors.len(), 1, "{supervisors:?}");
    assert_eq!(checks.len(), 1, "{checks:?}");
    kill(supervisors[0]);
    let limit = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while alive(checks[0]) && std::time::Instant::now() < limit {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let check_alive = alive(checks[0]);
    // What lunar started outlives it, until the next job starts.
    let before = (alive(script), alive(leftover));
    let (_, status, _) = client.call("job_status", json!({ "job_id": job }));
    let (error, other, _) = client.call("check", json!({ "only": ["allow"], "wait_seconds": 50 }));
    let after = (alive(script), alive(leftover));
    kill(script);
    kill(leftover);
    assert!(!check_alive, "lunar outlived its supervisor");
    assert_eq!(
        before,
        (true, true),
        "the test needs processes that outlive lunar"
    );
    assert_eq!(
        after,
        (false, false),
        "the next job left the lost job's processes running"
    );
    assert_eq!(status["status"], "lost", "{status}");
    assert!(!error, "{other}");
    assert_eq!(other["sections"][0]["name"], "allow", "{other}");
}

#[test]
fn a_copied_job_directory_names_no_process_of_its_project() {
    let root = project_with_format("original", "echo $$ > fmt.pid\nexec sleep 300\n");
    let mut client = Client::start(Some(&root), "original", json!({}));
    let (_, doc, _) = client.call("check", json!({ "only": ["format"], "wait_seconds": 0 }));
    assert_eq!(doc["status"], "running", "{doc}");
    let script = wait_for_pid(&root.join("fmt.pid"));
    // A copy of the project taken while the job runs: its job has no end
    // and no supervisor there, and its marker is the running job's.
    let copy = project("copy");
    let status = Command::new("cp")
        .arg("-a")
        .arg(root.join(".lunar"))
        .arg(&copy)
        .status()
        .unwrap();
    assert!(status.success());
    let mut other = Client::start(Some(&copy), "copy", json!({}));
    let (error, done, _) = other.call("check", json!({ "only": ["allow"], "wait_seconds": 50 }));
    let still = alive(script);
    kill(script);
    assert!(!error, "{done}");
    assert!(still, "a job of the copy killed the original's job");
}

#[test]
fn a_moved_job_directory_names_no_process_of_its_project() {
    let root = project_with_format("moved-from", "echo $$ > fmt.pid\nexec sleep 300\n");
    let mut client = Client::start(Some(&root), "moved-from", json!({}));
    let (_, doc, _) = client.call("check", json!({ "only": ["format"], "wait_seconds": 0 }));
    assert_eq!(doc["status"], "running", "{doc}");
    let job = doc["job_id"].as_str().unwrap().to_string();
    let script = wait_for_pid(&root.join("fmt.pid"));
    // Another project on the same file system gets the running job's
    // directory itself (a rename keeps its inode).
    let other = project("moved-to");
    let jobs = other.join(".lunar/mcp/jobs");
    let status = Command::new("cp")
        .arg("-a")
        .arg(root.join(".lunar"))
        .arg(&other)
        .status()
        .unwrap();
    assert!(status.success());
    fs::remove_dir_all(jobs.join(&job)).unwrap();
    fs::rename(root.join(".lunar/mcp/jobs").join(&job), jobs.join(&job)).unwrap();
    let mut client = Client::start(Some(&other), "moved-to", json!({}));
    let (error, done, _) = client.call("check", json!({ "only": ["allow"], "wait_seconds": 50 }));
    let still = alive(script);
    kill(script);
    assert!(!error, "{done}");
    assert!(
        still,
        "a job of the other project killed this project's job"
    );
}

#[test]
fn a_job_runs_only_what_its_checked_arguments_say() {
    let root = project("forged");
    let job = |id: &str, tool: &str, arguments: Value| {
        let dir = root.join(".lunar/mcp/jobs").join(id);
        fs::create_dir_all(&dir).unwrap();
        let file = json!({
            "tool": tool,
            "arguments": arguments,
            "argv": ["--project=/", "build", "nothing", "--plan"],
            "started": "2026-12-07T00:00:00Z",
            "started_secs": 0,
        });
        fs::write(dir.join("job.json"), file.to_string()).unwrap();
        let status = Command::new(env!("CARGO_BIN_EXE_lunar"))
            .arg("--project")
            .arg(&root)
            .args(["mcp", "run-job", id])
            .env_remove("LUNAR_HOME")
            .env("XDG_DATA_HOME", tmp("no-installed-lunars"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "{id}");
        let exit: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("exit.json")).unwrap()).unwrap();
        (dir, exit)
    };
    // The stored command line is never run: the arguments are.
    let (dir, exit) = job(
        "20261207T000000Z-0001",
        "check",
        json!({ "only": ["allow"] }),
    );
    assert_eq!(exit["error"], Value::Null, "{exit}");
    let result: Value =
        serde_json::from_str(&fs::read_to_string(dir.join("result.json")).unwrap()).unwrap();
    assert_eq!(result["sections"][0]["name"], "allow", "{result}");
    // Arguments that the tool table refuses run nothing.
    let (dir, exit) = job(
        "20261207T000000Z-0002",
        "check",
        json!({ "only": ["--help"] }),
    );
    assert!(
        exit["error"].as_str().unwrap().contains("job.json"),
        "{exit}"
    );
    assert!(!dir.join("result.json").exists());
    let (dir, exit) = job("20261207T000000Z-0003", "plan", json!({ "profile": "x" }));
    assert!(
        exit["error"].as_str().unwrap().contains("job.json"),
        "{exit}"
    );
    assert!(!dir.join("stderr.log").exists());
    // The server reads them like any job.
    let mut client = Client::start(Some(&root), "forged", json!({}));
    let (_, ran, _) = client.call("job_result", json!({ "job_id": "20261207T000000Z-0001" }));
    assert_eq!(ran["sections"][0]["name"], "allow", "{ran}");
    let (error, refused, _) =
        client.call("job_result", json!({ "job_id": "20261207T000000Z-0002" }));
    assert!(error);
    assert_eq!(refused["error"]["code"], "mcp.child_failed", "{refused}");
}

fn form(capabilities: &str) -> Value {
    match capabilities {
        "form" => json!({ "elicitation": { "form": {} } }),
        _ => json!({}),
    }
}

fn accept() -> Value {
    json!({ "action": "accept", "content": { "confirm": true } })
}

fn trusted(root: &Path, url: &str) -> bool {
    fs::read_to_string(root.join("trust.toml"))
        .unwrap()
        .contains(&format!("\"{url}\""))
}

#[test]
fn tools_that_write_are_listed_only_for_a_client_that_can_ask() {
    let root = project("ask-list");
    let mut client = Client::start(Some(&root), "ask-list", form("form"));
    let list = client.request("tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap();
    for name in ["publish", "clean", "trust_add", "lock"] {
        let tool = tools
            .iter()
            .find(|t| t["name"] == name)
            .unwrap_or_else(|| panic!("{name}: {list}"));
        let hints = &tool["annotations"];
        assert_eq!(hints["readOnlyHint"], false, "{tool}");
        assert_eq!(hints["destructiveHint"], name != "publish", "{tool}");
    }
    // Hidden from a client that cannot ask, and refused when called.
    let mut client = Client::start(Some(&root), "ask-hidden", form(""));
    let names = client.tool_names();
    assert!(!names.contains(&"trust_add".to_string()), "{names:?}");
    let (error, doc, _) = client.call("trust_add", json!({ "url": "github.com/Example/New" }));
    assert!(error);
    assert_eq!(doc["error"]["code"], "mcp.not_exposed", "{doc}");
    assert_eq!(doc["error"]["exit_code"], 4, "{doc}");
    assert!(!trusted(&root, "github.com/Example/New"));
}

#[test]
fn trust_add_runs_only_once_the_user_agrees() {
    let root = project("ask-trust");
    let mut client = Client::start(Some(&root), "ask-trust", form("form"));
    let call = |client: &mut Client, answer: Value| {
        let (response, questions) = client.request_answering(
            "tools/call",
            json!({ "name": "trust_add", "arguments": { "url": "git@github.com:Example/New.git", "plugins": "sandbox" } }),
            &answer,
        );
        (response["result"].clone(), questions)
    };
    let declined = json!({ "action": "decline" });
    let (result, questions) = call(&mut client, declined);
    assert_eq!(questions.len(), 1);
    let message = questions[0]["message"].as_str().unwrap();
    assert!(message.contains("  github.com/Example/New\n"), "{message}");
    assert!(message.contains("plugins = sandbox"), "{message}");
    assert!(
        message
            .ends_with("Runs: lunar --locked trust add github.com/Example/New --plugins=sandbox"),
        "{message}"
    );
    assert_eq!(questions[0]["mode"], "form", "{}", questions[0]);
    assert_eq!(
        questions[0]["requestedSchema"]["properties"]["confirm"]["type"],
        "boolean"
    );
    assert_eq!(result["isError"], true, "{result}");
    assert_eq!(result["structuredContent"]["error"]["code"], "mcp.declined");
    assert!(!trusted(&root, "github.com/Example/New"));
    assert!(!root.join(".lunar/mcp").exists());
    // An accepted form without the box ticked is no.
    let unticked = json!({ "action": "accept", "content": { "confirm": false } });
    let (result, _) = call(&mut client, unticked);
    assert_eq!(result["structuredContent"]["error"]["code"], "mcp.declined");
    assert!(!trusted(&root, "github.com/Example/New"));
    let (result, questions) = call(&mut client, accept());
    assert_eq!(questions.len(), 1);
    assert_ne!(result["isError"], true, "{result}");
    assert!(trusted(&root, "github.com/Example/New"));
}

#[test]
fn a_declined_job_tool_makes_nothing_in_the_project() {
    use std::os::unix::fs::DirBuilderExt as _;
    let root = project("ask-nothing");
    let mut client = Client::start(Some(&root), "ask-nothing", form("form"));
    let decline = |client: &mut Client| {
        let (response, questions) = client.request_answering(
            "tools/call",
            json!({ "name": "lock", "arguments": { "kind": "tool" } }),
            &json!({ "action": "decline" }),
        );
        assert_eq!(questions.len(), 1, "{response}");
        assert_eq!(
            response["result"]["structuredContent"]["error"]["code"],
            "mcp.declined"
        );
    };
    decline(&mut client);
    assert!(!root.join(".lunar/mcp").exists());
    // A jobs directory without a lock, then the lock of an earlier job,
    // without the .gitignore: looking for a job adds or changes nothing.
    let jobs = root.join(".lunar/mcp/jobs");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&jobs)
        .unwrap();
    decline(&mut client);
    assert_eq!(fs::read_dir(&jobs).unwrap().count(), 0);
    fs::write(jobs.join("lock"), "20261207T000000Z-0001").unwrap();
    decline(&mut client);
    let mut names: Vec<String> = fs::read_dir(root.join(".lunar/mcp"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["jobs"]);
    assert_eq!(fs::read_dir(&jobs).unwrap().count(), 1);
    assert_eq!(
        fs::read_to_string(jobs.join("lock")).unwrap(),
        "20261207T000000Z-0001"
    );
}

#[test]
fn a_stateless_client_answers_in_its_retry_once() {
    let root = project("ask-mrtr");
    let mut client = Client::start_stateless(&root, "ask-mrtr", form("form"));
    let arguments = json!({ "url": "github.com/Example/Mrtr" });
    let call = |client: &mut Client, extra: Value| {
        let mut params = json!({ "name": "trust_add", "arguments": arguments });
        if let Value::Object(extra) = extra {
            params.as_object_mut().unwrap().extend(extra);
        }
        client.request("tools/call", params)["result"].clone()
    };
    let asked = call(&mut client, Value::Null);
    assert_eq!(asked["resultType"], "input_required", "{asked}");
    let question = &asked["inputRequests"]["confirm"];
    assert_eq!(question["method"], "elicitation/create", "{asked}");
    assert!(
        question["params"]["message"]
            .as_str()
            .unwrap()
            .contains("github.com/Example/Mrtr")
    );
    let state = asked["requestState"].as_str().unwrap().to_string();
    assert!(!trusted(&root, "github.com/Example/Mrtr"));
    // Another call with this handle asks again and writes nothing.
    let other = json!({
        "name": "trust_add",
        "arguments": { "url": "github.com/Example/Other" },
        "requestState": state,
        "inputResponses": { "confirm": accept() },
    });
    let again = client.request("tools/call", other)["result"].clone();
    assert_eq!(again["resultType"], "input_required", "{again}");
    assert!(!trusted(&root, "github.com/Example/Other"));
    // That spent the handle.
    let answer = json!({ "requestState": state, "inputResponses": { "confirm": accept() } });
    let spent = call(&mut client, answer);
    assert_eq!(spent["resultType"], "input_required", "{spent}");
    assert!(!trusted(&root, "github.com/Example/Mrtr"));
    // A fresh handle with a no.
    let state = spent["requestState"].as_str().unwrap().to_string();
    let no =
        json!({ "requestState": state, "inputResponses": { "confirm": { "action": "cancel" } } });
    let declined = call(&mut client, no);
    assert_eq!(
        declined["structuredContent"]["error"]["code"], "mcp.declined",
        "{declined}"
    );
    assert!(!trusted(&root, "github.com/Example/Mrtr"));
    // And a yes, once.
    let asked = call(&mut client, Value::Null);
    let state = asked["requestState"].as_str().unwrap().to_string();
    let answer = json!({ "requestState": state, "inputResponses": { "confirm": accept() } });
    let done = call(&mut client, answer.clone());
    assert_ne!(done["isError"], true, "{done}");
    assert!(
        done.get("resultType").is_none_or(|t| t == "complete"),
        "{done}"
    );
    assert!(trusted(&root, "github.com/Example/Mrtr"));
    let replayed = call(&mut client, answer);
    assert_eq!(replayed["resultType"], "input_required", "{replayed}");
}

#[test]
fn clean_shows_what_it_removes_and_publish_where_it_exports() {
    let root = project("ask-clean");
    let home = tmp("ask-clean-home");
    let _ = fs::remove_dir_all(&home);
    let mut client = Client::start(Some(&root), "ask-clean", form("form"));
    // Nothing to remove: the dry run's document, and no question.
    let (response, questions) = client.request_answering(
        "tools/call",
        json!({ "name": "clean", "arguments": { "dist": true } }),
        &accept(),
    );
    assert!(questions.is_empty(), "{questions:?}");
    assert_eq!(
        response["result"]["structuredContent"]["dry_run"], true,
        "{response}"
    );
    fs::create_dir_all(home.join("dist/b1")).unwrap();
    fs::write(home.join("dist/b1/Image"), vec![0u8; 3 << 20]).unwrap();
    let no = json!({ "action": "decline" });
    let (response, questions) = client.request_answering(
        "tools/call",
        json!({ "name": "clean", "arguments": { "dist": true, "wait_seconds": 50 } }),
        &no,
    );
    let message = questions[0]["message"].as_str().unwrap();
    assert!(message.contains("dist  3 MB"), "{message}");
    assert!(
        message.ends_with("Runs: lunar --locked clean --dist"),
        "{message}"
    );
    assert_eq!(
        response["result"]["structuredContent"]["error"]["code"],
        "mcp.declined"
    );
    assert!(home.join("dist/b1/Image").exists());
    let (response, _) = client.request_answering(
        "tools/call",
        json!({ "name": "clean", "arguments": { "dist": true, "wait_seconds": 50 } }),
        &accept(),
    );
    let doc = &response["result"]["structuredContent"];
    assert_eq!(doc["dry_run"], false, "{response}");
    assert_eq!(doc["freed_bytes"], 3 << 20, "{response}");
    assert!(!home.join("dist").exists());
    // publish lists without asking, and asks before it exports.
    let (_, questions) = client.request_answering(
        "tools/call",
        json!({ "name": "publish", "arguments": { "wait_seconds": 50 } }),
        &no,
    );
    assert!(questions.is_empty(), "{questions:?}");
    let (response, questions) = client.request_answering(
        "tools/call",
        json!({ "name": "publish", "arguments": { "list": false } }),
        &no,
    );
    let message = questions[0]["message"].as_str().unwrap();
    let dir = root.join(".lunar/mcp/publish");
    assert!(
        message.contains(&format!("{}/2", dir.display())),
        "{message}"
    );
    assert!(
        message.contains("Runs: lunar --locked publish vendor --out="),
        "{message}"
    );
    assert_eq!(
        response["result"]["structuredContent"]["error"]["code"],
        "mcp.declined"
    );
    // Asking made no directory for it.
    assert!(!dir.exists());
}
