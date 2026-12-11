# Writing your first plugin

Chinese copy: [plugins.md](../../zh-CN/guide/plugins.md).

A plugin is a program that lunar runs against a finished build: a check that does not need to run on
every build, such as a stress test or a benchmark. lunar gives it the build in `context.json` and
reads its verdict from `result.json`. This page writes one, runs it and shows what to change.
[Build pipeline plugins](../reference/plugins.md) is the full reference.

## Create it

In the project (the configuration repository), run:

```sh
lunar plugin new demo
```

lunar writes two files into the first directory of `[plugins] paths` in `lunar.toml`, by default
`plugins/`:

- `plugins/demo/plugin.toml`, the manifest:

  ```toml
  name = "demo"
  description = "A first plugin: check that the build has a kernel Image"
  permission = "sandbox"
  schema = 1
  timeout = 600
  version = "0.1.0"

  [entry]
  exec = ["run.sh"]
  ```

  `name` must be the directory's name. `permission = "sandbox"` runs the entry point in a
  bubblewrap sandbox without network, where the build and the plugin directory are read-only and
  only the run directory and the plugin's cache are writable. `timeout` is how many seconds the entry
  point may run before lunar kills it and every process it started (3600 when the key is missing).
  `[entry] exec` is the program to start, relative to the plugin directory.
- `plugins/demo/run.sh`, the entry point: a shell script that reads the build ID and the kernel
  Image from the context and writes `result.json` with one check.

`lunar plugin list` now shows `demo`, and `lunar plugin show demo` shows its manifest and entry
point.

## Run it

A plugin runs against a build in `$LUNAR_HOME/dist/`. Pass the build ID, or a profile name for its
latest build:

```sh
lunar build <profile>              # if there is no build yet
lunar plugin run demo <profile>
```

The plugin passes when the build has a kernel Image. lunar prints the result and the run directory,
`dist/<build-id>/plugins/demo/<UTC time>/`, which holds:

- `context.json`, what lunar told the plugin;
- `run.log`, everything the entry point wrote to stdout and stderr (stderr also reaches your
  terminal, line by line);
- `result.json`, what the plugin wrote;
- `run.json`, what lunar recorded: the permission and how the entry point ran, its exit code, the
  timeout, whether the result was valid and lunar's exit code (`outcome`).

With `--json`, lunar prints `{"run": <run.json>, "result": <result.json or null>}` instead of text.

## What the entry point gets

lunar starts the entry point in the run directory, with:

- the context on stdin, the same text as `context.json`: the plugin (`name`, `version`, `dir`), the
  run (`id`, `dir`, `args`), the build (`id`, `dist`, `profile`, `source`, `kernel_release`,
  `version`, `features`, `image`, `config`, `build_json`), the runner and the number of jobs. All
  paths are absolute. `lunar schema plugin-context` prints its JSON Schema. Ignore fields you do
  not know: later versions of lunar may add some.
- `LUNAR_PLUGIN_OUT` (the run directory), `LUNAR_PLUGIN_CONTEXT` (the path of `context.json`) and
  `LUNAR_PLUGIN_CACHE` (a directory that lunar keeps for the plugin between runs).
- the arguments after `--` of `lunar plugin run`, after the fixed arguments of `exec`:
  `lunar plugin run demo <BUILD> -- --quick` passes `--quick`.

In the sandbox the environment holds only `PATH`, `LANG`, the variables above and any other
`LUNAR_PLUGIN_*` variable of lunar's environment.

## What it writes

The entry point writes `result.json` into the run directory and exits:

```json
{
  "schema_version": 1,
  "plugin": "demo",
  "build_id": "gki-android16-6.12-nightly.2026-12-04-20261204T010203",
  "status": "passed",
  "summary": "kernel Image present",
  "checks": [
    { "name": "build.image", "status": "pass", "expected": "present", "actual": "present" }
  ]
}
```

`plugin` and `build_id` must be those of the context. `status` is `passed`, `failed` or `skipped`;
`passed` has no check whose status is `fail`, and `failed` has at least one. A result may also list
`metrics` (`name`, `value`, `unit`, `better`), `artifacts` (files of the run directory to keep, such as
a report) and `notes`. `lunar schema plugin-result` prints its JSON Schema.

The exit code must agree with the result:

| Exit code | Meaning | lunar's exit code |
| --- | --- | --- |
| 0 | `status` is `passed` or `skipped`. | 0 |
| 3 | `status` is `failed`. | 3 |
| 4 | The plugin cannot use its arguments or the context; no result is needed. Say why on stderr. | 4 |
| Anything else | An error. | 1 |

Otherwise a missing or invalid result, an exit code that disagrees with `status`, a crash or a
timeout all make lunar exit with 1, and `error` in `run.json` says why. Exit code 4 needs no result.

## Make it yours

- Parse the context with `jq` or Python's `json` module.
- Choose the permission the plugin needs. `network` is the sandbox with the host's network. `host`
  runs the entry point on the host as your user, unisolated; a plugin needs it to reach a real device
  with `adb` or to call lunar back (for example `lunar qemu run`, with the command line of
  `lunar.argv_prefix` in the context).
- Set `timeout` above the longest run you expect. lunar kills the plugin without warning when it
  runs out, so a plugin that changes a device has no chance to undo its changes.
- Keep downloads or other data between runs in `LUNAR_PLUGIN_CACHE`.
- Check your files against the schemas: `lunar schema plugin`, `lunar schema plugin-context` and
  `lunar schema plugin-result` print them, and the build repository has copies in `docs/en/spec/`. A
  JSON Schema validator can check a `result.json`, and a TOML editor that takes a JSON Schema can
  check `plugin.toml`.

## Write it in Rust

```sh
lunar plugin new demo-rs --rust
cargo build --release --manifest-path plugins/demo-rs/Cargo.toml --target-dir plugins/demo-rs/target
lunar plugin run demo-rs <BUILD>
```

The Rust template is a Cargo package that uses the protocol types of the `lunar-plugin-api` crate
(`Context`, `PluginResult`, `Check` and the exit codes). Cargo fetches the crate from the build
repository. Its entry point is the binary that `cargo build --release` makes,
`target/release/demo-rs` in the plugin directory (`--target-dir` keeps it there when `CARGO_TARGET_DIR` or a Cargo configuration names another directory); build it again after each change. The template
ignores `target/` in its `.gitignore`; commit `Cargo.lock` with the plugin.

## Share it

A plugin in the project's `plugins/` is the project's own. To share it with other projects, put it
into a vendor (`plugins` in its `vendor.toml`). A repository that brings only plugins is a vendor
without features: its `vendor.toml` has no `namespace`, and `lunar.toml` lists it in `vendor`
without `ref`. Either way lunar locks the plugin in `lunar.lock` with `lunar vendor lock`, and
`trust.toml` caps its permission. A vendor's plugin may also have a `cargo` entry, which lunar
builds itself from the plugin's own `Cargo.toml` and `Cargo.lock`.
[Build pipeline plugins](../reference/plugins.md) describes both.
