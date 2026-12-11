// SPDX-License-Identifier: Apache-2.0
//! Asking the user before a tool writes (elicitation): one form with a
//! read-only text that says what will run and one boolean, `confirm`.
//!
//! On protocol `2026-07-28` the call answers `input_required` with the
//! form and an opaque `requestState`; the client asks the user and calls
//! the tool again with the answer and the state. The state is the handle of
//! what the server keeps: the tool and the command line it showed, so that
//! the call that runs is the one the user was asked about, with the same
//! arguments. A handle works once, for [`TTL`]. On `2025-11-25` the server
//! sends `elicitation/create` and waits for the answer within the call.
//!
//! The question is not a safety boundary: a client may answer it without a
//! person (a hook of the client, a program). It keeps a model from writing
//! by mistake, like lunar's `[y/N]` on a terminal. lunar itself runs with
//! `--json` and asks nothing, so it trusts only what trust.toml lists.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rmcp::model::{
    ClientCapabilities, ElicitRequestParams, ElicitResult, ElicitationAction, ElicitationSchema,
    InputResponses,
};
use serde_json::{Map, Value};

use crate::error::error_doc;
use crate::tools::{Request, Tool};

/// The key of the form in `inputRequests` and of its one field.
pub(crate) const FORM_KEY: &str = "confirm";
/// How long an answer to a question is taken.
const TTL: Duration = Duration::from_secs(15 * 60);
/// The most questions waiting for their answer; the oldest goes first.
const WAITING_MAX: usize = 32;
/// The most paths a question lists.
const PATHS_SHOWN: usize = 20;

/// Whether the client can show a form: it declares elicitation with `form`,
/// or with neither `form` nor `url` (the form of protocol 2025-06-18).
pub(crate) fn supports_form(caps: Option<&ClientCapabilities>) -> bool {
    caps.and_then(|caps| caps.elicitation.as_ref())
        .is_some_and(|e| e.form.is_some() || e.url.is_none())
}

/// A question that waits for its answer.
struct Waiting {
    /// The command line the user was shown, before the server added its
    /// own arguments: the retry must give the same.
    shown: Vec<String>,
    minutes: u64,
    /// What runs once the user agrees.
    request: Request,
    asked: Instant,
}

/// The questions of protocol 2026-07-28 that wait for their answer, by
/// handle.
#[derive(Default)]
pub(crate) struct Questions {
    waiting: Mutex<HashMap<String, Waiting>>,
}

impl Questions {
    /// Keeps the question about `request` (shown as the command line
    /// `shown`) and returns its handle; `None` when the kernel's random
    /// source cannot be read.
    pub(crate) fn keep(&self, shown: Vec<String>, request: Request) -> Option<String> {
        let handle = crate::sys::random_token()?;
        let mut waiting = self.waiting.lock().unwrap_or_else(|e| e.into_inner());
        waiting.retain(|_, w| w.asked.elapsed() < TTL);
        while waiting.len() >= WAITING_MAX {
            let oldest = waiting
                .iter()
                .min_by_key(|(_, w)| w.asked)
                .map(|(handle, _)| handle.clone())?;
            waiting.remove(&oldest);
        }
        waiting.insert(
            handle.clone(),
            Waiting {
                shown,
                minutes: request.minutes,
                request,
                asked: Instant::now(),
            },
        );
        Some(handle)
    }

    /// The request of the question `handle`, which is answered now: when
    /// the retry `retry` is the call that was shown. A handle is taken once,
    /// whatever the retry; an unknown or old one is `None`.
    pub(crate) fn take(&self, handle: &str, retry: &Request) -> Option<Request> {
        let waiting = self
            .waiting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(handle)?;
        let same = waiting.request.tool == retry.tool
            && waiting.shown == retry.argv
            && waiting.minutes == retry.minutes;
        (same && waiting.asked.elapsed() < TTL).then_some(waiting.request)
    }
}

