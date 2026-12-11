# MCP server

Status: started; pre-1.0. Chinese copy: [mcp.md](../../zh-CN/spec/mcp.md).

`lunar mcp` serves lunar to an AI agent over the Model Context Protocol (MCP): the inspection
commands, the commands that build, boot in QEMU, KMI-check and package a kernel, the read-only
commands that the project's locked command plugins offer, and, once the user agrees to each call,
the commands that publish, clean, trust a repository and lock. Each tool runs one lunar command with
`--json` and returns its document, summarized so that it fits a model's context. The tools are the
closed list below and the plugin tools: there is no tool that runs an arbitrary lunar command.
Errors use the codes in [errors.md](errors.md); the JSON documents the tools return are those of
[commands.md](commands.md) and the commands of [cli.md](../cli.md).

What the server does not do: it does not touch a device (no `adb`, no `fastboot`), and no tool
writes a tracked file of the project or `lunar.lock` without asking the user first. `build`,
`verify_qemu`, `kmi_check` and `package` run lunar with `--locked` and add builds, reports and
packages below `LUNAR_HOME`, as the same commands in a terminal do. `publish`, `clean`,
`trust_add` and `lock` write the project's `trust.toml` and `lunar.lock`, remove trees of
`LUNAR_HOME` or export a snapshot, and only after the user has agreed to that one call
([Tools that ask the user](#tools-that-ask-the-user)); there is no tool for `trust init`,
`trust add --features` or the `network` and `host` plugin levels. The server itself writes only
below `.lunar/mcp/` of the project. It reads no project or vendor file itself; what lunar's
documents say is all it knows.

## Starting the server

```sh
lunar mcp [--project <dir>] [--home <dir>] [--runner container|host] [--toolchain lock|system]
          [--warn <code>] [--allow <code>] [--allow-tool-mismatch]
```

The server speaks MCP on stdin and stdout until the client closes stdin. It is Linux only, and part
of the `mcp` cargo feature of the `lunar` crate, which is on by default; a build without it keeps
`mcp` reserved as a command word. Both MCP protocol versions, `2025-11-25` and the stateless
`2026-07-28`, work.

The global options `--project`, `--home`, `--runner`, `--toolchain`, `--warn`, `--allow` and
`--allow-tool-mismatch` are passed to every lunar the server runs ([cli.md](../cli.md)). `--project`
is passed as the project root the server found; `--home` as an absolute path. The server does not
hand itself over to the pinned lunar of `lunar.lock`, but each child it runs does, like any lunar
command ([commands.md](commands.md#hand-over-to-the-pinned-lunar)): the tool list is that of the
lunar that serves, the results are those of the pinned lunar. A pinned lunar older than `--locked`
refuses it (`cli.usage`), so `build`, `verify_qemu`, `kmi_check` and `package` fail until
`lunar.lock` pins a lunar that knows it. Likewise `clean` fails until it pins a lunar with
`clean --dry-run`, and `check` with `vendor_dir`, which names each section in `--only`, until it
pins a lunar that knows every one of them.

Without a project (none in the current directory or any parent, and no `--project`) the server still
starts. It then stores no documents, hides the tools that run as jobs (`check`, `build`,
`verify_qemu`, `kmi_check`, `package`, `publish`, `clean`, `lock`), `trust_add` and the job tools,
offers no plugin tools, and the tools that need a project return lunar's `project.not_found`.

## Tools

Every tool takes an object and refuses unknown arguments (`cli.argument_invalid`, exit code 4). An
array argument has at most 256 items.
`vendor_dir` is a vendor working tree to read instead of its locked commit, `[ID=]DIR` (`ID` names
the repository with features, `lunar` by default; a relative `DIR` starts at the project root). It
is a string or, except for `feature_check`, an array of such strings, one `--vendor-dir` each.
The hook plugins that lunar reads in place from such a working tree run in the sandbox, as every
hook plugin does ([plugins.md](../reference/plugins.md)). The format section of `check --all` runs
the `scripts/fmt.sh` of lunar's working tree on the host, so `check` with `vendor_dir` runs every
section but `format` and refuses `only: ["format"]`; check the format of a working tree in a
terminal. The feature sources of a working tree are built in the runner, as in a terminal.

| Tool | Runs | Arguments (required in bold) |
| --- | --- | --- |
| `project` | six commands, one part each: `config show --resolved`, `vendor show`, `device list`, `sources list`, `profile list`, `doctor` | none |
| `plan` | `build <profile> --plan` | **`profile`**; `channel` or `version` (not both); `day_number` (from 1); `until` (`configure`); `vendor_dir` |
| `explain` | `explain <subject>` | **`subject`**; `kind` (`feature`, `symbol`, `module`, `code`); `profile`; `vendor_dir` |
| `profile` | `profile show <profile> --resolved` | **`profile`**; `origin` (`--origin`); `vendor_dir` |
| `features` | `vendor list` | `query` (substring of an ID or alias, any case); `prefix` (a directory); `branch`; `mode` (`builtin` or `module`); `vendor`. The filters apply to the result |
| `feature_check` | `vendor check [ids...]` | `ids`; `source`; `vendor_dir`; `min_level` (`error`, `warning` (default), `note`) |
| `device` | `device show <device> <branch>` | **`device`**, **`branch`**; `resolved` (default true: `--resolved`) |
| `device_gaps` | `device gaps <device> <branch>` | **`device`**, **`branch`**; `profile`; `strict`; `vendor_dir`; `include_ok` |
| `render` | `vendor render <id>` | **`id`**; `mode` (`builtin` or `module`); `with` (feature IDs, each `--with`); `paths` |
| `check` | `check --all` | `offline` (default true: `--offline`); `only` (`vendor`, `lock`, `profiles`, `devices`, `format`, `allow`, `pins`, `index`; with `vendor_dir` every section but `format`, each `--only`); `strict`; `vendor_dir`; job arguments |
| `build` | `--locked build <profile>` | **`profile`**; `channel` or `version` (not both); `day_number` (from 1); `jobs`; `vendor_dir`; `qemu` (`auto` (default), `skip`: `--no-qemu`, `require`: `--require-qemu`); `until` (`configure`); job arguments |
| `verify_qemu` | `--locked verify qemu <build>` | **`build`** (a build ID, or a profile for its newest build); `modules` (a module set); `all`, `ignore_kmi` (only with `modules`); `qemu_timeout` (seconds, 1 to 86400: `--timeout`); `jobs`; job arguments |
| `kmi_check` | `--locked kmi check <build_id>` | **`build_id`**; `baseline` (a directory); job arguments |
| `package` | `--locked package <build_id>` | **`build_id`**; job arguments |
| `publish` | `--locked publish vendor --list`, or after the user agrees `--locked publish vendor --out=<root>/.lunar/mcp/publish/<id>` | `list` (default true; false exports); job arguments |
| `clean` | after the user agrees, `--locked clean` with `--work`, `--dist`, `--cache`, `--all` | at least one of `work`, `dist`, `cache`, `all` (each true or false); job arguments |
| `trust_add` | after the user agrees, `--locked trust add <url>` | **`url`** (`https://host/path`, `ssh://host/path`, `user@host:path` or `host/path`); `plugins` (`none` or `sandbox`: `--plugins`) |
| `lock` | after the user agrees, `lock --tool`, `vendor lock`, `devices lock` or `external lock [ids...]` | **`kind`** (`tool`, `vendor`, `devices`, `external`); `ids` (only with `external`); job arguments |
| `job_status`, `job_result`, `job_cancel` | none; they read a job | **`job_id`** |

`jobs` is a number from 1, `auto`, `half` or `all` (`--jobs`). The job arguments are `wait_seconds`
(0 to 50, default 25) and `timeout_minutes` (1 to 360; the default is in [Jobs](#jobs)). Every tool
except `job_status` and `job_cancel` also takes `view`, `sections`, `offset` and `limit`
([Shaping a result](#shaping-a-result)).

The tools that run lunar with `--locked` fail with lunar's `lock.locked` when the command would
change `lunar.lock`: run that command (or `lunar lock`) in a terminal, review and commit the lock,
then call the tool again. There is no argument for `--bless`, `--keep-work`, `--plan` or
`package --force`.

Notes on single tools:

- `project` is the one to call first. Its document has `project` (the root), `tool_mismatch` (the
  message of `lock.tool_mismatch`, said once, when a part found it) and one key per part: `config`,
  `vendor`, `devices`, `sources`, `profiles` (the profile names only) and `doctor` (the host checks
  that are not `ok`). Each part is lunar's document without its `schema_version`; a part that fails
  is `{"error": {"code", "message"}}` and does not fail the others. `mcp.exit_code` is the first
  non-zero exit code of the parts.
- `plan` and `build` read the release tags of the line's public repository for a channel template
  with `{n}`, unless `day_number` gives it; `build` also fetches the source and toolchains it lacks,
  and `package` the pinned AnyKernel3. `check` uses the network only for its `pins` section, which
  `offline` skips. These four tools are marked open-world.
- `feature_check` lists the features with problems at `min_level` or above; the counts by level and
  code cover all problems.
- `render` gives the paths, sizes and `appended` flag of the files; a file named in `paths` comes
  with its whole text, or, when that does not fit, as `{"truncated": true, "bytes": N}`. `paths`
  must be relative.
- `device_gaps` lists the `gap` and `unchecked` items; the `ok` items are only counted, unless
  `include_ok`.
- The job tools exist only for clients without the tasks extension ([Jobs](#jobs)).
- `publish` runs the project's `publish` command (a command plugin, [cli.md](../cli.md)) for the
  vendor repository at its locked commit. With `list` it writes nothing. An export goes to a new
  directory `.lunar/mcp/publish/<id>/` of the project, `<id>` in the form of a job ID, which the
  server names: a client cannot pass another path. Exports stay until they are removed.
- `clean` runs `lunar clean --dry-run` with the same flags first, for at most 5 minutes (it sizes
  every tree; `mcp.timeout` when it does not finish). When it would remove nothing, its document is
  the result, stored like that of any tool, and the user is not asked. Otherwise the question lists the paths and sizes (at most
  20 paths, then how many more), says that the job removes what those kinds of trees hold when it
  starts, and names the worktree pruning of `work` and `all` and the possible `podman system
  reset` of `all`.
- `trust_add` takes one URL per call and passes it normalized, as `trust.toml` stores it; a URL
  whose stored form lunar would not take back is `cli.argument_invalid`, whose message does not
  repeat the value, since it may hold a secret anywhere. Without `plugins`, an entry `trust.toml` has keeps its
  level and a new one gets `none`. It runs synchronously, one call at a time per server.
- `lock` is the one tool that runs lunar without `--locked`. `kind: "tool"` pins the lunar binary
  the server starts its commands from (`lunar lock --tool`, which never hands over); the question
  names that file, since a rebuild may have replaced it since the server started. A source that `trust.toml` does not list,
  or a plugin above its repository's level, fails with lunar's `trust.unconfirmed`; call
  `trust_add` first. `plan` and `lock` may use the network.

## Plugin tools

A vendor plugin that `lunar.lock` locks as declared, whose requirements are met and whose
permission is `sandbox`, offers each command it lists in `[mcp.<command>]` of its `plugin.toml`
([plugins.md](../reference/plugins.md)) as the tool `plugin_<command>`. The server learns them from
`lunar plugin list`, which it runs when a client lists the tools and again before each call of a
plugin tool, so that a call runs only a tool that the current list has. Left out
are the commands of project plugins, of plugins with the `network` or `host` permission, of plugins
with a lock or requirement problem, a command whose input schema is not usable, and a command that
more than one plugin provides (of any kind: lunar then refuses the command).

- The tool's input schema is the plugin's schema file (a JSON object schema), or, without one, an
  object that takes no arguments. The server does not check the arguments against it; the plugin
  does.
- A call runs `lunar <command> --input=<arguments as JSON>` (at most 64 KiB) synchronously, like the
  other tools ([Other tools](#other-tools)); the plugin runs in its sandbox, without network, and
  sees the sources read-only. The result is the command's document, summarized by the generic
  rules. lunar checks again, against the plugin it runs, that the plugin offers the command in
  `[mcp.<command>]` with a usable input schema, and refuses `--input` otherwise
  (`cli.argument_invalid`).
- The description starts with the plugin's name and vendor; the rest is the plugin's own text.
- The server passes every argument to the plugin and takes none of its own: a plugin tool has no
  `view`, `sections`, `offset` or `limit`. Its whole document is stored like any other.
- Plugin tools are marked read-only, not destructive and not open-world.

## Tools that ask the user

`publish` (when it exports), `clean`, `trust_add` and `lock` ask the user before they run, with an
elicitation form: a read-only text and one boolean field, `confirm` (title "Confirm", default
false). The text says what will run (the export directory; the paths and sizes that `clean` would
remove; the normalized URL and plugin level of `trust_add`; what `lock` writes), the project root,
and the lunar command line, every character other than printable ASCII escaped. It carries no
credential and no file content.

- These tools are listed only for a client that declares the `elicitation` capability with `form`
  (or without `form` and `url`, as clients of protocol `2025-06-18` declare it). Called by another
  client they fail with `mcp.not_exposed` and run nothing.
- The tool runs only when the user accepts the form with `confirm` true. Declining, dismissing,
  accepting with `confirm` false, an answer the server cannot read, or a client that cannot ask
  fails with `mcp.declined`, and nothing is written.
- On protocol `2026-07-28` the first call answers `input_required` with the form under the key
  `confirm` of `inputRequests` and a handle as `requestState`; the client asks the user and calls
  the tool again with the answer in `inputResponses` and the same `requestState`. The handle is
  128 random bits. The server keeps the command line it showed under it for 15 minutes, at most 32
  questions at a time, the oldest dropped first; a handle works once. A retry runs what the
  question showed only when it is the same call: the same tool, the same command line before the
  server's own additions, and the same time limit. Any other retry, or an unknown, used or expired
  handle, asks again.
- On protocol `2025-11-25` the server sends `elicitation/create` and waits for the answer within the
  call; cancelling the call is a no.
- `publish`, `clean` and `lock` run as jobs ([Jobs](#jobs)), so they never run beside another job
  of the project; while one runs they fail with `mcp.job_busy` before the user is asked. A build
  in a terminal, or a synchronous tool, may still run beside them.
- Asking writes nothing in the project: the server makes its job directory, and for an export
  `.lunar/mcp/publish/`, only once the user has agreed.
- lunar runs with `--json` and asks nothing itself. A source that needs trust is accepted only when
  `trust.toml` lists it, so `lock` writes only what the user has trusted; `trust_add` grants at
  most `sandbox`, and `features = true` is not available.

The question is not a security boundary: a client may answer it without a person (a hook of the
client, a script). It keeps a model from writing by mistake, like lunar's `[y/N]` in a terminal.
The confirmation covers the command line, not the files it reads: a change to `lunar.toml` or
`trust.toml` between the question and the run takes effect, as it would in a terminal.

## Results

A result is lunar's JSON document, in `structuredContent`. It is an error (`isError: true`) if and
only if the document has an `error` key (`code`, `message`, `at`, `why`, `hint`, `next`,
`exit_code`, as in [errors.md](errors.md)); a failure of the server itself is an error document of
the same shape. A document that does not start with `schema_version`, or no document at all, is
`mcp.child_failed` with the end of stderr in `why`.

The server adds a last key, `mcp`:

| Field | Meaning |
| --- | --- |
| `exit_code` | The exit code of the lunar that ran (`null` when it had none, or for a server error) |
| `stderr` | The `warning:` and `note:` lines of its stderr: at most 20 and 4 KB together, each cut to 300 characters, without control characters or repeats |
| `full_document` | The path of the stored whole document, when it was stored |

A call that returned a document also gives a resource link to it (`lunar://out/<name>`).

## Shaping a result

By default a result is a **summary**: the first key is `schema_version`, then `view: "summary"`,
`omitted` (the key path of each list that was cut, with its length), the tool's keys and `mcp`. A
summary is at most 16 KB of compact JSON, `mcp` included. An error document is always given as it
is.

| Tool | Summary |
| --- | --- |
| `plan` | `features` as the count, the counts by layer and the IDs; `patches` and `warnings` as counts; `patch_overlaps` as the count and the first files; `preflight.findings` as the count, the counts by code and the first findings (errors first, then warnings) with `code`, `level`, `at`, `file`, `line` and `message` |
| `profile` | `features` as `id`, `mode` and `layer`; `config`, `values` and `cmdline` as counts |
| `features` | `total`, `matched` and one page of the matching features; the subsystems of `prefix`, or their count |
| `feature_check` | `counts` by level and code, `total`, `matched` and one page of the features with their problems at `min_level` or above |
| `device_gaps` | `counts` by status, `matched` and one page of the items |
| `render` | the files as above |
| `check` | each section's `name`, `status`, `errors`, `warnings` and `reason`; the problems at error or warning level (30 first, errors first) with their section and counts of the notes; `allow` as `total`, `permanent` and `expiring` |
| `build` | `build` with `build_id`, `profile`, `version`, `kernel_release`, `runner`, `jobs_used`, `total_seconds`, `image_bytes`, the phases' `name` and `seconds`, `ccache` (`hits`, `misses`, `hit_rate`), the first 10 warnings, `features` and `modules` as counts, and `suppressed`; `kmi` with `passed` and the first 10 failures and warnings |
| other tools | the generic rules below |

The generic rules apply to every key that a rule above does not name, so a field that lunar adds is
summarized without a change here: an array up to 2 KB and an object up to 4 KB stay whole; a bigger
array becomes `{"count", "first"}` and a bigger object is summarized by key; a string is cut to 500
characters. A rule that does not find the fields it expects (an older pinned lunar, another
`schema_version`) falls back to the generic rules.

When a summary is over the limit, the rules run again with smaller samples (10, 3, then none),
smaller pages (down to a sixtyfourth of the page) and shorter strings (200 characters), and then
with every big array or object as its count. Last come the counts of the top-level keys, and
`{"view": "summary", "truncated": true, "bytes": N}` when even those do not fit.

A paged tool (`features`, `feature_check`, `device_gaps`) lists `limit` items from `offset` (default
`limit` 50, 50 and 100; at most 10000). The page says `offset` and, while items remain,
`next_offset`.

| Argument | Effect |
| --- | --- |
| `view: "full"` | The whole document, with `mcp`, when it is at most 64 KB; otherwise `{"view": "full", "truncated": true, "bytes": N}` |
| `sections` | The values at these key paths, verbatim, instead of the summary: `{"view": "sections", "sections": {...}, "missing": [...], "mcp": ...}`. Paths are dotted, with array indexes (`preflight.findings`, `sections.0.problems`). At most 64 KB, else `{"view": "sections", "truncated": true, "bytes": N}`; `sections` wins over `view` |
| `offset`, `limit` | Page the list of a paged tool; for a tool that is not paged, or a path of `sections`, they page the arrays that `sections` names, as `{"count", "offset", "items", "next_offset"}`. A paged tool slices the arrays of `sections` only when `limit` is given |

When an answer is `truncated`, ask for smaller `sections`, a page, or read the stored whole document.

## Stored documents

Every document of a successful call is stored whole, before it is shaped, in
`.lunar/mcp/out/<tool>-<UTC stamp>-<4 hex>.json` (for example
`plan-20261206T101500Z-3fa9.json`); `mcp.full_document` is its path. Documents are kept for 24 hours,
at most the newest 50. They are readable as the resource `lunar://out/<name>`. The result of a job is
stored once, as `<tool>-<job ID>.json`, however often it is read. Error documents are not stored;
their message and `why` are cut to 2000 bytes, their other strings to 500, and `next` to 10
commands of 300 bytes; an error that is still over 16 KB loses `why` and `next`. If storing fails, a
`note:` line in `mcp.stderr` says so.

`.lunar/mcp/` is created with mode 0700 and a `.gitignore` that ignores everything in it. The server
opens each directory below the project without following links, requires it to belong to lunar's
user, and creates files exclusively. A file it reads there must be a regular file of lunar's user
with a single name: a link, a hard link, a FIFO or a device is refused. A `.lunar/mcp` that does not
meet that fails with `runtime.failed`.

## Jobs

`check`, `build`, `verify_qemu`, `kmi_check` and `package` take minutes to an hour, so each runs as
a job that outlives the call; `publish`, `clean` and `lock` run as jobs too, so that they never run
beside another job of the project. The job lives in `.lunar/mcp/jobs/<id>/` of the project, with the ID
`<UTC stamp>-<4 hex>`.

- One job runs per project, whatever its tool. Calling the tool of the running job with the same
  arguments (the same lunar command line, the server's global options included; `view`,
  `sections`, `wait_seconds` and `timeout_minutes` do not count) returns that job. Anything else
  fails with `mcp.job_busy`, and so does a tool that asks the user, which looks for a running job
  before it asks.
- A client that supports the tasks extension gets a task whose ID is the job ID, and reads the result
  with `tasks/get` (there is no `tasks/result`) and stops it with `tasks/cancel`. The result is
  shaped as the call that started the job asked (`view`, `sections`, `offset`, `limit`). Its poll
  interval is 10 seconds and its time to live a day. These clients do not see the job tools.
- Other clients wait up to `wait_seconds` (default 25, at most 50). A finished job answers like the
  other tools; a job still running answers with its status: `job_id`, `tool`, `status`, `started`, `seconds`
  and `poll_after_seconds` (10). Then they poll `job_status` and read `job_result`, which shapes the
  result like the tool that started the job (`view`, `sections`, `offset`, `limit`).
- Status values: `running`, `succeeded`, `failed`, `cancelled`, `lost`. `job_cancel` asks the job's
  supervisor to stop it and answers with the status once it has stopped, or after 5 seconds. The
  result of a cancelled job is its status, not a document.
- A job is ended after `timeout_minutes` (default 90 for `build`, 60 for `verify_qemu`, 30 for the
  others; at most 360): `mcp.timeout`. It is also ended when lunar prints more than 64 MiB on stdout
  or stderr (`mcp.child_failed`). Jobs survive the server, and a later server of the same project
  finds them. They are kept for a day, at most the newest 20; an ID that is gone is
  `mcp.job_unknown`.
- Only the supervisor stops lunar: on a cancel, a timeout or too much output it kills lunar and every
  process that lunar started, also one that left lunar's process tree (they carry `LUNAR_MCP_JOB`,
  with a value unique to the run, in their environment; one that also cleared its environment is not
  found). lunar keeps the variable in the environment that its runners give a build, so make, the
  compilers, QEMU and the processes of a container carry it too. A process that lunar leaves behind after it ends normally runs on, but does not keep the
  project busy: the lock belongs to the supervisor alone.
- A job whose supervisor vanished (killed from outside, or the machine restarted) before it recorded
  the end reads as `lost`, and its result is `mcp.child_failed`, with what the supervisor printed, if
  anything, in `why`. lunar dies with its supervisor (the kernel's parent-death signal); processes
  that lunar started may run on until the next job starts: before it starts, the server kills every
  process that carries the marker of a job that never recorded its end. Each job directory keeps
  its marker in `marker`, with the device and inode of the job directory and of the jobs directory: a
  job directory copied or moved from another project (a backup taken while a job ran) names none of
  that project's processes. If a
  marked process has not died 10 seconds after it was killed (it is stuck in an uninterruptible
  system call), the new job does not start: `mcp.job_busy`. While a start looks for such
  processes, the lock names no job, and another start waits or fails with `mcp.job_busy`.
- Cancelling the `tools/call` of a waiting client stops the waiting, not the job.

The job runs the same lunar command as the server would, built from the tool table: the supervisor
checks the stored arguments again and never runs a command line from the job directory.

## Other tools

The other tools run synchronously:

- At most 4 children run at once; further calls wait for a slot.
- A child that runs longer than 30 seconds (from its start) is killed: `mcp.timeout`. The dry run
  that `clean` runs before it asks has 5 minutes.
- Each child runs in its own process group, with standard input from `/dev/null` and no shell. The
  process group is killed with it on a timeout, and when the call is cancelled or dropped.
- A child that prints more than 64 MiB on stdout or on stderr is killed at once: `mcp.child_failed`.

## Resources and skill

| URI | Content |
| --- | --- |
| `lunar://skills/lunar/SKILL.md` | How to use the tools. Offered as an MCP skill (skills extension) named `lunar` and as a resource |
| `lunar://docs/errors.md` | [errors.md](errors.md), as compiled into this lunar |
| `lunar://docs/commands.md` | [commands.md](commands.md), as compiled into this lunar |
| `lunar://out/<name>` | A stored whole document; `application/json` |

## Tool annotations

`build`, `verify_qemu`, `kmi_check`, `package`, `publish`, `clean`, `trust_add` and `lock` have
`readOnlyHint: false` and `idempotentHint: false`. Every other tool, plugin tools included, has
`readOnlyHint: true` and `idempotentHint: true`. `clean`, `trust_add` and `lock` have
`destructiveHint: true`: they remove trees of `LUNAR_HOME`, may lower the plugin level of a
`trust.toml` entry, and replace and remove entries of `lunar.lock`. The other tools have
`destructiveHint: false`: what `build`, `verify_qemu`, `kmi_check` and `package` replace is their own
output, such as the report of an earlier `verify_qemu` or `kmi_check` of the same build, and an
export of `publish` goes to a new directory. `openWorldHint` is true for `plan`, `check`, `build`,
`package` and `lock`, which may use the network, and false for the rest.

## Error codes the server adds

| Code | Exit | When |
| --- | --- | --- |
| `mcp.timeout` | 1 | A child ran over 30 seconds (the dry run of `clean`: 5 minutes), or a job over its time limit |
| `mcp.child_failed` | 1 | lunar printed no JSON document, or more than 64 MiB; it did not start; the call was cancelled; a job was lost or could not keep its result |
| `mcp.job_unknown` | 4 | No such job in this project |
| `mcp.job_busy` | 1 | Another job runs or is starting, or processes of a lost job did not die |
| `mcp.not_exposed` | 4 | A tool that asks the user was called by a client that did not declare form elicitation |
| `mcp.declined` | 4 | The user did not agree to a tool that asks, or could not be asked; nothing was written |

The errors of the lunar commands the tools run are passed on with their own codes, `lock.locked`
among them. A refused argument is `cli.argument_invalid`. On a server without a project the tools
that run as jobs, `trust_add`, the job tools and the plugin tools are not listed, and calling one is a
protocol error (unknown tool); so is calling a plugin tool that the current plugin list no longer
has.
