// SPDX-License-Identifier: Apache-2.0
//! The tools of the project's command plugins: each command that a locked
//! sandbox plugin marks for MCP in its `[mcp.<command>]`, as
//! `lunar plugin list` reports it. A call runs `lunar <command>
//! --input=<arguments>`; the server reads no plugin file itself.

use serde_json::{Map, Value};

use crate::args::ArgError;

/// The prefix of a plugin tool's name: no built-in tool has it.
pub const PREFIX: &str = "plugin_";
/// The largest input of a call, in bytes (lunar takes no more).
const INPUT_LIMIT: usize = 64 << 10;

/// A tool that a plugin offers.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginTool {
    /// `plugin_<command>`.
    pub name: String,
    pub command: String,
    pub title: String,
    pub description: String,
    pub schema: Map<String, Value>,
}

/// Whether `name` is a command name that lunar accepts for a plugin:
/// `^[a-z][a-z0-9-]{0,31}$`.
fn is_command(name: &str) -> bool {
    name.len() <= 32
        && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The tools of the `lunar plugin list` document `doc`: those of the
/// vendor plugins that lunar.lock locks as declared, whose requirements
/// are met and whose permission is `sandbox`, for each command the plugin
/// provides and marks for MCP with a usable input schema. A document of
/// another shape (an error, a lunar without `mcp`) gives none.
pub fn from_list(doc: &Map<String, Value>) -> Vec<PluginTool> {
    let Some(Value::Array(found)) = doc.get("plugins") else {
        return Vec::new();
    };
    let commands_of = |plugin: &Value| -> Vec<String> {
        plugin
            .get("commands")
            .and_then(Value::as_array)
            .map(|c| {
                c.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
    };
    // A command has one provider; a list that names more (of any kind:
    // lunar refuses the command then) gives none of them.
    let mut providers: std::collections::BTreeMap<String, usize> = Default::default();
    for plugin in found {
        for command in commands_of(plugin) {
            *providers.entry(command).or_default() += 1;
        }
    }
    let mut tools: Vec<PluginTool> = Vec::new();
    for plugin in found {
        let text = |key: &str| plugin.get(key).and_then(Value::as_str);
        let usable = text("from").is_some_and(|from| from.starts_with("vendor:"))
            && plugin.get("lock_problem").is_some_and(Value::is_null)
            && plugin.get("available") == Some(&Value::Bool(true))
            && text("permission") == Some("sandbox");
        let (Some(name), true) = (text("name"), usable) else {
            continue;
        };
        let commands = commands_of(plugin);
        for tool in plugin
            .get("mcp")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            let command = tool.get("command").and_then(Value::as_str);
            let description = tool.get("description").and_then(Value::as_str);
            let schema = tool.get("input_schema").and_then(Value::as_object);
            let (Some(command), Some(description), Some(schema)) = (command, description, schema)
            else {
                continue;
            };
            if !is_command(command)
                || !commands.iter().any(|c| c == command)
                || providers.get(command) != Some(&1)
                || !tool.get("problem").is_none_or(Value::is_null)
                || schema.get("type").and_then(Value::as_str) != Some("object")
            {
                continue;
            }
            tools.push(PluginTool {
                name: format!("{PREFIX}{command}"),
                command: command.to_string(),
                title: format!("{command} (plugin {name})"),
                description: format!(
                    "From the plugin {name} ({}), run in a sandbox without network: {description}",
                    text("from").unwrap_or_default()
                ),
                schema: schema.clone(),
            });
        }
    }
    tools
}

/// The lunar arguments of a call of `tool` with `arguments`: the command
/// and `--input=<arguments as JSON>`. The plugin checks them against its
/// schema; the server only bounds their size.
pub fn argv(
    tool: &PluginTool,
    arguments: Option<Map<String, Value>>,
) -> Result<Vec<String>, ArgError> {
    let input = serde_json::to_string(&Value::Object(arguments.unwrap_or_default()))
        .map_err(|err| ArgError(format!("arguments: {err}")))?;
    if input.len() > INPUT_LIMIT {
        return Err(ArgError(format!(
            "arguments: larger than {INPUT_LIMIT} bytes as JSON"
        )));
    }
    Ok(vec![tool.command.clone(), format!("--input={input}")])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn plugin(overrides: Value) -> Value {
        let mut plugin = json!({
            "name": "bench",
            "from": "vendor:lunar-plugins",
            "lock_problem": null,
            "available": true,
            "permission": "sandbox",
            "commands": ["bench-report"],
            "mcp": [{
                "command": "bench-report",
                "description": "Summarize a bench run",
                "input_schema": { "type": "object", "properties": { "run": { "type": "string" } } },
                "problem": null
            }]
        });
        for (key, value) in overrides.as_object().unwrap() {
            plugin[key] = value.clone();
        }
        plugin
    }

    fn tools(plugins: Vec<Value>) -> Vec<PluginTool> {
        from_list(
            json!({ "schema_version": 1, "plugins": plugins })
                .as_object()
                .unwrap(),
        )
    }

    #[test]
    fn locked_sandbox_plugins_give_their_tools() {
        let found = tools(vec![plugin(json!({}))]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "plugin_bench-report");
        assert!(
            found[0]
                .description
                .contains("bench (vendor:lunar-plugins)")
        );
        assert_eq!(found[0].schema["type"], "object");
        let argv = argv(&found[0], json!({ "run": "r1" }).as_object().cloned()).unwrap();
        assert_eq!(argv, ["bench-report", r#"--input={"run":"r1"}"#]);
        assert_eq!(
            super::argv(&found[0], None).unwrap(),
            ["bench-report", "--input={}"]
        );
    }

    #[test]
    fn other_plugins_and_tools_are_left_out() {
        for overrides in [
            json!({ "from": "project" }),
            json!({ "lock_problem": "not locked" }),
            json!({ "available": false }),
            json!({ "permission": "network" }),
            json!({ "permission": "host" }),
            json!({ "commands": [] }),
            json!({ "mcp": [{ "command": "bench-report", "description": "x", "input_schema": null, "problem": "input x: not JSON" }] }),
            json!({ "mcp": [{ "command": "bench-report", "description": "x", "input_schema": { "type": "array" }, "problem": null }] }),
            json!({ "commands": ["Bad"], "mcp": [{ "command": "Bad", "description": "x", "input_schema": { "type": "object" }, "problem": null }] }),
        ] {
            assert!(
                tools(vec![plugin(overrides.clone())]).is_empty(),
                "{overrides}"
            );
        }
        // Two or three providers of one command: none, also when another
        // provider offers no tool or could not.
        assert!(tools(vec![plugin(json!({})), plugin(json!({ "name": "other" }))]).is_empty());
        let three = vec![
            plugin(json!({})),
            plugin(json!({ "name": "two" })),
            plugin(json!({ "name": "three" })),
        ];
        assert!(tools(three).is_empty());
        let unlisted = plugin(json!({ "name": "other", "from": "project", "mcp": [] }));
        assert!(tools(vec![plugin(json!({})), unlisted]).is_empty());
        // An error document, or a lunar that has no mcp field.
        assert!(
            from_list(
                json!({ "schema_version": 1, "error": {} })
                    .as_object()
                    .unwrap()
            )
            .is_empty()
        );
        let mut old = plugin(json!({}));
        old.as_object_mut().unwrap().remove("mcp");
        assert!(tools(vec![old]).is_empty());
    }

    #[test]
    fn big_inputs_are_refused() {
        let tool = &tools(vec![plugin(json!({}))])[0];
        let big = json!({ "run": "x".repeat(INPUT_LIMIT) });
        assert!(argv(tool, big.as_object().cloned()).is_err());
    }

    #[test]
    fn no_built_in_tool_has_the_prefix() {
        for tool in crate::tools::TOOLS {
            assert!(!tool.name().starts_with(PREFIX), "{}", tool.name());
        }
    }
}
