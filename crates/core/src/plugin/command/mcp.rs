//! `[mcp.<command>]` of plugin.toml: the commands of a command plugin
//! that `lunar mcp` offers as read-only tools, each with a description
//! and the JSON Schema of its input.

use std::io;
use std::path::{Component, Path};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::infra::report::display_text;

use super::super::{Manifest, Plugin, tree};

/// The longest tool description lunar takes, in characters.
pub const DESCRIPTION_LIMIT: usize = 1024;
/// The largest input schema file lunar reads, and the largest `--input`
/// it takes, in bytes.
pub const INPUT_LIMIT: u64 = 64 << 10;

/// One entry of `[mcp]`, keyed by a name of `commands`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpTool {
    /// What the tool does, for the client that lists it.
    pub description: String,
    /// The JSON Schema file of the tool's input, relative to the plugin
    /// directory; without it the tool takes an empty object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
}

/// A tool of a plugin as `plugin list`, `plugin show` and `lunar mcp`
/// read it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Tool {
    /// The command the tool runs.
    pub command: String,
    pub description: String,
    /// The effective JSON Schema of the input: the file of `input`, or an
    /// empty object schema without it; `None` when the file cannot be
    /// used.
    pub input_schema: Option<Value>,
    /// Why `input_schema` is `None`.
    pub problem: Option<String>,
}

/// The problems of `[mcp]` in `manifest`, with `commands_written` telling
/// whether plugin.toml writes `commands`.
pub(super) fn manifest_problems(manifest: &Manifest, commands_written: bool) -> Vec<String> {
    let mut problems = Vec::new();
    for (name, tool) in &manifest.mcp {
        if commands_written && !manifest.commands.contains(name) {
            problems.push(format!("mcp.{name:?} is not one of commands"));
        }
        if tool.description.trim().is_empty() {
            problems.push(format!("mcp.{name:?}.description must not be empty"));
        } else if tool.description.chars().count() > DESCRIPTION_LIMIT {
            problems.push(format!(
                "mcp.{name:?}.description must be at most {DESCRIPTION_LIMIT} characters"
            ));
        }
        if let Some(input) = &tool.input
            && !inside(input)
        {
            problems.push(format!(
                "mcp.{name:?}.input {input:?} must be a path inside the plugin directory (relative, no ..)"
            ));
        }
    }
    problems
}

/// Whether `path` names a file below the plugin directory: relative, of
/// Normal and `.` components, at least one Normal.
fn inside(path: &str) -> bool {
    let mut normal = false;
    for part in Path::new(path).components() {
        match part {
            Component::Normal(_) => normal = true,
            Component::CurDir => {}
            _ => return false,
        }
    }
    normal
}

/// The tools that `plugin` declares, in command order. A tool whose input
/// schema cannot be read has no schema and says why; the others are not
/// affected.
pub fn tools(plugin: &Plugin) -> Vec<Tool> {
    plugin
        .manifest
        .mcp
        .iter()
        .map(|(command, tool)| {
            let schema = match &tool.input {
                None => {
                    Ok(json!({"type": "object", "properties": {}, "additionalProperties": false}))
                }
                Some(input) => input_schema(&plugin.dir, input)
                    .map_err(|why| format!("input {}: {why}", display_text(input))),
            };
            let (input_schema, problem) = match schema {
                Ok(schema) => (Some(schema), None),
                Err(why) => (None, Some(why)),
            };
            Tool {
                command: command.clone(),
                description: tool.description.clone(),
                input_schema,
                problem,
            }
        })
        .collect()
}

