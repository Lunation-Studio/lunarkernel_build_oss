// SPDX-License-Identifier: Apache-2.0
//! The MCP side: the tool list, tool calls, tasks, resources and the skill.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, CancelTaskParams, ClientResult,
    ContentBlock, CreateTaskResult, DetailedTask, ElicitRequest, GetSkillRequestParams,
    GetSkillResult, GetTaskParams, GetTaskResult, Implementation, InputRequest, InputRequests,
    InputRequiredResult, InputResponses, ListResourcesResult, ListSkillsResult, ListToolsResult,
    PaginatedRequestParams, ProtocolVersion, ReadResourceRequestParams, ReadResourceResponse,
    ReadResourceResult, Resource, ResourceContents, ServerCapabilities, ServerConfig,
    ServerRequest, Skill, SkillFrontmatter, SkillResource, SkillResources, Task, TaskPayload,
    Tool as McpTool, ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler};
use serde_json::{Map, Value, json};

use crate::child::{self, Lunar, Run};
use crate::confirm::{self, Questions};
use crate::error::{argument_doc, error_doc};
use crate::job::{self, Job, POLL_SECONDS, Started, State};
use crate::plugins::{self, PluginTool};
use crate::store::{self, Store};
use crate::summary::{self, Rule, Shape};
use crate::tools::{PROJECT_PARTS, Request, TOOLS, Tool};

/// The agent guide, as a resource and as the `lunar` skill.
const SKILL_URI: &str = "lunar://skills/lunar/SKILL.md";
const SKILL_MD: &str = include_str!("../../../docs/en/agents/SKILL.md");
const SKILL_DESCRIPTION: &str = "Work on a LunarKernel project through lunar's MCP server - profiles, build plans, features, devices, checks, builds and QEMU boots.";
const DOCS: [(&str, &str, &str); 2] = [
    (
        "lunar://docs/errors.md",
        "errors.md",
        include_str!("../../../docs/en/spec/errors.md"),
    ),
    (
        "lunar://docs/commands.md",
        "commands.md",
        include_str!("../../../docs/en/spec/commands.md"),
    ),
];
const OUT_PREFIX: &str = "lunar://out/";
/// How long a finished task stays readable.
const TASK_TTL_MS: u64 = 24 * 60 * 60 * 1000;
/// How long the dry run of `clean` may take: it sizes every tree it lists,
/// which takes longer than a call's 30 seconds on a big LUNAR_HOME.
const DRY_RUN_LIMIT: Duration = Duration::from_secs(5 * 60);

const INSTRUCTIONS: &str = "lunar, the LunarKernel build tool. No tool touches a device. build, \
verify_qemu, kmi_check and package add builds, reports and packages below LUNAR_HOME and write no \
tracked file of the project or lunar.lock; publish (to export), clean, trust_add and lock write, \
ask the user first and are listed only for a client that can ask (elicitation). Call `project` first. \
Results are summaries of at most 16 KB; ask for `sections` or `view: \"full\"` for more, and \
the whole document is stored (`mcp.full_document`, a lunar://out/ resource). `check` (about two \
minutes), the tools that build, publish, clean and lock run as jobs, one per project. Tools named plugin_<command> come from the project's locked \
plugins and run in a sandbox without network. Errors carry `code`, `hint` and `next` (lunar \
commands; the skill lunar://skills/lunar/SKILL.md maps them to tools).";

pub struct Server {
    lunar: Arc<Lunar>,
    root: Option<PathBuf>,
    store: Option<Store>,
    /// The plugin tools of the last `plugin list`, for `get_tool`.
    plugin_tools: Mutex<Arc<Vec<PluginTool>>>,
    /// The questions to the user that wait for their answer.
    questions: Questions,
    /// Held while `trust_add` runs: two calls at once would each read
    /// trust.toml and write it back, and one change would be lost.
    trust: tokio::sync::Mutex<()>,
}

