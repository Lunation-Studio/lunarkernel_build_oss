// SPDX-License-Identifier: Apache-2.0
//! The JSON Schemas (draft 2020-12) of the three plugin files, printed by
//! `lunar schema plugin`, `plugin-context` and `plugin-result` and
//! committed in `docs/en/spec/`: `plugin.toml` ([`manifest`], the rules of
//! [`super::discover::check`]), `context.json` ([`context`], what lunar
//! writes) and `result.json` ([`result`], what lunar accepts). The tests
//! keep them in step with the types.
//!
//! `plugin.toml` rejects unknown keys, as lunar does. The context and the
//! result do not: the protocol only ever adds fields, and readers ignore
//! the ones they do not know. What a schema cannot say is left to lunar:
//! that a plugin's name is its directory's, that the result names the
//! plugin and the build of the context, and that its artifacts exist.

use serde_json::{Value, json};

use super::keys::KeyLayer;
use super::{DEFAULT_TIMEOUT, MAX_TIMEOUT};
use lunar_plugin_api::SCHEMA_VERSION;

const DRAFT: &str = "https://json-schema.org/draft/2020-12/schema";

/// An artifact as crate::plugin::run checks it: a relative path of Normal
/// and `.` components, at least one Normal, the first of which is not one
/// of the names lunar keeps for itself. `[\s\S]` is any character, line
/// terminators included, and `(?![\s\S])` the end of the text, in every
/// regular expression dialect (`$` also matches before a final newline in
/// some).
const ARTIFACT: &str = r"^(?!/)(?!([\s\S]*/)?\.\.(/|(?![\s\S])))(?!(\./+)*(run\.json|result\.json|context\.json|run\.log)(/|(?![\s\S])))(?=([\s\S]*/)?(?!\.(/|(?![\s\S])))[^/])[\s\S]+(?![\s\S])";