/// Reads the schema file `input` below the plugin directory `dir` without
/// following a link: at most [`INPUT_LIMIT`] bytes of JSON, an object
/// whose `type` is `object`.
fn input_schema(dir: &Path, input: &str) -> Result<Value, String> {
    let bytes = tree::read_below(dir, Path::new(input), INPUT_LIMIT).map_err(|err| {
        match err.kind() {
            io::ErrorKind::NotFound => "no such file in the plugin directory".to_string(),
            // O_NOFOLLOW|O_DIRECTORY on a link.
            io::ErrorKind::NotADirectory => {
                "a directory of the path is a symbolic link or not a directory".to_string()
            }
            io::ErrorKind::InvalidInput => "not a path inside the plugin directory".to_string(),
            _ => err.to_string(),
        }
    })?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|err| format!("not JSON: {err}"))?;
    match value.get("type") {
        _ if !value.is_object() => Err("not a JSON object".to_string()),
        Some(Value::String(kind)) if kind == "object" => Ok(value),
        _ => Err("the schema's \"type\" is not \"object\"".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::super::super::{Origin, discover};
    use super::*;

    const TOP: &str = "schema = 1\nname = \"demo\"\nversion = \"1\"\n";

    fn problems(text: &str) -> String {
        let dir = Path::new("/p/demo");
        match discover::check(dir, text) {
            Ok(_) => String::new(),
            Err(error) => format!("{error:#}"),
        }
    }

    fn with_tools(tools: &str) -> String {
        format!(
            "{TOP}commands = [\"report\", \"other\"]\n\n[entry]\nexec = [\"run.sh\"]\n\n{tools}"
        )
    }

    #[test]
    fn the_mcp_table_names_commands_with_a_description_and_an_inside_input() {
        let good = with_tools(
            "[mcp.report]\ndescription = \"Reports.\"\ninput = \"schemas/./report.json\"\n\n[mcp.other]\ndescription = \"Other.\"\n",
        );
        assert_eq!(problems(&good), "");
        let at_limit = with_tools(&format!(
            "[mcp.report]\ndescription = \"{}\"\n",
            "\u{e9}".repeat(DESCRIPTION_LIMIT)
        ));
        assert_eq!(problems(&at_limit), "");
        for (text, wanted) in [
            (
                with_tools("[mcp.missing]\ndescription = \"d\"\n"),
                "mcp.\"missing\" is not one of commands",
            ),
            (
                format!(
                    "{TOP}\n[entry]\nexec = [\"run.sh\"]\n\n[mcp.report]\ndescription = \"d\"\n"
                ),
                "mcp requires commands",
            ),
            (
                with_tools("[mcp.report]\ndescription = \" \"\n"),
                "mcp.\"report\".description must not be empty",
            ),
            (
                with_tools(&format!(
                    "[mcp.report]\ndescription = \"{}\"\n",
                    "a".repeat(DESCRIPTION_LIMIT + 1)
                )),
                "must be at most 1024 characters",
            ),
            (
                with_tools("[mcp.report]\ninput = \"s.json\"\n"),
                "missing field `description`",
            ),
            (
                with_tools("[mcp.report]\ndescription = \"d\"\nschema = \"s.json\"\n"),
                "unknown field `schema`",
            ),
        ] {
            let found = problems(&text);
            assert!(found.contains(wanted), "{text}: {found}");
        }
        for input in ["", ".", "/abs/s.json", "../s.json", "a/../s.json", "a/.."] {
            let text = with_tools(&format!(
                "[mcp.report]\ndescription = \"d\"\ninput = \"{input}\"\n"
            ));
            let found = problems(&text);
            assert!(
                found.contains(&format!(
                    "mcp.\"report\".input {input:?} must be a path inside the plugin directory"
                )),
                "{input}: {found}"
            );
        }
    }

    fn plugin_with(dir: &Path, tools: &str) -> Plugin {
        let origin = Origin::Vendor {
            id: "lunar".to_string(),
            owner: "lunar".to_string(),
            url: "https://example.invalid/owner/repo".to_string(),
            path: "demo".to_string(),
            commit: "a".repeat(40),
        };
        discover::parse(dir, with_tools(tools), origin).unwrap()
    }

    #[test]
    fn tools_read_each_input_schema_without_failing_the_others() {
        let root = std::env::temp_dir().join(format!("lunar-mcp-tools-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dir = root.join("demo");
        fs::create_dir_all(dir.join("schemas")).unwrap();
        let schema =
            json!({"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"]});
        fs::write(dir.join("schemas/report.json"), schema.to_string()).unwrap();
        fs::write(dir.join("array.json"), "[]").unwrap();
        fs::write(dir.join("string.json"), r#"{"type": "string"}"#).unwrap();
        fs::write(dir.join("untyped.json"), r#"{"properties": {}}"#).unwrap();
        fs::write(dir.join("broken.json"), "{").unwrap();
        let big = format!(
            r#"{{"type": "object", "description": "{}"}}"#,
            "a".repeat(INPUT_LIMIT as usize)
        );
        fs::write(dir.join("big.json"), big).unwrap();
        fs::write(root.join("outside.json"), schema.to_string()).unwrap();
        symlink(root.join("outside.json"), dir.join("link.json")).unwrap();
        symlink(dir.join("schemas"), dir.join("linked")).unwrap();

        let cases: [(&str, Result<Value, &str>); 10] = [
            ("schemas/report.json", Ok(schema.clone())),
            ("array.json", Err("not a JSON object")),
            (
                "string.json",
                Err("the schema's \"type\" is not \"object\""),
            ),
            (
                "untyped.json",
                Err("the schema's \"type\" is not \"object\""),
            ),
            ("broken.json", Err("not JSON: ")),
            ("big.json", Err("larger than 65536 bytes")),
            ("missing.json", Err("no such file in the plugin directory")),
            ("link.json", Err("a symbolic link")),
            (
                "linked/report.json",
                Err("is a symbolic link or not a directory"),
            ),
            ("schemas", Err("not a regular file")),
        ];
        for (input, wanted) in cases {
            let plugin = plugin_with(
                &dir,
                &format!(
                    "[mcp.report]\ndescription = \"Reports.\"\ninput = \"{input}\"\n\n[mcp.other]\ndescription = \"Other.\"\n"
                ),
            );
            let tools = tools(&plugin);
            assert_eq!(tools.len(), 2, "{input}");
            // In command order: the empty object schema of a tool
            // without input is not affected by the other's.
            assert_eq!(tools[0].command, "other");
            assert_eq!(
                tools[0].input_schema,
                Some(json!({"type": "object", "properties": {}, "additionalProperties": false}))
            );
            assert_eq!(tools[0].problem, None);
            let tool = &tools[1];
            assert_eq!(tool.command, "report");
            assert_eq!(tool.description, "Reports.");
            match wanted {
                Ok(schema) => {
                    assert_eq!(tool.input_schema.as_ref(), Some(&schema), "{input}");
                    assert_eq!(tool.problem, None, "{input}");
                }
                Err(why) => {
                    assert_eq!(tool.input_schema, None, "{input}");
                    let problem = tool.problem.as_deref().unwrap_or_default();
                    assert!(
                        problem.starts_with(&format!("input {input}: ")) && problem.contains(why),
                        "{input}: {problem}"
                    );
                }
            }
        }
        let plugin = plugin_with(&dir, "");
        assert_eq!(tools(&plugin), Vec::new());
        let _ = fs::remove_dir_all(&root);
    }
}