/// The form of the question `message`.
pub(crate) fn form(message: String) -> ElicitRequestParams {
    let schema = ElicitationSchema::builder()
        .required_bool_with(FORM_KEY, |field| {
            field
                .title("Confirm")
                .description("Run the command above")
                .with_default(false)
        })
        .build_unchecked();
    ElicitRequestParams::FormElicitationParams {
        meta: None,
        message,
        requested_schema: schema,
    }
}

/// Whether the user agreed: accepted the form with `confirm` true. Else
/// why not.
pub(crate) fn agreed(answer: &ElicitResult) -> Result<(), &'static str> {
    match answer.action {
        ElicitationAction::Accept => match answer.content.as_ref().and_then(|c| c.get(FORM_KEY)) {
            Some(Value::Bool(true)) => Ok(()),
            _ => Err("the user did not confirm"),
        },
        ElicitationAction::Decline => Err("the user declined"),
        ElicitationAction::Cancel => Err("the user dismissed the question"),
        _ => Err("the client answered with an unknown action"),
    }
}

/// The answer to the form in the `inputResponses` of a retry.
pub(crate) fn answer_in(responses: Option<&InputResponses>) -> Option<ElicitResult> {
    let value = responses?.get(FORM_KEY)?;
    serde_json::from_value(value.clone()).ok()
}

/// `mcp.not_exposed`: the tool needs a client that can ask the user.
pub(crate) fn not_exposed(tool: Tool) -> Map<String, Value> {
    error_doc(
        "mcp.not_exposed",
        &format!(
            "{} asks the user before it writes, and this client did not declare elicitation (form)",
            tool.name()
        ),
        Some(
            "the tools that publish, clean, trust and lock are listed only for a client that can show a form",
        ),
        "run the lunar command in a terminal, or use a client that supports elicitation",
        &[],
        4,
    )
}

/// `mcp.declined`: the user did not agree, or could not be asked.
pub(crate) fn declined(tool: Tool, why: &str) -> Map<String, Value> {
    error_doc(
        "mcp.declined",
        &format!("{} did not run: {why}", tool.name()),
        None,
        "call the tool again when the user wants it to run",
        &[],
        4,
    )
}

/// `text` for the form: every character other than printable ASCII and the
/// space escaped, so that a path cannot add lines or move the cursor, and
/// a backslash doubled, so that a name cannot pass for such an escape.
fn shown(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            BACKSLASH => format!("{BACKSLASH}{BACKSLASH}"),
            c if c.is_ascii_graphic() || c == ' ' => c.to_string(),
            c => c.escape_default().to_string(),
        })
        .collect()
}

const BACKSLASH: char = '\\';

/// `path` for the form like [`shown`], a byte that is not UTF-8 as `\xNN`:
/// two paths never show the same.
fn shown_path(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt as _;
    let mut text = String::new();
    for chunk in path.as_os_str().as_bytes().utf8_chunks() {
        text.push_str(&shown(chunk.valid()));
        for byte in chunk.invalid() {
            text.push_str(&format!("{BACKSLASH}x{byte:02x}"));
        }
    }
    text
}

/// `lunar <argv>` as the form shows it.
pub(crate) fn command(argv: &[String]) -> String {
    let words: Vec<String> = argv.iter().map(|a| shown(a)).collect();
    format!("lunar {}", words.join(" "))
}

/// The text of the question about `request`, which the lunar at `program`
/// runs in the project `root`. `clean` adds what its dry run lists
/// ([`removals`]).
pub(crate) fn message(
    root: &Path,
    program: &Path,
    request: &Request,
    removals: Option<String>,
) -> String {
    let what = match request.tool {
        Tool::Publish => format!(
            "Export the public snapshot of the vendor repository at its locked commit, as the project's publish command makes it, into\n  {}\nOnly that directory and the server's job record below .lunar/mcp are written; the export stays until it is removed.",
            out_of(&request.argv).map_or_else(String::new, shown)
        ),
        Tool::Clean => clean_text(&request.argv, removals),
        Tool::TrustAdd => trust_text(&request.argv),
        Tool::Lock => lock_text(&request.argv, program),
        _ => String::new(),
    };
    format!(
        "{what}\n\nProject: {}\nRuns: {}",
        shown_path(root),
        command(&request.argv)
    )
}