/// The schema of `plugin.toml`.
pub fn manifest() -> Value {
    // A relative path of Normal and `.` components, as
    // crate::plugin::discover::check takes entry.exec[0].
    let relative = r"^(?!/)(?!(.*/)?\.\.(/|$)).+$";
    // The same, with a component other than `.`, as
    // crate::plugin::command::mcp takes an input schema.
    let input = r"^(?!/)(?!(.*/)?\.\.(/|$))(?=(.*/)?(?!\.(/|$))[^/]).+$";
    json!({
        "$schema": DRAFT,
        "title": "plugin.toml",
        "description": "The manifest of a lunar plugin in its directory. lunar also requires that name is the directory's name, that each key of keys is under [unsafe] or under table, that table has a key, and that each key of mcp is one of commands. Only locked vendor plugins provide commands.",
        "type": "object",
        "additionalProperties": false,
        "required": ["schema", "name", "version"],
        "anyOf": [{"required": ["entry"]}, {"required": ["keys"]}],
        "dependentRequired": {"permission": ["entry"], "timeout": ["entry"], "hooks": ["entry"], "gates": ["hooks"], "inspect": ["hooks"], "data": ["hooks"], "commands": ["entry"], "reads": ["commands"], "mcp": ["commands"]},
        "if": {"anyOf": [{"required": ["hooks"], "properties": {"hooks": {"minItems": 1}}}, {"required": ["commands"]}]},
        "then": {"properties": {"permission": {"const": "sandbox"}}},
        "properties": {
            "schema": {
                "description": "Format version of this file.",
                "const": SCHEMA_VERSION,
            },
            "name": {
                "description": "The plugin's name, which is also its directory's name.",
                "type": "string",
                "pattern": "^[a-z0-9][a-z0-9-]{0,62}$",
            },
            "version": {
                "description": "The plugin's version, any text that is not blank.",
                "type": "string",
                "pattern": r"\S",
            },
            "description": {
                "description": "One sentence on what the plugin checks.",
                "type": "string",
            },
            "permission": {
                "description": "What the entry may do: sandbox (bubblewrap without network), network (the sandbox with the host's network) or host (not isolated).",
                "enum": ["sandbox", "network", "host"],
                "default": "sandbox",
            },
            "timeout": {
                "description": "Seconds the entry may run before lunar kills it and every process it started; `lunar plugin run --timeout` overrides it. Older lunar versions reject this key.",
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_TIMEOUT,
                "default": DEFAULT_TIMEOUT,
            },
            "entry": {
                "description": "What lunar starts: exactly one of bin, exec and cargo.",
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "bin": {
                        "description": "A program looked up next to lunar, then in PATH.",
                        "type": "string",
                        "pattern": "^[^/]+$",
                    },
                    "exec": {
                        "description": "An executable of the plugin directory (a relative path without ..) and its fixed arguments.",
                        "type": "array",
                        "minItems": 1,
                        "prefixItems": [{"type": "string", "pattern": relative}],
                        "items": {"type": "string"},
                    },
                    "cargo": {
                        "description": "A Cargo package that lunar builds: the plugin directory itself, for a vendor's plugin (Cargo.toml and Cargo.lock there); a project's plugin may not have it.",
                        "type": "string",
                        "pattern": "^[A-Za-z][A-Za-z0-9_-]{0,63}$",
                    },
                },
                "oneOf": [
                    {"required": ["bin"]},
                    {"required": ["exec"]},
                    {"required": ["cargo"]},
                ],
            },
            "table": {
                "description": "A top-level profile table that the plugin claims: every key in it is the plugin's. Not one of the tables lunar reads itself.",
                "type": "string",
                "pattern": NAME,
                "not": {"enum": super::keys::RESERVED_TABLES},
            },
            "hooks": {
                "description": "The build hooks the entry answers (protocol v2): plan selects features, configure sets options of planned features and says what the build expects, embed writes the generated files of builtin features of the plugin's vendor, scan reports facts and findings about copies of feature sources (the Rust runtime provider's plugin only; it needs gates.scan), generate renders the files that staging generates from the requests lunar judged (the Rust runtime provider's plugin only), inspect reports facts and findings about copies of the objects a build compiled (the Rust runtime provider's plugin only; it needs gates.inspect and [inspect]). A plugin with hooks has permission sandbox, and only a vendor's plugin has embed, at most one per vendor, scan, generate or inspect.",
                "type": "array",
                "uniqueItems": true,
                "items": {"enum": ["plan", "configure", "embed", "scan", "generate", "inspect"]},
            },
            "gates": {
                "description": "The gates of the gated stages the entry answers, by stage; a stage listed here is in hooks, and a plugin whose hooks list scan or inspect lists its gates. Older lunar versions reject this key.",
                "type": "object",
                "additionalProperties": false,
                "minProperties": 1,
                "properties": {
                    "scan": {
                        "description": "The gates of scan, in the order the plugin answers them, each once.",
                        "type": "array",
                        "minItems": 1,
                        "items": gate(),
                    },
                    "inspect": {
                        "description": "The gates of inspect, in the order the plugin answers them, each once.",
                        "type": "array",
                        "minItems": 1,
                        "items": inspect_gate(),
                    },
                },
            },
            "inspect": inspect_table(),
            "commands": {
                "description": "Top-level command names answered by the entry (protocol v2). The plugin has permission sandbox.",
                "type": "array",
                "uniqueItems": true,
                "items": {"type": "string", "pattern": "^[a-z][a-z0-9-]{0,31}$", "not": {"enum": super::command::BUILTIN_COMMANDS}},
            },
            "reads": {
                "description": "Read-only source trees the entry sees when it runs a command.",
                "type": "array",
                "uniqueItems": true,
                "items": {"enum": super::command::SOURCE_NAMES},
            },
            "mcp": {
                "description": "The commands that lunar mcp offers as read-only tools, by command name: each is one of commands.",
                "type": "object",
                "propertyNames": {"pattern": "^[a-z][a-z0-9-]{0,31}$"},
                "additionalProperties": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["description"],
                    "properties": {
                        "description": {
                            "description": "What the tool does, for the client that lists it: text that is not blank.",
                            "type": "string",
                            "pattern": r"\S",
                            "maxLength": super::command::mcp::DESCRIPTION_LIMIT,
                        },
                        "input": {
                            "description": "The JSON Schema file of the tool's input (a JSON object whose type is object, at most 64 KiB), relative to the plugin directory and without ..; without it the tool takes an empty object.",
                            "type": "string",
                            "pattern": input,
                        },
                    },
                },
            },
            "data": {
                "description": "Data directories: <name>/ at the root of each vendor of the plugin's scope holds *.toml files that its hooks read, not features.",
                "type": "array",
                "uniqueItems": true,
                "items": {
                    "type": "string",
                    "pattern": "^[a-z][a-z0-9_-]{0,63}$",
                    "not": {"enum": crate::build::vendor_manifest::RESERVED_TOP},
                },
            },
            "requires": {
                "description": "The plugins (by name) and features (by ID) the plugin needs, each once. A hard entry must be met for the plugin to run; an optional one says in enables what the plugin does only when it is met, and the plugin turns that off itself. A plugin with hooks or keys names only plugins. A vendor's plugin names only plugins and features of its own vendor and of the vendors it requires.",
                "type": "array",
                "items": requirement_entry(),
            },
            "keys": {
                "description": "The profile keys the plugin registers, by \"<table>.<name>\": keys of [unsafe] follow the unsafe contract, the others belong to table.",
                "type": "object",
                "propertyNames": {"pattern": format!("^{}\\.{}$", &NAME[1..NAME.len() - 1], &NAME[1..NAME.len() - 1])},
                "additionalProperties": key_spec(),
            },
        },
    })
}

/// One gate of `[gates]`. lunar also requires that the IDs of a stage are
/// distinct, that the codes are its own codes of one class (`lunar explain
/// --kind code`) and that none is a code it works out itself (E-BUDGET,
/// W-BUDGET-SLACK and the codes of exemption entries).
fn gate() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["id", "codes", "units"],
        "properties": {
            "id": {"description": "The gate's name.", "type": "string", "pattern": "^[a-z][a-z0-9-]{0,31}$"},
            "codes": {
                "description": "The codes the gate's findings may carry; empty for a gate that only reports facts.",
                "type": "array",
                "uniqueItems": true,
                "items": {"type": "string", "pattern": "^[EWN]-[A-Z0-9-]+$"},
            },
            "units": {"description": "What one unit of the gate is.", "enum": super::gates::GATE_UNITS},
        },
    })
}

