//! Entry of the @NAME@ plugin. lunar starts it in its run directory with the
//! context on stdin and reads result.json from there when it exits. Exit with
//! 0 for passed or skipped, 3 for failed and 4 when the arguments or the
//! context are not usable.

use std::io::Read;
use std::process::ExitCode;

use lunar_plugin_api::{
    Check, Context, EXIT_FAILED, EXIT_PASSED, EXIT_REJECTED, PluginResult, RESULT_FILE,
    ResultStatus, SCHEMA_VERSION,
};

fn exit(code: i32) -> ExitCode {
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

fn read_context() -> Result<Context, String> {
    let mut text = String::new();
    std::io::stdin()
        .read_to_string(&mut text)
        .map_err(|err| format!("cannot read the context: {err}"))?;
    let context: Context =
        serde_json::from_str(&text).map_err(|err| format!("cannot parse the context: {err}"))?;
    if context.schema_version != SCHEMA_VERSION {
        return Err(format!(
            "context schema_version {} is not {SCHEMA_VERSION}",
            context.schema_version
        ));
    }
    Ok(context)
}

fn main() -> ExitCode {
    let context = match read_context() {
        Ok(context) => context,
        Err(message) => {
            eprintln!("{message}");
            return exit(EXIT_REJECTED);
        }
    };
    let image = context
        .build
        .image
        .as_deref()
        .is_some_and(|path| path.is_file());
    let actual = if image { "present" } else { "missing" };
    let mut check = Check::new("build.image", image);
    check.expected = Some("present".to_string());
    check.actual = Some(actual.to_string());
    let result = PluginResult {
        schema_version: SCHEMA_VERSION,
        plugin: context.plugin.name.clone(),
        plugin_version: context.plugin.version.clone(),
        build_id: context.build.id.clone(),
        status: if image {
            ResultStatus::Passed
        } else {
            ResultStatus::Failed
        },
        summary: format!("kernel Image {actual}"),
        checks: vec![check],
        metrics: Vec::new(),
        artifacts: Vec::new(),
        notes: Vec::new(),
    };
    let path = context.run.dir.join(RESULT_FILE);
    let written = serde_json::to_string_pretty(&result)
        .map_err(std::io::Error::other)
        .and_then(|text| std::fs::write(&path, text + "\n"));
    if let Err(err) = written {
        eprintln!("cannot write {}: {err}", path.display());
        return ExitCode::FAILURE;
    }
    exit(if image { EXIT_PASSED } else { EXIT_FAILED })
}
