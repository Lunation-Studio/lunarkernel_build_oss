use std::ffi::OsString;
use std::path::Path;

use anyhow::Result;

use lunar_core::ConfigError;
use lunar_core::infra::home::Home;
use lunar_core::infra::report::display_lines;
use lunar_core::plugin::{api, command};

use crate::{Cli, Context, Output, VendorDir, vendor_source};

pub(crate) struct Invocation {
    command: api::Command,
    out: Option<String>,
    vendor: Option<String>,
    vendor_dir: Option<VendorDir>,
    lunar_dir: Option<String>,
    plugins_dir: Option<String>,
    plugins: Option<String>,
    help: bool,
}

/// Where a command runs: in a project, or outside one with LUNAR_HOME of
/// its own.
enum Scope {
    Project(Box<Context>),
    Outside(Home),
}

impl Scope {
    fn home(&self) -> &Home {
        match self {
            Scope::Project(ctx) => &ctx.home,
            Scope::Outside(home) => home,
        }
    }
}

pub(crate) fn tail_json(tail: &[OsString]) -> bool {
    tail.iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--json")
}

pub(crate) fn invalid(why: impl Into<String>) -> ConfigError {
    ConfigError::new(why)
        .with_code("cli.argument_invalid")
        .with_hint(
            "check the command arguments and use `--` before options intended only for the plugin",
        )
        .with_next("lunar plugin list")
}

/// The value of `--input`: a JSON object of at most
/// [`command::mcp::INPUT_LIMIT`] bytes as written.
fn input_object(text: &str) -> Result<serde_json::Map<String, serde_json::Value>, ConfigError> {
    if text.len() as u64 > command::mcp::INPUT_LIMIT {
        return Err(invalid(format!(
            "--input is larger than {} bytes",
            command::mcp::INPUT_LIMIT
        )));
    }
    match serde_json::from_str(text) {
        Ok(serde_json::Value::Object(object)) => Ok(object),
        Ok(_) => Err(invalid("--input must be a JSON object")),
        Err(err) => Err(invalid(format!("--input is not JSON: {err}"))),
    }
}