/// What `clean` removes: what its dry run listed, and what the list does
/// not show.
fn clean_text(argv: &[String], removals: Option<String>) -> String {
    let mut text = removals.unwrap_or_default();
    let has = |flag: &str| argv.iter().any(|a| a == flag);
    if has("--work") || has("--all") {
        text.push_str(
            "\nIt also prunes the git worktree records of the repositories cached in LUNAR_HOME.",
        );
    }
    if has("--all") {
        text.push_str("\nRemoving the container storage may run `podman system reset --force`.");
    }
    text
}

/// The directory of `--out=` on a command line.
fn out_of(argv: &[String]) -> Option<&str> {
    argv.iter().find_map(|a| a.strip_prefix("--out="))
}

fn trust_text(argv: &[String]) -> String {
    // `--locked trust add <url> [--plugins=<level>]`.
    let url = argv.get(3).map_or("", String::as_str);
    let level = argv.iter().find_map(|a| a.strip_prefix("--plugins="));
    let plugins = match level {
        Some("sandbox") => {
            "plugins = sandbox: its plugins may run in bubblewrap, without network, with the sources read-only"
        }
        Some(_) => "plugins = none: none of its plugins runs",
        None => "plugins: an entry trust.toml has keeps its level, a new one gets none",
    };
    format!(
        "Add this repository to trust.toml of the project:\n  {}\n  {plugins}\nlunar then accepts it in lunar.lock. The network and host levels and features = true are granted only in a terminal.",
        shown(url)
    )
}

fn lock_text(argv: &[String], program: &Path) -> String {
    let what = match argv.first().map(String::as_str) {
        Some("lock") => {
            // The command runs the file at `program` as it is then, which
            // a rebuild may have replaced since this server started.
            let tool = lunar_core::tool::running();
            format!(
                "Pin the lunar at\n  {}\nin lunar.lock [lunar], with the version and commit of that file when it runs (this server started as version {}, commit {}). The project's commands then run it once `lunar tool install` has built it.",
                shown_path(program),
                shown(&tool.version),
                shown(tool.commit.as_deref().unwrap_or("unknown"))
            )
        }
        Some("vendor") => "Lock the vendors: record their commits, branch module groups and declared plugins in lunar.lock, and remove the vendors that lunar.toml no longer declares.".to_string(),
        Some("devices") => "Lock the device data repositories: resolve the ref of each devices entry and replace the devices table of lunar.lock.".to_string(),
        _ if argv.len() > 2 => format!(
            "Lock the externals {}: resolve their refs and record the commits in lunar.lock.",
            argv[2..].iter().map(|a| shown(a)).collect::<Vec<_>>().join(", ")
        ),
        _ => "Lock every external: resolve the refs, record the commits in lunar.lock and remove the entries that lunar.toml no longer declares.".to_string(),
    };
    format!(
        "{what}\nA source that trust.toml does not list, or a plugin above the level of its repository, stops it (trust.unconfirmed) and nothing is written."
    )
}