/// `[inspect]` of plugin.toml ([`super::inspect_table`]).
fn inspect_table() -> Value {
    json!({
        "description": "What lunar looks for in the objects and the image of a build for the plugin that answers inspect; there exactly when hooks lists inspect. lunar also requires that every name is listed once, that the objects' markers list a section or a symbol, and that every prefix of dwarf is one of the objects' symbol markers. Older lunar versions reject this key.",
        "type": "object",
        "additionalProperties": false,
        "required": ["dwarf", "markers"],
        "properties": {
            "dwarf": {
                "description": "The objects whose DWARF text the signature gate reads: those that define a symbol with one of these prefixes.",
                "type": "object",
                "additionalProperties": false,
                "required": ["symbols"],
                "properties": {"symbols": markers_at_least(1)},
            },
            "markers": {
                "description": "The markers of the runtime's ABI: a built unit outside the runtime's scope, or a build without the plugin, that has one is refused.",
                "type": "object",
                "additionalProperties": false,
                "required": ["objects", "image"],
                "properties": {
                    "objects": {
                        "description": "What an object of a built unit holds: section names, matched whole, and prefixes of defined symbols.",
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["sections", "symbols"],
                        "properties": {"sections": markers(), "symbols": markers()},
                    },
                    "image": {
                        "description": "Prefixes of the symbols the linked image defines.",
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["symbols"],
                        "properties": {"symbols": markers_at_least(1)},
                    },
                },
            },
        },
    })
}

/// One gate of `inspect` in `[gates]`: as a scan gate ([`gate`]), but its
/// units are the objects of one built feature or the image, and its codes
/// are errors or the command codes a finding that stops the build has.
fn inspect_gate() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["id", "codes", "units"],
        "properties": {
            "id": {"description": "The gate's name.", "type": "string", "pattern": "^[a-z][a-z0-9-]{0,31}$"},
            "codes": {
                "description": "The codes the gate's findings may carry; empty for a gate that only reports facts.",
                "type": "array",
                "uniqueItems": true,
                "items": {"anyOf": [
                    {"type": "string", "pattern": "^E-[A-Z0-9-]+$"},
                    {"enum": super::gates::INSPECT_COMMAND_CODES},
                ]},
            },
            "units": {"description": "What one unit of the gate is.", "enum": super::gates::INSPECT_GATE_UNITS},
        },
    })
}

/// A list of section names or symbol prefixes of `[inspect]`.
fn markers() -> Value {
    markers_at_least(0)
}

/// [`markers`] with at least `min` names.
fn markers_at_least(min: u64) -> Value {
    json!({
        "type": "array",
        "uniqueItems": true,
        "minItems": min,
        "items": {"type": "string", "pattern": "^[A-Za-z0-9_.]+$"},
    })
}

/// One entry of `requires` in plugin.toml. lunar also requires that
/// enables is at most 200 bytes.
fn requirement_entry() -> Value {
    let optional = json!({"required": ["optional"], "properties": {"optional": {"const": true}}});
    json!({
        "type": "object",
        "additionalProperties": false,
        "oneOf": [{"required": ["plugin"]}, {"required": ["feature"]}],
        "allOf": [
            {"if": optional, "then": {"required": ["enables"]}},
            {"if": {"not": optional}, "then": {"not": {"required": ["enables"]}}},
        ],
        "properties": {
            "plugin": {"description": "A plugin, by name.", "type": "string", "pattern": "^[a-z0-9][a-z0-9-]{0,62}$"},
            "feature": {"description": "A feature, by ID.", "type": "string", "minLength": 1},
            "optional": {"description": "Whether the plugin also runs when the entry is not met.", "type": "boolean"},
            "enables": {
                "description": "One line on what the plugin does only when the optional entry is met.",
                "type": "string",
                "pattern": r"^[^\u0000-\u001f\u007f]*\S[^\u0000-\u001f\u007f]*$",
            },
        },
    })
}

/// One judged entry of `requires`, as a context gives it.
fn requirement() -> Value {
    json!({
        "type": "object",
        "required": ["optional", "met"],
        "properties": {
            "plugin": {"description": "The plugin the entry names.", "type": "string"},
            "feature": {"description": "The feature the entry names.", "type": "string"},
            "optional": {"description": "Whether the entry is optional.", "type": "boolean"},
            "enables": {"description": "What the plugin does only when the optional entry is met.", "type": "string"},
            "met": {"description": "Whether the entry is met; null when a build decides it and none is at hand.", "type": ["boolean", "null"]},
            "why": {"description": "Why the entry is not met or not decided.", "type": "string"},
            "from": {"description": "Where the plugin that meets a plugin entry comes from: project or vendor:<id>.", "type": "string"},
        },
    })
}

fn requires_property() -> Value {
    json!({
        "description": "The entries of requires of the plugin's plugin.toml, each judged by lunar; absent when it has none. Turn off what an optional entry that is not met enables.",
        "type": "array",
        "items": requirement(),
    })
}

/// A table or key name: lower-case letters, digits and '_', starting with a
/// letter, at most 64 characters.
const NAME: &str = "^[a-z][a-z0-9_]{0,63}$";