impl Invocation {
    pub(crate) fn parse(raw: &[OsString], json: bool, help: bool) -> Result<Self> {
        let mut args = raw
            .iter()
            .map(|arg| {
                arg.to_str()
                    .ok_or_else(|| invalid("command plugin arguments must be valid UTF-8"))
            })
            .collect::<Result<Vec<_>, _>>()?
            .into_iter();
        let name = args
            .next()
            .expect("clap includes the external command name");
        let mut call = Self {
            command: api::Command {
                name: name.to_string(),
                args: Vec::new(),
                json,
                input: None,
            },
            out: None,
            vendor: None,
            vendor_dir: None,
            lunar_dir: None,
            plugins_dir: None,
            plugins: None,
            help,
        };
        let mut vendor_dir = None;
        let mut input = None;
        let mut tail_json = false;
        while let Some(arg) = args.next() {
            if arg == "--" {
                call.command.args.extend(args.map(str::to_string));
                break;
            }
            let (option, value) = arg
                .split_once('=')
                .map_or((arg, None), |(opt, value)| (opt, Some(value)));
            let dest = match option {
                "--out" => &mut call.out,
                "--vendor" => &mut call.vendor,
                "--vendor-dir" => &mut vendor_dir,
                "--lunar-dir" => &mut call.lunar_dir,
                "--plugins-dir" => &mut call.plugins_dir,
                "--plugins" => &mut call.plugins,
                "--input" => &mut input,
                "--json" => {
                    if value.is_some() {
                        return Err(invalid("--json does not take a value").into());
                    }
                    if tail_json {
                        return Err(invalid(
                            "--json may be given only once after the command name",
                        )
                        .into());
                    }
                    tail_json = true;
                    call.command.json = true;
                    continue;
                }
                _ => {
                    call.command.args.push(arg.to_string());
                    continue;
                }
            };
            if dest.is_some() {
                return Err(invalid(format!("{option} may be given only once")).into());
            }
            let value = value
                .or_else(|| {
                    args.next()
                        .filter(|arg| !arg.starts_with('-') || *arg == "-")
                })
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    invalid(match option {
                        "--plugins" | "--vendor" => format!("{option} needs a vendor ID"),
                        "--input" => format!("{option} needs a JSON object"),
                        _ => format!("{option} needs a directory"),
                    })
                })?;
            *dest = Some(value.to_string());
        }
        call.vendor_dir = vendor_dir
            .as_deref()
            .map(VendorDir::parse)
            .transpose()
            .map_err(|why| invalid(format!("--vendor-dir: {why}")))?;
        call.command.input = input.as_deref().map(input_object).transpose()?;
        Ok(call)
    }

    pub(crate) fn name(&self) -> &str {
        &self.command.name
    }

    pub(crate) fn run(self, cli: &Cli, out: &Output) -> Result<u8> {
        // In a project its providers come first, then the global plugins;
        // outside one only the global plugins.
        let scope = match Context::load_optional(cli)? {
            Some(ctx) => Scope::Project(Box::new(ctx)),
            None => Scope::Outside(lunar_core::global::home(cli.home.as_deref(), None)?),
        };
        let provider = match &scope {
            Scope::Project(ctx) => super::plugin::command_provider(ctx, &self.command.name)?,
            Scope::Outside(home) => super::plugin::outside_provider(home, &self.command.name)?,
        };
        let plugin = &provider.plugin;
        if self.help {
            let command = format!("lunar {} --help", self.command.name);
            return Err(invalid(format!(
                "help for {} comes from its plugin",
                self.command.name
            ))
            .with_hint(format!("run `{command}`"))
            .with_next(command)
            .into());
        }
        for (option, source, given) in [
            ("--vendor", "vendor", self.vendor.is_some()),
            ("--vendor-dir", "vendor", self.vendor_dir.is_some()),
            ("--lunar-dir", "lunar", self.lunar_dir.is_some()),
            ("--plugins-dir", "plugins", self.plugins_dir.is_some()),
            ("--plugins", "plugins", self.plugins.is_some()),
        ] {
            if given && !plugin.manifest.reads.iter().any(|name| name == source) {
                return Err(invalid(format!(
                    "{option}: plugin {} does not read the {source} source",
                    plugin.name
                ))
                .into());
            }
        }
        // --input is the input of a command that the plugin offers to MCP:
        // checked against the plugin that runs, since lunar mcp chose the
        // command from an earlier plugin list.
        if self.command.input.is_some() {
            let offer = command::mcp::tools(plugin)
                .into_iter()
                .find(|tool| tool.command == self.command.name);
            let why = match offer {
                Some(tool) => tool.problem,
                None => Some(format!(
                    "plugin {} has no [mcp.{}] in its plugin.toml",
                    plugin.name, self.command.name
                )),
            };
            if let Some(why) = why {
                return Err(invalid(format!(
                    "--input: {} takes no input: {why}",
                    self.command.name
                ))
                .into());
            }
        }
        let project = match &scope {
            Scope::Project(ctx) => {
                let plugins = command::plugins_source(
                    &ctx.project,
                    &ctx.home.tmp_dir()?,
                    &ctx.lock,
                    self.plugins.as_deref(),
                    self.plugins_dir.as_deref().map(Path::new),
                )?;
                let (vendor_id, vendor) =
                    vendor_source(ctx, self.vendor.as_deref(), &self.vendor_dir)?;
                Some(command::ProjectSide {
                    project: &ctx.project,
                    lock: &ctx.lock,
                    trust: &ctx.trust,
                    vendor,
                    vendor_id,
                    lunar_dir: self.lunar_dir.as_deref().map(Path::new),
                    plugins,
                })
            }
            // No source is read: the options of one were refused above.
            Scope::Outside(_) => None,
        };
        let result = command::run(command::Request {
            plugin,
            home: scope.home(),
            lunar_exe: &std::env::current_exe()?,
            command: self.command,
            out: self.out.as_deref(),
            requires: provider.requires.clone(),
            bwrap: None,
            project,
        })?;
        if let Some(error) = result.error {
            return Err(command::reported_error(error, result.exit));
        }
        out.emit(&result.document, || {
            display_lines(result.text.as_deref().unwrap_or_default())
        })?;
        Ok(result.exit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_tail_takes_only_shared_options_before_the_separator() {
        let raw = [
            "publish",
            "alpha",
            "--lunar-dir=src",
            "--project",
            "plugin-arg",
            "--help",
            "--out",
            "dest",
            "--json",
            "--",
            "--out=pass",
            "--json",
            "--",
        ]
        .map(OsString::from);
        let invocation = Invocation::parse(&raw, true, false).unwrap();
        assert_eq!(invocation.lunar_dir.as_deref(), Some("src"));
        assert_eq!(invocation.out.as_deref(), Some("dest"));
        assert!(invocation.command.json);
        assert_eq!(
            invocation.command.args,
            [
                "alpha",
                "--project",
                "plugin-arg",
                "--help",
                "--out=pass",
                "--json",
                "--"
            ]
        );
        assert!(!tail_json(&[
            OsString::from("--"),
            OsString::from("--json")
        ]));
    }

    fn parsed(args: &[&str]) -> Result<Invocation> {
        let raw: Vec<OsString> = args.iter().map(OsString::from).collect();
        Invocation::parse(&raw, true, false)
    }

    fn refused(args: &[&str], wanted: &str) {
        let error = match parsed(args) {
            Ok(_) => panic!("{args:?} was accepted"),
            Err(error) => error,
        };
        let report = lunar_core::infra::error::error_report(&error);
        assert_eq!(report.code, "cli.argument_invalid", "{args:?}");
        assert!(format!("{error:#}").contains(wanted), "{args:?}: {error:#}");
    }

    #[test]
    fn command_tail_takes_one_json_object_input_before_the_separator() {
        let object = serde_json::json!({"id": "a=b", "deep": {"list": [1, "-x"]}});
        let text = object.to_string();
        for args in [
            vec![
                "report",
                "first",
                &format!("--input={text}"),
                "--",
                "--input=pass",
            ],
            vec!["report", "first", "--input", &text, "--", "--input=pass"],
        ] {
            let invocation = parsed(&args).unwrap();
            assert_eq!(
                invocation.command.input.map(serde_json::Value::Object),
                Some(object.clone()),
                "{args:?}"
            );
            assert_eq!(invocation.command.args, ["first", "--input=pass"]);
        }
        let invocation = parsed(&["report", "--", "--input", "{}"]).unwrap();
        assert_eq!(invocation.command.input, None);
        assert_eq!(invocation.command.args, ["--input", "{}"]);
        let context = serde_json::to_value(&parsed(&["report"]).unwrap().command).unwrap();
        assert!(context.get("input").is_none(), "{context}");
        let limit = command::mcp::INPUT_LIMIT as usize;
        let largest = format!(r#"{{"a":"{}"}}"#, "x".repeat(limit - 8));
        assert_eq!(largest.len(), limit);
        assert!(parsed(&["report", "--input", &largest]).is_ok());

        refused(
            &["report", "--input={}", "--input", "{}"],
            "--input may be given only once",
        );
        refused(&["report", "--input=[1]"], "--input must be a JSON object");
        refused(
            &["report", "--input", "\"text\""],
            "--input must be a JSON object",
        );
        refused(&["report", "--input={"], "--input is not JSON");
        refused(&["report", "--input="], "--input needs a JSON object");
        refused(&["report", "--input"], "--input needs a JSON object");
        refused(
            &["report", "--input", "--json"],
            "--input needs a JSON object",
        );
        let larger = format!(r#"{{"a":"{}"}}"#, "x".repeat(limit - 7));
        refused(
            &["report", &format!("--input={larger}")],
            "--input is larger than 65536 bytes",
        );
    }
}