impl Server {
    pub fn new(lunar: Lunar, root: Option<PathBuf>) -> Self {
        let store = root.as_deref().map(Store::new);
        Self {
            lunar: Arc::new(lunar),
            root,
            store,
            plugin_tools: Mutex::default(),
            questions: Questions::default(),
            trust: tokio::sync::Mutex::default(),
        }
    }

    /// The tools of the project's locked command plugins
    /// ([`plugins::from_list`]), read from `lunar plugin list` now. None
    /// without a project.
    async fn plugin_tools(&self, context: &RequestContext<RoleServer>) -> Arc<Vec<PluginTool>> {
        if self.store.is_none() {
            return Arc::default();
        }
        let argv = ["plugin".to_string(), "list".to_string()];
        let tools = match self
            .lunar
            .run(&argv, context.ct.clone().cancelled_owned())
            .await
        {
            Run::Done(printed) => plugins::from_list(&child::document(&printed)),
            _ => Vec::new(),
        };
        let tools = Arc::new(tools);
        *self
            .plugin_tools
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = Arc::clone(&tools);
        tools
    }

    /// Whether `tool` is in the list for a client with or without the
    /// tasks extension. A tool that asks the user is listed only for a
    /// client that can show a form (`form`).
    fn listed(&self, tool: Tool, tasks: bool, form: bool) -> bool {
        if tool.needs_project() && self.store.is_none() {
            return false;
        }
        !(tool.is_job_tool() && tasks) && (form || !tool.confirms())
    }