/// One entry of `[keys]`. A key of `[unsafe]` must also be a bool with
/// default false and have suffix, effects and selects, which lunar checks.
fn key_spec() -> Value {
    use super::keys::{Effect, MAX_BANNER_LINE, MAX_BANNER_LINES, MAX_SUFFIX};
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["type", "description", "since"],
        "properties": {
            "type": {"enum": ["bool", "int", "uint", "string", "enum", "list"]},
            "items": {
                "description": "The entries of a list: any text, a name, a module name or a feature ID.",
                "enum": ["string", "name", "module", "feature"],
            },
            "values": {"description": "The values of an enum.", "type": "array", "items": {"type": "string"}},
            "default": {"description": "The value when no profile writes the key."},
            "merge": {"description": "How the files of an extends chain combine: replace (the last wins) or append (lists only).", "enum": ["replace", "append"]},
            "layers": {
                "description": "The files that may write the key: profile (the default) and the board layers soc and oem; an unsafe key only profile.",
                "type": "array",
                "minItems": 1,
                "uniqueItems": true,
                "items": {"enum": KeyLayer::WRITABLE.map(KeyLayer::as_str)},
            },
            "description": {"description": "One line on what the key does.", "type": "string", "minLength": 1},
            "selects": {
                "description": "Features the build selects while the value differs from the default.",
                "type": "array",
                "uniqueItems": true,
                "items": {"type": "string"},
            },
            "suffix": {
                "description": "An unsafe key's suffix of the kernel release and the package name.",
                "type": "string",
                "pattern": format!("^[a-z0-9]{{1,{MAX_SUFFIX}}}$"),
            },
            "effects": {
                "description": "What an unsafe key does to the kernel.",
                "type": "array",
                "minItems": 1,
                "uniqueItems": true,
                "items": {"enum": Effect::ALL.map(Effect::as_str)},
            },
            "banner": {
                "description": "Lines the installer prints under lunar's warning for an unsafe key.",
                "type": "array",
                "maxItems": MAX_BANNER_LINES,
                "items": {"type": "string", "pattern": format!("^[ -~]{{1,{MAX_BANNER_LINE}}}$")},
            },
            "doc": {"description": "A file of the plugin directory that explains the key.", "type": "string", "pattern": r"^(?!/)(?!(.*/)?\.\.?(/|$)).+$"},
            "since": {"description": "The plugin version that added the key (N.N.N), no newer than version: a registered key is renamed or retyped only with a new major version.", "type": "string", "pattern": r"^[0-9]+\.[0-9]+\.[0-9]+$"},
        },
    })
}

fn path(description: &str) -> Value {
    json!({"description": description, "type": "string"})
}

fn nullable_path(description: &str) -> Value {
    json!({"description": description, "type": ["string", "null"]})
}

fn strings(description: &str) -> Value {
    json!({"description": description, "type": "array", "items": {"type": "string"}})
}

/// The schema of `context.json`, which lunar writes to the entry's stdin
/// and into the run directory.
pub fn context() -> Value {
    json!({
        "$schema": DRAFT,
        "title": "context.json",
        "description": "What lunar plugin run tells a plugin's entry, protocol v1, on its stdin and in context.json of the run directory. All paths are absolute. Later versions of lunar may add fields: ignore the ones you do not know.",
        "type": "object",
        "required": ["schema_version", "plugin", "run", "lunar", "build", "runner", "jobs"],
        "properties": {
            "schema_version": {
                "description": "Version of the plugin protocol.",
                "const": SCHEMA_VERSION,
            },
            "plugin": {
                "type": "object",
                "required": ["name", "version", "dir"],
                "properties": {
                    "name": {"description": "The plugin's name.", "type": "string"},
                    "version": {"description": "version of plugin.toml.", "type": "string"},
                    "dir": path("The plugin directory (read-only in a sandbox)."),
                },
            },
            "run": {
                "type": "object",
                "required": ["id", "dir", "args"],
                "properties": {
                    "id": {"description": "The run's ID, the name of its directory.", "type": "string"},
                    "dir": path("The run directory: the working directory, where result.json goes."),
                    "args": strings("The arguments after -- of lunar plugin run."),
                },
            },
            "lunar": {
                "type": "object",
                "required": ["exe", "argv_prefix"],
                "properties": {
                    "exe": path("The lunar that runs the plugin."),
                    "argv_prefix": strings("The command line to call lunar back with: exe and the same --home, --project and (when given) --runner. Only a plugin that runs on the host can."),
                },
            },
            "build": {
                "description": "The finished build the plugin runs against.",
                "type": "object",
                "required": [
                    "id", "dist", "profile", "source", "kernel_release", "version",
                    "features", "image", "config", "build_json",
                ],
                "properties": {
                    "id": {"description": "The build ID.", "type": "string"},
                    "dist": path("The build's directory (read-only in a sandbox)."),
                    "profile": {"description": "The profile built, if any.", "type": ["string", "null"]},
                    "source": {"description": "The source ID.", "type": "string"},
                    "kernel_release": {"description": "uname -r of the kernel.", "type": "string"},
                    "version": {"description": "The product version.", "type": "string"},
                    "features": strings("The feature IDs of the build."),
                    "image": nullable_path("The kernel Image, or null when the build has none."),
                    "config": nullable_path("The kernel .config, or null when the build has none."),
                    "build_json": path("The build's build.json."),
                },
            },
            "runner": {
                "description": "The runner that service commands such as lunar qemu run use.",
                "enum": ["host", "container"],
            },
            "jobs": {
                "description": "The number of parallel jobs (general.jobs, or the caller's --jobs).",
                "type": "integer",
                "minimum": 0,
            },
            "requires": requires_property(),
        },
    })
}

fn nullable_text(description: &str) -> Value {
    json!({"description": description, "type": ["string", "null"]})
}

/// A check whose status is `fail`.
fn failed_check() -> Value {
    json!({"properties": {"status": {"const": "fail"}}, "required": ["status"]})
}

