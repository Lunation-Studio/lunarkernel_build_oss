---
name: lunar
description: Work on a LunarKernel project through lunar's MCP server - profiles, build plans, features, devices, checks, builds and QEMU boots.
---

# lunar (MCP tools)

1. Call `project` first: lunar.toml values, vendors, devices, sources, profile names and host
   problems.
2. Then ask what you need: `plan` (what a build of a profile uses), `profile`, `explain` (a
   feature, symbol, module or finding code), `features`, `feature_check`, `device`,
   `device_gaps`, `render`. `plugin_*` tools come from the project's plugins.
3. `check`, `build`, `verify_qemu`, `kmi_check`, `package`, `publish`, `clean` and `lock` run as
   jobs, one per project. With tasks: poll `tasks/get`, stop with `tasks/cancel`. Without: the
   call waits `wait_seconds`, then gives `job_id`; poll `job_status` at most once per 10 s,
   read `job_result`, stop with `job_cancel`.
4. `publish` (export), `clean`, `trust_add` (none/sandbox, no --features) and `lock` ask
   the user first, and exist only for clients that can ask. `lock.locked`: follow its hint.

Results are summaries of at most 16 KB (`omitted`: the cut lists); ask for `sections` (dotted
paths, `offset`/`limit`) or `view: "full"`. The whole document: `mcp.full_document`.

Every result ends with `mcp`: `exit_code` and lunar's `warning:`/`note:` lines. A warning that
the lock pins another lunar: results may differ.

Errors are `{"error": {"code", "message", "hint", "next"}}`; codes in `lunar://docs/errors.md`.
`next` lists lunar commands: `build --plan` → `plan`, `build` → `build`, `profile show` →
`profile`, `vendor list` → `features`, `vendor check` → `feature_check`, `device show`/`gaps` →
`device`/`device_gaps`, `check --all` → `check`, `verify qemu` → `verify_qemu`, `kmi check` →
`kmi_check`, `package` → `package`, `trust add` → `trust_add`, `lock --tool`, `vendor`,
`devices`, `external lock` → `lock`, `clean`, `publish`; others are for a terminal. A failed
check or a device with gaps is a normal result with a non-zero `mcp.exit_code`.