    fn mcp_tool(tool: Tool) -> McpTool {
        let schema = match tool.input_schema() {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        McpTool::new(tool.name(), tool.description(), Arc::new(schema))
            .with_title(tool.title())
            .with_annotations(
                ToolAnnotations::with_title(tool.title())
                    .read_only(tool.read_only())
                    .destructive(tool.destructive())
                    .idempotent(tool.read_only())
                    .open_world(tool.open_world()),
            )
    }

    /// A plugin's tool: read-only, since the plugin runs in a sandbox
    /// without network that writes only its own run directory, and the
    /// server never passes `--out`.
    fn plugin_mcp_tool(tool: &PluginTool) -> McpTool {
        McpTool::new(
            tool.name.clone(),
            tool.description.clone(),
            Arc::new(tool.schema.clone()),
        )
        .with_title(tool.title.clone())
        .with_annotations(
            ToolAnnotations::with_title(tool.title.clone())
                .read_only(true)
                .destructive(false)
                .idempotent(true)
                .open_world(false),
        )
    }

    /// A call of a plugin's tool: `lunar <command> --input=<arguments>`,
    /// like any other call (30 s, summarized, stored).
    async fn plugin_call(
        &self,
        tool: &PluginTool,
        arguments: Option<Map<String, Value>>,
        context: &RequestContext<RoleServer>,
    ) -> CallToolResult {
        let argv = match plugins::argv(tool, arguments) {
            Ok(argv) => argv,
            Err(err) => return Self::error_result(argument_doc(&err)),
        };
        let run = self
            .lunar
            .run(&argv, context.ct.clone().cancelled_owned())
            .await;
        match Self::unfinished(run) {
            Ok(printed) => {
                let mut lines = Vec::new();
                child::stderr_lines(&printed.stderr, &mut lines);
                let doc = child::document(&printed);
                self.finish(
                    &tool.name,
                    &Rule::Generic,
                    &Shape::default(),
                    doc,
                    printed.code,
                    lines,
                    None,
                )
            }
            Err(doc) => Self::error_result(doc),
        }
    }

    /// The result of a call from lunar's document: stores the whole
    /// document (as `out` when given, once), shapes it as asked and adds
    /// the `mcp` key.
    #[expect(
        clippy::too_many_arguments,
        reason = "one call site per kind of result"
    )]
    fn finish(
        &self,
        name: &str,
        rule: &Rule,
        shape: &Shape,
        doc: Map<String, Value>,
        exit_code: Option<i32>,
        mut stderr: Vec<String>,
        out: Option<String>,
    ) -> CallToolResult {
        let is_error = doc.contains_key("error");
        let mut stored = None;
        if !is_error && let Some(store) = &self.store {
            let bytes = serde_json::to_vec(&doc).unwrap_or_default();
            let saved = match out {
                Some(name) => store.save_as(&name, &bytes).map(|()| name),
                None => store.save(name, &bytes),
            };
            match saved {
                Ok(name) => stored = Some(name),
                Err(err) => stderr.push(format!(
                    "note: mcp: the whole document was not stored: {err}"
                )),
            }
        }
        let full = stored
            .as_deref()
            .zip(self.store.as_ref())
            .map(|(name, store)| store.out_path(name).display().to_string());
        let mcp = child::mcp_key(exit_code, &stderr, full.as_deref());
        let shaped = summary::shape(&Value::Object(doc), rule, shape, mcp);
        let mut result = if is_error {
            CallToolResult::structured_error(shaped)
        } else {
            CallToolResult::structured(shaped)
        };
        if let Some(name) = stored {
            result.content.push(ContentBlock::resource_link(
                Resource::new(format!("{OUT_PREFIX}{name}"), name)
                    .with_description("The whole JSON document of this call")
                    .with_mime_type("application/json"),
            ));
        }
        result
    }

    fn error_result(doc: Map<String, Value>) -> CallToolResult {
        CallToolResult::structured_error(crate::error::with_mcp(
            doc,
            child::mcp_key(None, &[], None),
        ))
    }

    /// The document of a child that did not finish.
    fn unfinished(run: Run) -> Result<child::Printed, Map<String, Value>> {
        match run {
            Run::Done(printed) => Ok(printed),
            Run::TimedOut => Err(error_doc(
                "mcp.timeout",
                &format!(
                    "lunar did not finish within {} seconds and was ended",
                    child::TIMEOUT.as_secs()
                ),
                None,
                "run the command in a terminal; check, build, verify_qemu, kmi_check, package, publish, clean and lock run as jobs, without this limit",
                &[],
                1,
            )),
            Run::Cancelled => Err(error_doc(
                "mcp.child_failed",
                "the call was cancelled",
                None,
                "call the tool again",
                &[],
                1,
            )),
            Run::TooBig => Err(error_doc(
                "mcp.child_failed",
                &format!(
                    "lunar printed more than {} MiB and was ended",
                    child::OUTPUT_LIMIT >> 20
                ),
                None,
                "run the command in a terminal",
                &[],
                1,
            )),
            Run::NotStarted(why) => Err(error_doc(
                "mcp.child_failed",
                &format!("lunar did not start: {why}"),
                None,
                "check that the lunar binary of the server is still there",
                &[],
                1,
            )),
        }
    }

    async fn single(
        &self,
        request: &Request,
        context: &RequestContext<RoleServer>,
    ) -> CallToolResult {
        let run = self
            .lunar
            .run(&request.argv, context.ct.clone().cancelled_owned())
            .await;
        match Self::unfinished(run) {
            Ok(printed) => {
                let mut lines = Vec::new();
                child::stderr_lines(&printed.stderr, &mut lines);
                let doc = child::document(&printed);
                self.finish(
                    request.tool.name(),
                    &request.rule,
                    &request.shape,
                    doc,
                    printed.code,
                    lines,
                    None,
                )
            }
            Err(doc) => Self::error_result(doc),
        }
    }

    /// `project`: six commands, each a part of the document that fails on
    /// its own. A tool pin mismatch is said once, at the top.
    async fn project(
        &self,
        request: &Request,
        context: &RequestContext<RoleServer>,
    ) -> CallToolResult {
        let mut set = tokio::task::JoinSet::new();
        for (index, (_, argv)) in PROJECT_PARTS.iter().enumerate() {
            let lunar = Arc::clone(&self.lunar);
            let argv: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
            let cancelled = context.ct.clone().cancelled_owned();
            set.spawn(async move { (index, lunar.run(&argv, cancelled).await) });
        }
        let mut runs: Vec<Option<Run>> = PROJECT_PARTS.iter().map(|_| None).collect();
        while let Some(joined) = set.join_next().await {
            if let Ok((index, run)) = joined {
                runs[index] = Some(run);
            }
        }
        let mut doc = Map::new();
        doc.insert("schema_version".into(), json!(1));
        doc.insert(
            "project".into(),
            json!(self.root.as_ref().map(|r| r.display().to_string())),
        );
        let mut mismatch = None;
        let mut lines = Vec::new();
        let mut exit_code = Some(0);
        let mut parts = Map::new();
        for ((key, _), run) in PROJECT_PARTS.iter().zip(runs) {
            let part = match run.map(Self::unfinished) {
                Some(Ok(printed)) => {
                    child::stderr_lines(&printed.stderr, &mut lines);
                    if printed.code != Some(0) && exit_code == Some(0) {
                        exit_code = printed.code;
                    }
                    child::document(&printed)
                }
                Some(Err(doc)) => doc,
                None => error_doc("mcp.child_failed", "the part did not run", None, "", &[], 1),
            };
            parts.insert((*key).to_string(), project_part(key, part, &mut mismatch));
        }
        if let Some(message) = mismatch {
            doc.insert("tool_mismatch".into(), json!(message));
        }
        doc.extend(parts);
        self.finish(
            request.tool.name(),
            &Rule::Generic,
            &request.shape,
            doc,
            exit_code,
            lines,
            None,
        )
    }

    /// The result of a finished job, shaped like the tool that started it.
    fn job_result(&self, store: &Store, job: &Job, shape: &Shape) -> CallToolResult {
        let (doc, code, lines) = job::result(store, job);
        let rule = job.tool.job_rule();
        if job.state.finished() && job.state != State::Cancelled {
            // A job's document is stored once, however often it is read.
            let out = format!("{}-{}.json", job.tool.name(), job.id);
            self.finish(job.tool.name(), &rule, shape, doc, code, lines, Some(out))
        } else {
            let mut doc = doc;
            doc.insert("mcp".into(), child::mcp_key(job.exit_code, &lines, None));
            CallToolResult::structured(Value::Object(doc))
        }
    }

    /// A call of a tool that runs as a job: starts the job (or joins the
    /// one with the same command line), then returns a task, or waits for
    /// the result at most `wait_seconds`.
    async fn job(
        &self,
        request: &Request,
        tasks: bool,
        context: &RequestContext<RoleServer>,
    ) -> CallToolResponse {
        let Some(store) = &self.store else {
            return Self::error_result(no_project()).into();
        };
        // A start may wait a moment for the lock: off the async threads.
        let started = {
            let (store, lunar, request) = (store.clone(), self.lunar.clone(), request.clone());
            tokio::task::spawn_blocking(move || job::start(&store, &lunar, &request)).await
        };
        let id = match started {
            Ok(Ok(Started::New(id) | Started::Same(id))) => id,
            Ok(Err(doc)) => return Self::error_result(doc).into(),
            Err(err) => {
                return Self::error_result(error_doc(
                    "runtime.failed",
                    &format!("starting the job: {err}"),
                    None,
                    "call the tool again",
                    &[],
                    1,
                ))
                .into();
            }
        };
        let job = match job::find(store, &id) {
            Ok(job) => job,
            Err(doc) => return Self::error_result(doc).into(),
        };
        if tasks {
            return CallToolResponse::Task(CreateTaskResult::new(task_of(&job)));
        }
        let deadline = Instant::now() + Duration::from_secs(request.wait);
        let mut job = job;
        // A cancelled call stops waiting; the job runs on and stays
        // readable with job_status and job_result.
        while !job.state.finished() && Instant::now() < deadline {
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(500)) => {}
                () = context.ct.cancelled() => break,
            }
            job = match job::find(store, &id) {
                Ok(job) => job,
                Err(doc) => return Self::error_result(doc).into(),
            };
        }
        self.job_result(store, &job, &request.shape).into()
    }

    /// Cancels the job `id` and waits, at most [`job::CANCEL_WAIT`], until
    /// its supervisor has stopped it.
    async fn cancel(&self, store: &Store, id: &str) -> Result<Job, Map<String, Value>> {
        let mut job = job::request_cancel(store, id)?;
        let deadline = Instant::now() + job::CANCEL_WAIT;
        while job.state == State::Running && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
            job = job::find(store, id)?;
        }
        Ok(job)
    }

    /// A call of a tool that asks the user first. The first call asks: on
    /// protocol 2026-07-28 it answers `input_required` with the form and a
    /// handle as `requestState`, and the retry brings the answer; on older
    /// protocols the server sends `elicitation/create` and waits. What runs
    /// is what the question showed. `raw` are the call's arguments, for the
    /// command line of an export.
    async fn confirmed(
        &self,
        request: Request,
        raw: Option<Map<String, Value>>,
        (responses, state): (Option<InputResponses>, Option<String>),
        tasks: bool,
        context: &RequestContext<RoleServer>,
    ) -> CallToolResponse {
        let tool = request.tool;
        let (Some(store), Some(root)) = (&self.store, self.root.as_deref()) else {
            return Self::error_result(no_project()).into();
        };
        if let Some(handle) = state.as_deref()
            && let Some(ready) = self.questions.take(handle, &request)
        {
            let answer = confirm::answer_in(responses.as_ref())
                .ok_or("the client sent no answer")
                .and_then(|answer| confirm::agreed(&answer));
            return match answer {
                Ok(()) => self.run_confirmed(&ready, tasks, context).await,
                Err(why) => Self::error_result(confirm::declined(tool, why)).into(),
            };
        }
        // A first call, or a retry whose handle is unknown, used, too old
        // or for another call: ask.
        if tool.is_job()
            && let Err(doc) = job::check_free(store)
        {
            return Self::error_result(doc).into();
        }
        let mut ready = request.clone();
        let mut removals = None;
        match tool {
            Tool::Clean => {
                let mut argv = request.argv.clone();
                argv.push("--dry-run".into());
                let cancelled = context.ct.clone().cancelled_owned();
                let run = self.lunar.run_within(&argv, DRY_RUN_LIMIT, cancelled).await;
                if matches!(run, Run::TimedOut) {
                    return Self::error_result(error_doc(
                        "mcp.timeout",
                        &format!(
                            "the dry run of clean did not finish within {} minutes and was ended; nothing was removed",
                            DRY_RUN_LIMIT.as_secs() / 60
                        ),
                        None,
                        "run lunar clean in a terminal",
                        &[],
                        1,
                    ))
                    .into();
                }
                let printed = match Self::unfinished(run) {
                    Ok(printed) => printed,
                    Err(doc) => return Self::error_result(doc).into(),
                };
                let mut lines = Vec::new();
                child::stderr_lines(&printed.stderr, &mut lines);
                let doc = child::document(&printed);
                removals = (printed.code == Some(0) && !doc.contains_key("error"))
                    .then(|| confirm::removals(&doc))
                    .flatten();
                if removals.is_none() {
                    // A failed dry run, or nothing to remove: its document,
                    // and nobody is asked.
                    return self
                        .finish(
                            tool.name(),
                            &request.rule,
                            &request.shape,
                            doc,
                            printed.code,
                            lines,
                            None,
                        )
                        .into();
                }
            }
            Tool::Publish => {
                let id = match job::export_id(store) {
                    Ok(id) => id,
                    Err(doc) => return Self::error_result(doc).into(),
                };
                let mut arguments = raw.unwrap_or_default();
                arguments.insert("out_id".into(), Value::String(id));
                ready = match tool.parse_stored(Some(arguments), Some(root)) {
                    Ok(ready) => ready,
                    Err(err) => return Self::error_result(argument_doc(&err)).into(),
                };
            }
            _ => {}
        }
        let message = confirm::message(root, &self.lunar.program, &ready, removals);
        let form = ElicitRequest::new(confirm::form(message));
        if context
            .protocol_version()
            .is_some_and(|version| version >= ProtocolVersion::V_2026_07_28)
        {
            let Some(handle) = self.questions.keep(request.argv.clone(), ready) else {
                return Self::error_result(error_doc(
                    "runtime.failed",
                    "the kernel's random source cannot be read, so the question has no handle",
                    None,
                    "check /dev/urandom",
                    &[],
                    1,
                ))
                .into();
            };
            let mut requests = InputRequests::new();
            requests.insert(confirm::FORM_KEY.into(), InputRequest::Elicitation(form));
            return InputRequiredResult::new(Some(requests), Some(handle)).into();
        }
        let asked = context
            .peer
            .send_request(ServerRequest::ElicitRequest(form));
        let answer = tokio::select! {
            answer = asked => answer,
            () = context.ct.cancelled() => {
                return Self::error_result(confirm::declined(tool, "the call was cancelled")).into();
            }
        };
        let agreed = match answer {
            Ok(ClientResult::ElicitResult(answer)) => {
                confirm::agreed(&answer).map_err(str::to_string)
            }
            Ok(_) => Err("the client answered something else".to_string()),
            Err(err) => Err(format!("the client could not ask the user: {err}")),
        };
        match agreed {
            Ok(()) => self.run_confirmed(&ready, tasks, context).await,
            Err(why) => Self::error_result(confirm::declined(tool, &why)).into(),
        }
    }

    /// Runs a call the user agreed to.
    async fn run_confirmed(
        &self,
        request: &Request,
        tasks: bool,
        context: &RequestContext<RoleServer>,
    ) -> CallToolResponse {
        if request.tool.is_job() {
            if request.tool == Tool::Publish
                && let Some(store) = &self.store
                && let Err(doc) = job::publish_dir(store)
            {
                return Self::error_result(doc).into();
            }
            self.job(request, tasks, context).await
        } else {
            let _trust = self.trust.lock().await;
            self.single(request, context).await.into()
        }
    }

    async fn job_tool(&self, request: &Request) -> CallToolResult {
        let Some(store) = &self.store else {
            return Self::error_result(no_project());
        };
        let id = request.job.as_deref().unwrap_or_default();
        let found = match request.tool {
            Tool::JobCancel => self.cancel(store, id).await,
            _ => job::find(store, id),
        };
        let job = match found {
            Ok(job) => job,
            Err(doc) => return Self::error_result(doc),
        };
        match request.tool {
            Tool::JobResult => self.job_result(store, &job, &request.shape),
            _ => {
                let mut doc = job.status_doc();
                doc.insert("mcp".into(), child::mcp_key(job.exit_code, &[], None));
                CallToolResult::structured(Value::Object(doc))
            }
        }
    }
}