/// The schema of `result.json`, which the entry writes into the run
/// directory.
pub fn result() -> Value {
    json!({
        "$schema": DRAFT,
        "title": "result.json",
        "description": "What a plugin's entry writes into its run directory, protocol v1. lunar also requires that plugin and build_id are those of the context and that each artifact is a file or directory of the run directory. lunar ignores fields it does not know.",
        "type": "object",
        "required": ["schema_version", "plugin", "build_id", "status"],
        "properties": {
            "schema_version": {
                "description": "Version of the plugin protocol.",
                "const": SCHEMA_VERSION,
            },
            "plugin": {"description": "plugin.name of the context.", "type": "string"},
            "plugin_version": {"description": "plugin.version of the context.", "type": "string"},
            "build_id": {"description": "build.id of the context.", "type": "string"},
            "status": {
                "description": "passed and skipped go with exit code 0, failed with exit code 3. passed has no failed check, failed has at least one.",
                "enum": ["passed", "failed", "skipped"],
            },
            "summary": {"description": "One line on the outcome.", "type": "string"},
            "checks": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["name", "status"],
                    "properties": {
                        "name": {"type": "string"},
                        "status": {"enum": ["pass", "fail", "skip"]},
                        "expected": nullable_text("What the check wanted."),
                        "actual": nullable_text("What it found."),
                        "note": nullable_text("Anything else."),
                    },
                },
            },
            "metrics": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["name", "value"],
                    "properties": {
                        "name": {"type": "string"},
                        "value": {"type": "number"},
                        "unit": {"type": "string"},
                        "better": {"enum": ["higher", "lower", null]},
                    },
                },
            },
            "artifacts": {
                "description": "Files and directories of the run directory, relative to it: no absolute path, no `..`, and not at or below run.json, result.json, context.json or run.log. lunar also requires that each exists and is reached without links.",
                "type": "array",
                "items": {"type": "string", "pattern": ARTIFACT},
            },
            "notes": strings("Lines lunar shows after the result."),
        },
        "allOf": [
            {
                "if": {"properties": {"status": {"const": "passed"}}},
                "then": {"properties": {"checks": {"not": {"contains": failed_check()}}}},
            },
            {
                "if": {"properties": {"status": {"const": "failed"}}},
                "then": {
                    "required": ["checks"],
                    "properties": {"checks": {"contains": failed_check()}},
                },
            },
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    use lunar_plugin_api::{
        BuildInfo, Check, Context, LunarInfo, Metric, PluginInfo, PluginResult, ResultStatus,
        RunInfo,
    };

    /// Whether `value` satisfies `schema`, for the keywords these schemas
    /// use except `pattern` (lunar has no regular expression engine; the
    /// patterns are checked against lunar's own rules by hand). With
    /// `strict`, an object key the schema does not name is a problem even
    /// where the schema allows it: that keeps the schemas complete. The
    /// subschemas of `allOf`, `oneOf`, `if`, `then`, `not` and `contains`
    /// name only the keys they test, so they are never strict.
    fn problems(schema: &Value, value: &Value, strict: bool, at: &str, out: &mut Vec<String>) {
        let ok = |schema: &Value| {
            let mut found = Vec::new();
            problems(schema, value, false, at, &mut found);
            found.is_empty()
        };
        let mut fail = |message: String| out.push(format!("{at}: {message}"));
        if let Some(types) = schema.get("type") {
            let types: Vec<&str> = match types {
                Value::String(one) => vec![one.as_str()],
                Value::Array(many) => many.iter().filter_map(Value::as_str).collect(),
                _ => unreachable!(),
            };
            let matches = |name: &str| match name {
                "object" => value.is_object(),
                "array" => value.is_array(),
                "string" => value.is_string(),
                "integer" => value.is_i64() || value.is_u64(),
                "number" => value.is_number(),
                "boolean" => value.is_boolean(),
                "null" => value.is_null(),
                other => panic!("type {other}"),
            };
            if !types.iter().any(|name| matches(name)) {
                fail(format!("{value} is not {types:?}"));
                return;
            }
        }
        if let Some(constant) = schema.get("const")
            && value != constant
        {
            fail(format!("{value} is not {constant}"));
        }
        if let Some(choices) = schema.get("enum")
            && !choices.as_array().unwrap().contains(value)
        {
            fail(format!("{value} is not one of {choices}"));
        }
        if let (Some(min), Some(n)) = (schema.get("minimum"), value.as_f64())
            && n < min.as_f64().unwrap()
        {
            fail(format!("{n} < {min}"));
        }
        if let (Some(max), Some(n)) = (schema.get("maximum"), value.as_f64())
            && n > max.as_f64().unwrap()
        {
            fail(format!("{n} > {max}"));
        }
        if let Some(object) = value.as_object() {
            let properties = schema.get("properties").and_then(Value::as_object);
            for key in schema
                .get("required")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if !object.contains_key(key.as_str().unwrap()) {
                    fail(format!("{key} is missing"));
                }
            }
            for (key, needed) in schema
                .get("dependentRequired")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
            {
                for other in needed.as_array().unwrap() {
                    if object.contains_key(key) && !object.contains_key(other.as_str().unwrap()) {
                        out.push(format!("{at}: {key} needs {other}"));
                    }
                }
            }
            for (key, item) in object {
                match properties.and_then(|p| p.get(key)) {
                    Some(property) => {
                        problems(property, item, strict, &format!("{at}.{key}"), out);
                    }
                    None if schema
                        .get("additionalProperties")
                        .is_some_and(Value::is_object) =>
                    {
                        let rest = &schema["additionalProperties"];
                        problems(rest, item, strict, &format!("{at}.{key}"), out);
                    }
                    None if strict || schema.get("additionalProperties") == Some(&json!(false)) => {
                        out.push(format!("{at}: {key} is not allowed"));
                    }
                    None => {}
                }
            }
        }
        if let Some(array) = value.as_array() {
            if let Some(min) = schema.get("minItems")
                && (array.len() as u64) < min.as_u64().unwrap()
            {
                out.push(format!("{at}: fewer than {min} items"));
            }
            if let Some(max) = schema.get("maxItems")
                && (array.len() as u64) > max.as_u64().unwrap()
            {
                out.push(format!("{at}: more than {max} items"));
            }
            if schema.get("uniqueItems") == Some(&json!(true))
                && array
                    .iter()
                    .enumerate()
                    .any(|(i, item)| array[..i].contains(item))
            {
                out.push(format!("{at}: items are not unique"));
            }
            let prefix = schema.get("prefixItems").and_then(Value::as_array);
            for (i, item) in array.iter().enumerate() {
                let item_schema = prefix.and_then(|p| p.get(i)).or(schema.get("items"));
                if let Some(item_schema) = item_schema {
                    problems(item_schema, item, strict, &format!("{at}[{i}]"), out);
                }
            }
            if let Some(wanted) = schema.get("contains") {
                let mut found = Vec::new();
                let any = array.iter().any(|item| {
                    found.clear();
                    problems(wanted, item, false, at, &mut found);
                    found.is_empty()
                });
                if !any {
                    out.push(format!("{at}: no item matches {wanted}"));
                }
            }
        }
        if let Some(not) = schema.get("not")
            && ok(not)
        {
            out.push(format!("{at}: matches {not}, which it must not"));
        }
        if let Some(all) = schema.get("allOf") {
            for one in all.as_array().unwrap() {
                problems(one, value, false, at, out);
            }
        }
        if let Some(any) = schema.get("anyOf")
            && !any.as_array().unwrap().iter().any(ok)
        {
            out.push(format!("{at}: matches none of anyOf"));
        }
        if let Some(any) = schema.get("oneOf") {
            let matching = any.as_array().unwrap().iter().filter(|one| ok(one)).count();
            if matching != 1 {
                out.push(format!("{at}: matches {matching} of oneOf"));
            }
        }
        if let Some(condition) = schema.get("if")
            && ok(condition)
            && let Some(then) = schema.get("then")
        {
            problems(then, value, false, at, out);
        }
    }

    fn check(schema: &Value, value: &Value, strict: bool) -> Vec<String> {
        let mut out = Vec::new();
        problems(schema, value, strict, "$", &mut out);
        out
    }

    fn full_context() -> Context {
        Context {
            schema_version: SCHEMA_VERSION,
            plugin: PluginInfo {
                name: "demo".to_string(),
                version: "1".to_string(),
                dir: PathBuf::from("/p/plugins/demo"),
            },
            run: RunInfo {
                id: "20261204T000000".to_string(),
                dir: PathBuf::from("/h/dist/b1/plugins/demo/20261204T000000"),
                args: vec!["--fast".to_string()],
            },
            lunar: LunarInfo {
                exe: PathBuf::from("/usr/bin/lunar"),
                argv_prefix: vec!["/usr/bin/lunar".to_string()],
            },
            build: BuildInfo {
                id: "b1".to_string(),
                dist: PathBuf::from("/h/dist/b1"),
                profile: Some("gki".to_string()),
                source: "android16-6.12".to_string(),
                kernel_release: "6.12.1".to_string(),
                version: "nightly".to_string(),
                features: vec!["core/info".to_string()],
                image: Some(PathBuf::from("/h/dist/b1/Image")),
                config: None,
                build_json: PathBuf::from("/h/dist/b1/build.json"),
            },
            runner: "host".to_string(),
            jobs: 4,
            requires: vec![lunar_plugin_api::Requirement {
                plugin: Some("helper".to_string()),
                feature: None,
                optional: true,
                enables: Some("Extra checks".to_string()),
                met: Some(true),
                why: None,
                from: Some("project".to_string()),
            }],
        }
    }

    fn full_result(status: ResultStatus, check: bool) -> PluginResult {
        let mut one = Check::new("demo.check", check);
        one.note = Some("n".to_string());
        PluginResult {
            schema_version: SCHEMA_VERSION,
            plugin: "demo".to_string(),
            plugin_version: "1".to_string(),
            build_id: "b1".to_string(),
            status,
            summary: "s".to_string(),
            checks: vec![one],
            metrics: vec![Metric {
                name: "m".to_string(),
                value: 1.5,
                unit: "s".to_string(),
                better: None,
            }],
            artifacts: vec!["report.txt".to_string()],
            notes: vec!["note".to_string()],
        }
    }

    #[test]
    fn the_context_lunar_writes_is_what_the_schema_says_and_all_of_it() {
        let value = serde_json::to_value(full_context()).unwrap();
        assert_eq!(check(&context(), &value, true), Vec::<String>::new());
        let mut without = full_context();
        without.build.profile = None;
        without.build.image = None;
        let value = serde_json::to_value(without).unwrap();
        assert_eq!(check(&context(), &value, true), Vec::<String>::new());
    }

    #[test]
    fn the_result_schema_states_the_rules_lunar_checks() {
        let schema = result();
        for (status, check_passed) in [
            (ResultStatus::Passed, true),
            (ResultStatus::Failed, false),
            (ResultStatus::Skipped, true),
            (ResultStatus::Skipped, false),
        ] {
            let value = serde_json::to_value(full_result(status, check_passed)).unwrap();
            assert_eq!(
                check(&schema, &value, true),
                Vec::<String>::new(),
                "{value}"
            );
        }
        // What lunar refuses (crate::plugin::run::check_result).
        for (status, check_passed) in [(ResultStatus::Passed, false), (ResultStatus::Failed, true)]
        {
            let value = serde_json::to_value(full_result(status, check_passed)).unwrap();
            assert!(!check(&schema, &value, false).is_empty(), "{value}");
        }
        let minimal =
            json!({"schema_version": 1, "plugin": "demo", "build_id": "b1", "status": "skipped"});
        assert_eq!(check(&schema, &minimal, false), Vec::<String>::new());
        assert!(serde_json::from_value::<PluginResult>(minimal).is_ok());
        let failed_without_checks =
            json!({"schema_version": 1, "plugin": "demo", "build_id": "b1", "status": "failed"});
        assert!(!check(&schema, &failed_without_checks, false).is_empty());
        // The schema and lunar's parser require the same fields.
        let required = ["schema_version", "plugin", "build_id", "status"];
        assert_eq!(schema["required"], json!(required));
        for key in required {
            let mut value = serde_json::to_value(full_result(ResultStatus::Passed, true)).unwrap();
            value.as_object_mut().unwrap().remove(key);
            assert!(!check(&schema, &value, false).is_empty(), "{key}");
            assert!(
                serde_json::from_value::<PluginResult>(value).is_err(),
                "{key}"
            );
        }
        // Unknown fields are ignored, as lunar does.
        let mut value = serde_json::to_value(full_result(ResultStatus::Passed, true)).unwrap();
        value["later"] = json!(true);
        assert_eq!(check(&schema, &value, false), Vec::<String>::new());
    }

    /// plugin.toml text as JSON.
    fn toml_value(text: &str) -> Value {
        serde_json::to_value(toml::from_str::<toml::Value>(text).unwrap()).unwrap()
    }

    #[test]
    fn the_manifest_schema_accepts_what_lunar_accepts() {
        let schema = manifest();
        let dir = std::path::Path::new("/p/demo");
        let good = [
            "schema = 1\nname = \"demo\"\nversion = \"1\"\n\n[entry]\nexec = [\"run.sh\", \"--x\"]\n",
            "schema = 1\nname = \"demo\"\nversion = \"0.1\"\ndescription = \"d\"\npermission = \"host\"\ntimeout = 60\n\n[entry]\nbin = \"demo\"\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\ntimeout = 604800\n\n[entry]\ncargo = \"demo-plugin\"\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\nhooks = [\"plan\", \"configure\"]\ndata = [\"lists\"]\n\n[entry]\nexec = [\"run.sh\"]\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\ncommands = [\"publish\"]\nreads = [\"vendor\", \"lunar\", \"plugins\"]\n\n[entry]\nexec = [\"run.sh\"]\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\ncommands = [\"publish\", \"report\"]\n\n[entry]\nexec = [\"run.sh\"]\n\n[mcp.report]\ndescription = \"Reports.\"\ninput = \"./schemas/report.json\"\n\n[mcp.publish]\ndescription = \"Publishes.\"\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\n\n[entry]\nexec = [\"run.sh\"]\n\n[[requires]]\nplugin = \"helper\"\n\n[[requires]]\nfeature = \"core/info\"\noptional = true\nenables = \"Checks of core/info\"\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\nhooks = [\"scan\"]\n\n[entry]\nexec = [\"run.sh\"]\n\n[gates]\nscan = [\n  { id = \"unsafe\", codes = [\"E-RUST\"], units = \"feature\" },\n  { id = \"macro-style\", codes = [], units = \"feature\" },\n]\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\nhooks = [\"inspect\"]\n\n[entry]\nexec = [\"run.sh\"]\n\n[gates]\ninspect = [\n  { id = \"hooks\", codes = [\"kmi.kcfi_mismatch\"], units = \"built\" },\n  { id = \"legacy-list\", codes = [], units = \"image\" },\n]\n\n[inspect]\ndwarf = { symbols = [\"lunar_rust_vh_\"] }\nmarkers = { image = { symbols = [\"lunar_rust_vh_\"] }, objects = { sections = [\".rodata..lunar_kcfi\"], symbols = [\"lunar_rust_vh_\"] } }\n",
        ];
        for text in good {
            assert!(super::super::discover::check(dir, text).is_ok(), "{text}");
            assert_eq!(
                check(&schema, &toml_value(text), false),
                Vec::<String>::new(),
                "{text}"
            );
        }
        let bad = [
            "schema = 2\nname = \"demo\"\nversion = \"1\"\n\n[entry]\nbin = \"demo\"\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\n\n[entry]\nbin = \"demo\"\nexec = [\"run.sh\"]\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\n\n[entry]\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\nextra = 1\n\n[entry]\nbin = \"demo\"\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\ntimeout = 0\n\n[entry]\nbin = \"demo\"\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\ntimeout = 604801\n\n[entry]\nbin = \"demo\"\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\npermission = \"root\"\n\n[entry]\nbin = \"demo\"\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\n\n[entry]\nexec = []\n",
            "schema = 1\nname = \"demo\"\n\n[entry]\nbin = \"demo\"\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\nhooks = [\"plan\"]\npermission = \"network\"\n\n[entry]\nbin = \"demo\"\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\nhooks = [\"plan\", \"plan\"]\n\n[entry]\nbin = \"demo\"\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\nhooks = [\"plan\"]\ndata = [\"include\"]\n\n[entry]\nbin = \"demo\"\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\ndata = [\"lists\"]\n\n[entry]\nbin = \"demo\"\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\ncommands = [\"build\"]\n\n[entry]\nbin = \"demo\"\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\ncommands = [\"publish\", \"publish\"]\n\n[entry]\nbin = \"demo\"\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\ncommands = [\"publish\"]\npermission = \"network\"\n\n[entry]\nbin = \"demo\"\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\nreads = [\"lunar\"]\n\n[entry]\nbin = \"demo\"\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\n\n[entry]\nbin = \"demo\"\n\n[mcp.report]\ndescription = \"d\"\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\ncommands = [\"report\"]\n\n[entry]\nbin = \"demo\"\n\n[mcp.report]\ninput = \"s.json\"\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\ncommands = [\"report\"]\n\n[entry]\nbin = \"demo\"\n\n[mcp.report]\ndescription = \"d\"\nextra = 1\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\n\n[entry]\nbin = \"demo\"\n\n[[requires]]\nplugin = \"helper\"\noptional = true\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\n\n[entry]\nbin = \"demo\"\n\n[[requires]]\nplugin = \"helper\"\nenables = \"x\"\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\n\n[entry]\nbin = \"demo\"\n\n[[requires]]\nplugin = \"helper\"\nfeature = \"core/info\"\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\n\n[entry]\nbin = \"demo\"\n\n[[requires]]\nplugin = \"helper\"\nversion = \"1\"\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\nhooks = [\"scan\"]\n\n[entry]\nexec = [\"run.sh\"]\n\n[gates]\nscan = []\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\nhooks = [\"scan\"]\n\n[entry]\nexec = [\"run.sh\"]\n\n[gates]\nscan = [\n  { id = \"unsafe\", codes = [], units = \"built\" },\n]\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\nhooks = [\"scan\"]\n\n[entry]\nexec = [\"run.sh\"]\n\n[gates]\nscan = [\n  { id = \"unsafe\", units = \"feature\" },\n]\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\n\n[entry]\nexec = [\"run.sh\"]\n\n[gates]\nscan = [\n  { id = \"unsafe\", codes = [], units = \"feature\" },\n]\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\nhooks = [\"scan\"]\n\n[entry]\nexec = [\"run.sh\"]\n\n[gates]\nscan = [\n  { id = \"unsafe\", codes = [], units = \"feature\" },\n]\ngenerate = []\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\nhooks = [\"inspect\"]\n\n[entry]\nexec = [\"run.sh\"]\n\n[gates]\ninspect = [\n  { id = \"hooks\", codes = [\"kmi.kcfi_mismatch\"], units = \"feature\" },\n]\n\n[inspect]\ndwarf = { symbols = [] }\nmarkers = { image = { symbols = [\"lunar_rust_vh_\"] }, objects = { sections = [\".x\"], symbols = [] } }\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\nhooks = [\"inspect\"]\n\n[entry]\nexec = [\"run.sh\"]\n\n[gates]\ninspect = [\n  { id = \"hooks\", codes = [], units = \"built\" },\n]\n\n[inspect]\ndwarf = { symbols = [] }\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\nhooks = [\"inspect\"]\n\n[entry]\nexec = [\"run.sh\"]\n\n[gates]\ninspect = [\n  { id = \"hooks\", codes = [], units = \"built\" },\n]\n\n[inspect]\ndwarf = { symbols = [] }\nmarkers = { image = { symbols = [] }, objects = { sections = [\".x\"], symbols = [] } }\n",
            "schema = 1\nname = \"demo\"\nversion = \"1\"\nhooks = [\"inspect\"]\n\n[entry]\nexec = [\"run.sh\"]\n\n[gates]\ninspect = [\n  { id = \"hooks\", codes = [], units = \"built\" },\n]\n\n[inspect]\ndwarf = { symbols = [] }\nmarkers = { image = { symbols = [\"a\", \"a\"] }, objects = { sections = [\".x\"], symbols = [] } }\n",
        ];
        for text in bad {
            assert!(super::super::discover::check(dir, text).is_err(), "{text}");
            assert!(
                !check(&schema, &toml_value(text), false).is_empty(),
                "{text}"
            );
        }
        // Every key of the schema is a field of the manifest.
        let keys: Vec<&str> = schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "schema",
                "name",
                "version",
                "description",
                "permission",
                "timeout",
                "entry",
                "table",
                "hooks",
                "gates",
                "inspect",
                "commands",
                "reads",
                "mcp",
                "data",
                "requires",
                "keys"
            ]
        );
    }

    #[test]
    fn the_manifest_schema_takes_key_only_plugins() {
        let schema = manifest();
        let dir = std::path::Path::new("/p/force-module-load");
        let good = super::super::keys::tests::FORCE_LOAD;
        assert!(super::super::discover::check(dir, good).is_ok());
        assert_eq!(
            check(&schema, &toml_value(good), false),
            Vec::<String>::new()
        );
        let claimed = "schema = 1\nname = \"force-module-load\"\nversion = \"1\"\ntable = \"tune\"\n\n[keys.\"tune.level\"]\ntype = \"int\"\ndescription = \"d\"\nsince = \"1.0.0\"\n";
        assert!(super::super::discover::check(dir, claimed).is_ok());
        assert_eq!(
            check(&schema, &toml_value(claimed), false),
            Vec::<String>::new()
        );
        for bad in [
            // Neither an entry nor keys.
            "schema = 1\nname = \"force-module-load\"\nversion = \"1\"\n".to_string(),
            // A permission without an entry.
            good.replace(
                "description = \"Registers",
                "permission = \"host\"\ndescription = \"Registers",
            ),
            // A reserved table.
            claimed.replace("\"tune", "\"features"),
            // An effect lunar does not know.
            good.replace("\"module_signatures_invalid\"", "\"other\""),
            // Four banner lines.
            good.replace("\"Use this", "\"a\", \"b\", \"Use this"),
        ] {
            assert!(super::super::discover::check(dir, &bad).is_err(), "{bad}");
            assert!(
                !check(&schema, &toml_value(&bad), false).is_empty(),
                "{bad}"
            );
        }
    }
}