/// What the dry run of `clean` (lunar's document `doc`) would remove, for
/// the question; `None` when it removes nothing.
pub(crate) fn removals(doc: &Map<String, Value>) -> Option<String> {
    let removed = doc.get("removed")?.as_array()?;
    if removed.is_empty() {
        return None;
    }
    let mb = |bytes: u64| bytes.div_ceil(1 << 20);
    let mut text = String::from(
        "Remove from LUNAR_HOME what these kinds of trees hold when the job starts; now that is:\n",
    );
    for item in removed.iter().take(PATHS_SHOWN) {
        let path = item.get("path").and_then(Value::as_str).unwrap_or("?");
        let bytes = item.get("bytes").and_then(Value::as_u64).unwrap_or(0);
        text.push_str(&format!("  {}  {} MB\n", shown(path), mb(bytes)));
    }
    if removed.len() > PATHS_SHOWN {
        text.push_str(&format!("  and {} more\n", removed.len() - PATHS_SHOWN));
    }
    let total = doc.get("freed_bytes").and_then(Value::as_u64).unwrap_or(0);
    text.push_str(&format!("{} MB in all.", mb(total)));
    if let Some(kept) = doc.get("kept").and_then(Value::as_array)
        && !kept.is_empty()
    {
        let kept: Vec<String> = kept.iter().filter_map(Value::as_str).map(shown).collect();
        text.push_str(&format!(" Kept: {}.", kept.join(", ")));
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(tool: Tool, args: Value) -> Request {
        tool.parse(args.as_object().cloned(), None).unwrap()
    }

    #[test]
    fn forms_need_a_client_that_declares_them() {
        let caps = |value: Value| serde_json::from_value::<ClientCapabilities>(value).unwrap();
        assert!(!supports_form(None));
        assert!(!supports_form(Some(&caps(json!({})))));
        assert!(supports_form(Some(&caps(json!({ "elicitation": {} })))));
        assert!(supports_form(Some(&caps(
            json!({ "elicitation": { "form": {} } })
        ))));
        assert!(!supports_form(Some(&caps(
            json!({ "elicitation": { "url": {} } })
        ))));
    }

    #[test]
    fn only_a_ticked_accept_agrees() {
        let answer = |value: Value| serde_json::from_value::<ElicitResult>(value).unwrap();
        assert!(
            agreed(&answer(
                json!({ "action": "accept", "content": { "confirm": true } })
            ))
            .is_ok()
        );
        assert!(
            agreed(&answer(
                json!({ "action": "accept", "content": { "confirm": false } })
            ))
            .is_err()
        );
        assert!(
            agreed(&answer(
                json!({ "action": "accept", "content": { "confirm": "true" } })
            ))
            .is_err()
        );
        assert!(agreed(&answer(json!({ "action": "accept" }))).is_err());
        assert!(agreed(&answer(json!({ "action": "decline" }))).is_err());
        assert!(agreed(&answer(json!({ "action": "cancel" }))).is_err());
        let responses = |value: Value| serde_json::from_value::<InputResponses>(value).unwrap();
        let ticked =
            responses(json!({ "confirm": { "action": "accept", "content": { "confirm": true } } }));
        assert!(answer_in(Some(&ticked)).is_some());
        assert!(answer_in(Some(&responses(json!({ "other": {} })))).is_none());
        assert!(answer_in(None).is_none());
    }

    #[test]
    fn an_answer_counts_once_and_for_the_call_that_was_shown() {
        let questions = Questions::default();
        let asked = request(Tool::Lock, json!({ "kind": "vendor" }));
        let handle = questions.keep(asked.argv.clone(), asked.clone()).unwrap();
        assert_eq!(handle.len(), 32);
        let other = request(Tool::Lock, json!({ "kind": "devices" }));
        // Another call takes the handle and runs nothing.
        assert!(questions.take(&handle, &other).is_none());
        assert!(questions.take(&handle, &asked).is_none());
        let handle = questions.keep(asked.argv.clone(), asked.clone()).unwrap();
        let longer = request(
            Tool::Lock,
            json!({ "kind": "vendor", "timeout_minutes": 300 }),
        );
        assert!(questions.take(&handle, &longer).is_none());
        let handle = questions.keep(asked.argv.clone(), asked.clone()).unwrap();
        assert_eq!(questions.take(&handle, &asked), Some(asked.clone()));
        assert!(questions.take(&handle, &asked).is_none());
        assert!(questions.take("unknown", &asked).is_none());
    }

    #[test]
    fn questions_are_bounded() {
        let questions = Questions::default();
        let asked = request(Tool::Lock, json!({ "kind": "tool" }));
        let first = questions.keep(asked.argv.clone(), asked.clone()).unwrap();
        for _ in 0..WAITING_MAX {
            questions.keep(asked.argv.clone(), asked.clone()).unwrap();
        }
        assert!(questions.take(&first, &asked).is_none());
    }

    #[test]
    fn messages_say_what_runs_and_escape_what_they_show() {
        let trust = request(
            Tool::TrustAdd,
            json!({ "url": "git@github.com:Org/Repo.git", "plugins": "sandbox" }),
        );
        let text = message(Path::new("/p"), Path::new("/bin/lunar"), &trust, None);
        assert!(text.contains("  github.com/Org/Repo\n"), "{text}");
        assert!(text.contains("plugins = sandbox"), "{text}");
        assert!(
            text.ends_with("Runs: lunar --locked trust add github.com/Org/Repo --plugins=sandbox"),
            "{text}"
        );
        let kept = request(Tool::TrustAdd, json!({ "url": "github.com/Org/Repo" }));
        assert!(
            message(Path::new("/p"), Path::new("/bin/lunar"), &kept, None)
                .contains("keeps its level")
        );
        let lock = request(Tool::Lock, json!({ "kind": "external", "ids": ["a", "b"] }));
        assert!(
            message(Path::new("/p"), Path::new("/bin/lunar"), &lock, None)
                .contains("externals a, b")
        );
        let all = request(Tool::Lock, json!({ "kind": "external" }));
        assert!(
            message(Path::new("/p"), Path::new("/bin/lunar"), &all, None)
                .contains("remove the entries")
        );
        let doc = json!({
            "dry_run": true,
            "removed": [{ "path": "/h/tmp/evil\n\u{1b}[2Jname", "bytes": 3 }],
            "kept": ["/h/keys"],
            "freed_bytes": 3,
        });
        let text = removals(doc.as_object().unwrap()).unwrap();
        let doc = json!({ "removed": [{ "path": "/h/a\\nb", "bytes": 0 }], "freed_bytes": 0 });
        let named = removals(doc.as_object().unwrap()).unwrap();
        assert!(named.contains("  /h/a\\\\nb  0 MB"), "{named}");
        let tool = request(Tool::Lock, json!({ "kind": "tool" }));
        let pin = message(Path::new("/p"), Path::new("/bin/lunar"), &tool, None);
        assert!(pin.contains("Pin the lunar at\n  /bin/lunar\n"), "{pin}");
        // Bytes that are not UTF-8 show as such, never as U+FFFD that
        // another name could show too.
        use std::os::unix::ffi::OsStrExt as _;
        let odd = Path::new(std::ffi::OsStr::from_bytes(b"/bin/lu\xffnar"));
        let pin = message(odd, odd, &tool, None);
        assert!(pin.contains("  /bin/lu\\xffnar\n"), "{pin}");
        assert!(pin.contains("Project: /bin/lu\\xffnar\n"), "{pin}");
        let near = Path::new("/bin/lu\u{fffd}nar");
        assert!(!message(near, near, &tool, None).contains("lu\\xffnar"));
        let all = request(Tool::Clean, json!({ "all": true }));
        let clean = message(
            Path::new("/p"),
            Path::new("/bin/lunar"),
            &all,
            Some("x".into()),
        );
        assert!(clean.contains("prunes the git worktree") && clean.contains("podman system reset"));
        assert!(
            text.contains("/h/tmp/evil\\n\\u{1b}[2Jname  1 MB"),
            "{text}"
        );
        assert!(text.contains("Kept: /h/keys."), "{text}");
        let none = json!({ "removed": [], "freed_bytes": 0 });
        assert!(removals(none.as_object().unwrap()).is_none());
    }
}