fn no_project() -> Map<String, Value> {
    error_doc(
        "project.not_found",
        "the server runs without a project",
        None,
        "start `lunar mcp` in the project or give it --project <dir>",
        &[],
        4,
    )
}

/// A part of the `project` document: lunar's document without its
/// `schema_version`, profile names only, the host checks that are not ok;
/// an error as its code and message.
fn project_part(key: &str, mut part: Map<String, Value>, mismatch: &mut Option<String>) -> Value {
    if let Some(error) = part.get("error") {
        let code = error.get("code").cloned().unwrap_or(Value::Null);
        if code == "lock.tool_mismatch" {
            if mismatch.is_none() {
                *mismatch = error
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            return json!({ "error": { "code": code } });
        }
        return json!({ "error": { "code": code, "message": error.get("message").cloned().unwrap_or(Value::Null) } });
    }
    part.remove("schema_version");
    match key {
        "profiles" => {
            if let Some(Value::Array(profiles)) = part.get("profiles") {
                let names: Vec<Value> = profiles
                    .iter()
                    .filter_map(|p| p.get("name").cloned())
                    .collect();
                return Value::Array(names);
            }
        }
        "doctor" => {
            if let Some(Value::Array(checks)) = part.get_mut("checks") {
                checks.retain(|c| c.get("status").and_then(Value::as_str) != Some("ok"));
            }
        }
        _ => {}
    }
    Value::Object(part)
}

/// The task of a job.
fn task_of(job: &Job) -> Task {
    let status = match job.state {
        State::Running => rmcp::model::TaskStatus::Working,
        State::Cancelled => rmcp::model::TaskStatus::Cancelled,
        _ => rmcp::model::TaskStatus::Completed,
    };
    let mut task = Task::new(
        job.id.clone(),
        status,
        job.started.clone(),
        crate::sys::rfc3339(crate::sys::now_secs()),
    )
    .with_ttl_ms(TASK_TTL_MS)
    .with_poll_interval_ms(POLL_SECONDS * 1000);
    if job.state == State::Running {
        task = task.with_status_message(format!("running for {} s", job.seconds()));
    }
    task
}

fn skill() -> Skill {
    Skill::new(
        SKILL_URI,
        SkillFrontmatter::new("lunar", SKILL_DESCRIPTION),
        SkillResources::Files(vec![SkillResource::from_bytes(
            SKILL_URI,
            SKILL_MD.as_bytes(),
        )]),
    )
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .enable_tasks()
                .enable_skills()
                .build(),
        )
        .with_instructions(INSTRUCTIONS);
        info.server_info = Implementation::new("lunar", env!("CARGO_PKG_VERSION"));
        info
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let caps = context.client_capabilities();
        let tasks = caps.as_ref().is_some_and(|caps| caps.supports_tasks());
        let form = confirm::supports_form(caps.as_ref());
        let plugin_tools = self.plugin_tools(&context).await;
        Ok(ListToolsResult::with_all_items(
            TOOLS
                .into_iter()
                .filter(|tool| self.listed(*tool, tasks, form))
                .map(Self::mcp_tool)
                .chain(plugin_tools.iter().map(Self::plugin_mcp_tool))
                .collect(),
        ))
    }

    fn get_tool(&self, name: &str) -> Option<McpTool> {
        Tool::by_name(name).map(Self::mcp_tool).or_else(|| {
            self.plugin_tools
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .iter()
                .find(|t| t.name == name)
                .map(Self::plugin_mcp_tool)
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let caps = context.client_capabilities();
        let tasks = caps.as_ref().is_some_and(|caps| caps.supports_tasks());
        let form = confirm::supports_form(caps.as_ref());
        let Some(tool) =
            Tool::by_name(&request.name).filter(|tool| self.listed(*tool, tasks, true))
        else {
            if request.name.starts_with(plugins::PREFIX) {
                // Read the list again for each call: the lock, the trust or
                // the project's plugins may have changed since it was read,
                // and the call must run only a tool that the list has now.
                let tools = self.plugin_tools(&context).await;
                if let Some(tool) = tools.iter().find(|t| t.name == request.name).cloned() {
                    return Ok(self
                        .plugin_call(&tool, request.arguments, &context)
                        .await
                        .into());
                }
            }
            return Err(McpError::invalid_params(
                format!("unknown tool {}", request.name),
                None,
            ));
        };
        if tool.confirms() && !form {
            return Ok(Self::error_result(confirm::not_exposed(tool)).into());
        }
        let raw = request.arguments.clone();
        let parsed = match tool.parse(request.arguments, self.root.as_deref()) {
            Ok(parsed) => parsed,
            Err(err) => return Ok(Self::error_result(argument_doc(&err)).into()),
        };
        // publish without an export only lists: nothing to ask.
        if tool.confirms() && (tool != Tool::Publish || parsed.export) {
            let answer = (request.input_responses, request.request_state);
            return Ok(self.confirmed(parsed, raw, answer, tasks, &context).await);
        }
        Ok(match tool {
            Tool::Project => self.project(&parsed, &context).await.into(),
            tool if tool.is_job() => self.job(&parsed, tasks, &context).await,
            Tool::JobStatus | Tool::JobResult | Tool::JobCancel => {
                self.job_tool(&parsed).await.into()
            }
            _ => self.single(&parsed, &context).await.into(),
        })
    }

    async fn get_task(
        &self,
        request: GetTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetTaskResult, McpError> {
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| McpError::invalid_params("no tasks without a project", None))?;
        let job = job::find(store, &request.task_id).map_err(|_| {
            McpError::invalid_params(format!("unknown task {}", request.task_id), None)
        })?;
        let payload = match job.state {
            State::Running => TaskPayload::Working,
            State::Cancelled => TaskPayload::Cancelled,
            _ => {
                // Shaped as the call that started the job asked.
                let result = self.job_result(store, &job, &job.shape);
                let result = match serde_json::to_value(result) {
                    Ok(Value::Object(map)) => map,
                    _ => Map::new(),
                };
                TaskPayload::Completed { result }
            }
        };
        Ok(GetTaskResult::new(DetailedTask::new(
            task_of(&job),
            payload,
        )))
    }

    async fn cancel_task(
        &self,
        request: CancelTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| McpError::invalid_params("no tasks without a project", None))?;
        self.cancel(store, &request.task_id)
            .await
            .map(|_| ())
            .map_err(|_| {
                McpError::invalid_params(format!("unknown task {}", request.task_id), None)
            })
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let mut resources = vec![
            Resource::new(SKILL_URI, "SKILL.md")
                .with_description("How to use these tools")
                .with_mime_type("text/markdown"),
        ];
        for (uri, name, _) in DOCS {
            resources.push(Resource::new(uri, name).with_mime_type("text/markdown"));
        }
        Ok(ListResourcesResult::with_all_items(resources))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let uri = request.uri;
        let text = |text: String, mime: &str| {
            Ok(
                ReadResourceResult::new(vec![ResourceContents::TextResourceContents {
                    uri: uri.clone(),
                    mime_type: Some(mime.to_string()),
                    text,
                    meta: None,
                }])
                .into(),
            )
        };
        if uri == SKILL_URI {
            return text(SKILL_MD.to_string(), "text/markdown");
        }
        if let Some((_, _, body)) = DOCS.iter().find(|(u, _, _)| *u == uri) {
            return text((*body).to_string(), "text/markdown");
        }
        if let Some(name) = uri.strip_prefix(OUT_PREFIX)
            && store::is_out_name(name)
            && let Some(store) = &self.store
        {
            return match store.read_out(name) {
                Ok(bytes) => text(
                    String::from_utf8_lossy(&bytes).into_owned(),
                    "application/json",
                ),
                Err(err) => Err(McpError::resource_not_found(
                    format!("{uri}: {err} (documents are kept for a day)"),
                    None,
                )),
            };
        }
        Err(McpError::resource_not_found(
            format!("no resource {uri}"),
            None,
        ))
    }

    async fn list_skills(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListSkillsResult, McpError> {
        Ok(ListSkillsResult::with_all_items(vec![skill()]))
    }

    async fn get_skill(
        &self,
        request: GetSkillRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetSkillResult, McpError> {
        if request.uri == SKILL_URI {
            Ok(GetSkillResult::new(skill()))
        } else {
            Err(McpError::invalid_params(
                format!("no skill {}", request.uri),
                None,
            ))
        }
    }
}
