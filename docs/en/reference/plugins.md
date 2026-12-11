# Build pipeline plugins

Chinese copy: [plugins.md](../../zh-CN/reference/plugins.md).

Plugin protocol v1 for checks that run on a finished build.

Checks that do not need to run on every build live outside the core as plugins. The first is the zram stress check, which lives in the official plugin vendor. The core only provides discovery, context, execution, result validation, and service commands that plugins can call (currently only `lunar qemu run`). The core and Rust plugins share the protocol types in `crates/plugin-api`.

- **Discovery** finds plugins in three places: the project's `[plugins] paths`, the plugins that the vendors declare (the vendors of the vendor repository, and the vendors without features of `lunar.toml`, below). lunar has no plugins of its own. `[plugins] paths` in `lunar.toml` is optional and defaults to `["plugins"]`. Paths are relative to the project root, a directory named twice is searched once, and discovery skips directories that do not exist. Each immediate subdirectory containing `plugin.toml` counts as a plugin, except a staging directory of `lunar plugin new` (`.<name>.<pid>.<n>.new`). The name must match the directory name and the pattern `^[a-z0-9][a-z0-9-]{0,62}$`. The same name under two paths is a configuration error (exit code 4), and the error reports both directories. `plugin.toml` rejects unknown fields and accepts `schema = 1`, `name`, `version`, an optional `description`, an optional `permission` (see **Permission and sandbox**), an optional `timeout` (see **Timeout**), an optional `table` and `[keys]` (see [Profile keys](#profile-keys)), optional `hooks`, `data`, `[gates]` and `[inspect]` (see [Build hooks](#build-hooks)), and under `[entry]` exactly one of three forms. A plugin that registers keys may leave out `[entry]`; a plugin with neither is refused. With `bin = "<binary name>"`, lunar searches its own directory first, then `PATH`. If it cannot find the binary, it suggests `cargo build -p <name>`. With `exec = ["<relative path within the plugin directory>", <fixed arguments>...]`, the path cannot contain `..` or be absolute, and the file must be executable. With `cargo = "<package>"`, lunar builds a Cargo package, the plugin directory itself; only a vendor's plugin may have it, and a project's plugin with it is refused (see **Vendor Rust plugins**). An optional `requires` names the plugins and features the plugin needs (see [Requires](#requires)). `lunar plugin list --json` uses `summary`. The `manifest` in `lunar plugin show --json` uses `schema_version` and `summary`. Both commands show each plugin's `permission` and `from` (`project` or `vendor:<id>`). The plugins of the vendors that `lunar vendor add --global` installed for the user are a fourth source for commands, not for builds ([Global plugins](#global-plugins)).
- **Formats and a first plugin.** `lunar schema plugin`, `lunar schema plugin-context` and `lunar schema plugin-result` print the JSON Schemas (draft 2020-12) of `plugin.toml`, `context.json` and `result.json`; the committed copies are [plugin.schema.json](../spec/plugin.schema.json), [plugin-context.schema.json](../spec/plugin-context.schema.json) and [plugin-result.schema.json](../spec/plugin-result.schema.json), and a test keeps them current. The schema of `plugin.toml` rejects unknown keys, as lunar does; the other two allow them, because the protocol only adds fields and readers ignore the ones they do not know. What a schema cannot state stays with lunar: a plugin's name is its directory's, `result.json` names the plugin and the build of the context, and its artifacts exist. `lunar plugin new <name> [--rust]` writes a new plugin of the project into the first directory of `[plugins] paths` (a `name` that is not a plugin name is `cli.argument_invalid`; an empty `[plugins] paths` is `config.invalid`) from lunar's templates (`templates/plugin/` in the build repository): a `sandbox` plugin with `timeout = 600` whose entry point, `run.sh`, reads the build ID and the Image from the context and writes `result.json` with one check (`build.image`: passed when the build has a kernel Image, failed otherwise); with `--rust`, a Cargo package on `lunar-plugin-api` (a git dependency on the build repository until the crate is published) whose binary, `target/release/<name>` in its directory after `cargo build --release` (`next` names the command, with `--target-dir` so that `CARGO_TARGET_DIR` or a Cargo configuration cannot put the binary elsewhere), is the entry point (`exec`, since a project's plugin may not have a `cargo` entry). It writes the files into a hidden directory next to the plugin's and moves it into place, and replaces nothing: anything at the plugin's path, or a plugin of that name in another directory of `[plugins] paths`, is `plugin.exists` (exit code 4). A project plugin of the name of a vendor's plugin overrides it. `--json` prints `schema_version` 1, `name`, `dir` (relative to the project root when it is below it), `files` (relative to `dir`), `rust` and `next`. [Writing your first plugin](../guide/plugins.md) walks through it.
- **Vendor plugins.** A vendor repository (or a vendor without features, below) declares plugin directories in `plugins` of its `vendor.toml` (the root vendor's and each member's, a member's inside its directory), and `lunar vendor lock` locks each in the `plugin` table of `lunar.lock` with the vendor's commit, its path and its permission ([vendor.md](../spec/vendor.md)). Discovery adds them after the project's plugins, read from the locked commit and extracted for the command below `$LUNAR_HOME/tmp` (removed when the command ends), never from the vendor's working tree. A vendor plugin whose name the project's plugins have is not used: the project overrides it before anything else, so it is neither extracted nor locked, needs no trust and is no conflict, and `plugin list`, `plugin show` and `vendor lock` print a `note:` line that names both. A vendor plugin that cannot be extracted from the locked commit (a symbolic link in its directory, say) is left out with a `note:` line that says why; the other plugins stay usable, and `plugin show` or `plugin run` naming it fails with `plugin.not_extracted` (exit code 4), whose message carries the cause. Plugins of one name in two vendors are `trust.conflict` (exit code 4) at discovery and in `lunar vendor lock`; neither is picked. A plugin that the vendor's `vendor.toml` declares at the locked commit but `lunar.lock` does not lock with the same commit, path and permission is listed with `from` `vendor:<id> (not locked)` and a `lock_problem` in JSON, and `plugin run` refuses it with `plugin.not_locked` (exit code 4) before a run directory exists; run `lunar vendor lock`. The permission of every locked plugin must be within the `plugins` level of the vendor's `trust.toml` entry, or every command stops with `trust.unconfirmed` ([trust.md](../spec/trust.md)).
- **Single run** (`lunar plugin run <name> <BUILD> [-- <args>...]`) starts by resolving the plugin, entry point, and build. If any is missing, lunar exits with code 4 without creating a run directory. It creates `dist/<id>/plugins/<name>/<UTC time>/`, adding `-2`, `-3` for name collisions. It writes `context.json`, passes the same contents to the entry point on stdin, and sets `LUNAR_PLUGIN_OUT` (run directory), `LUNAR_PLUGIN_CONTEXT` (path to `context.json`) and `LUNAR_PLUGIN_CACHE` (the plugin's cache, which lunar creates and keeps between runs: `$LUNAR_HOME/plugin-cache/project/<key>/<name>` for a project plugin and `plugin-cache/vendor/<key>/<name>` for a vendor plugin, where the key is the first 16 hex digits of the SHA-256 of the project root or of the normalized URL of the vendor; plugins of one name from different origins or projects never share a cache). The run directory is the working directory. The entry point runs outside the runner: in a bubblewrap sandbox or on the host, as its `permission` says (or on the host where `--no-sandbox` acts, see **Permission and sandbox**). To use QEMU or similar services, the plugin calls a service command, which uses the runner selected by `--runner`. lunar writes both stdout and stderr to `run.log` and also forwards stderr to the terminal line by line. On the terminal, control characters other than the tab (C0, DEL, C1) and bidirectional overrides are escaped (`\u{1b}`), and a line longer than 64 KiB is shown in pieces; `run.log` keeps the raw bytes. The text form of the result (summary, checks, metrics, notes, the error), the version, description, manifest and entry that `plugin list` and `plugin show` print, every `note:` and progress line on stderr, and the error message and warnings lunar prints (which can quote a vendor's file name or a line of a plugin's `plugin.toml`) are escaped the same way; on stderr the line feed of a multi-line message is kept. The `--json` documents keep the text as written. In `--json` mode, stdout contains a single JSON object (`{"run": <run.json>, "result": <result.json or null>}`). The entry point has a timeout (see **Timeout**).
- **Timeout.** The entry point has the seconds of `--timeout` of `lunar plugin run`, else of `timeout` in `plugin.toml`, else 3600 (either from 1 to 604800, seven days). It has finished when it has exited and closed its stdout and stderr; when it has not by then, lunar kills it and every process it started: it stops the entry point and every process below it in `/proc` (each round waits until the processes it stopped have stopped before it looks for their children, so that none forks meanwhile), kills them all with `SIGKILL` and waits up to 10 seconds for them to die (a process stuck in an uninterruptible system call dies only when the call returns; lunar leaves it, and `error` says how many were left). No process gets `SIGTERM` first, so a plugin that changes a device should give itself a timeout well above its longest run. A sandboxed entry point's processes are all below bubblewrap, whose PID namespace ends with it. On the host (a `host` plugin, or one that `--no-sandbox` ran there), a process also counts as the entry point's when its environment holds `LUNAR_PLUGIN_OUT` with this run's directory, which every process the entry point starts inherits: that finds a process that left the tree, such as a daemon that forked twice or a worker that still holds the output after the entry point itself exited. A process that leaves the tree and also drops `LUNAR_PLUGIN_OUT` from its environment is out of reach, and so is one that a process outside the tree forks and leaves while lunar looks. lunar prints `plugin <name> did not finish within its timeout of <N> s: lunar killed the entry and every process it started (<count> in all)`, reads what is left of the output for at most 2 seconds (a process outside the tree may still hold a pipe, and lunar does not wait for it), and writes `run.json` with `timed_out` `true` and an `error` that starts `the plugin did not finish within its timeout of <N> s` (and ends with why the entry point did not start in the sandbox, when it did not). The outcome is 1 whatever the entry point wrote or exited with; a valid `result.json` is still shown. The timeout covers the entry point: not the build of a `cargo` entry, nor the wait for another run of the same plugin to release the plugin's cache. A `plugin.toml` with `timeout` needs a lunar that knows the key: older ones refuse it as an unknown field.
- **Vendors without features.** A vendor that brings only plugins is a git repository with a `vendor.toml` at its root that has no `namespace` ([vendor.md](../spec/vendor.md#vendors-without-features)); it has no features, module groups or data directories of its own. It has one load path, that of every vendor plugin. The official plugins (`device-bench`, `zram-stress`) are in the official vendor without features, `https://github.com/Lunation-Studio/lunarkernel_plugins_oss`, which the examples name `lunar-plugins`.
  - `lunar.toml`: an entry of `vendor` without `ref` and with another `id` than `lunar` (`{ id = "lunar-plugins", local = "<clone>", url = "<url>" }`). Its `vendor.toml` must have the same `id` and no `namespace`; with `namespace` it is a repository with features, which lunar locks, indexes and builds beside lunar's and whose plugins it reads from that repository ([vendor.md](../spec/vendor.md#other-repositories-with-features)). `url` is a repository URL that `trust.toml` must list ([trust.md](../spec/trust.md)). A `[plugins] repos` table is `config.invalid`: move each entry to `vendor`.
  - `lunar vendor lock` locks it at the commit of the `main` branch of its local clone, as it does `lunar`, reads its `vendor.toml` and the `plugin.toml` of each plugin in `plugins`, and writes its `vendor` row and one `plugin` row per plugin (`name`, `commit`, `from = "vendor:<id>"`, `path`, `permission`) to `lunar.lock`. The `plugins` level of the `trust.toml` entry of its URL caps the permission of each plugin, and a terminal confirms the changes like any other lock change ([trust.md](../spec/trust.md)). A plugin whose name the project's plugins have is not locked (project override, a `note:` line).
  - A plugin of a vendor without features is read from its locked commit in the local clone, never from a working tree: `--vendor-dir` takes only the `lunar` vendor, and a tree whose root `vendor.toml` has no `namespace` is refused (`E-VENDOR`: "a vendor without features is not a vendor source; list it in the vendor list of lunar.toml"). To develop one, give the project a plugin of the same name.
  - Discovery order: the project's plugins, `lunar`, then the other vendors in ID order. A vendor without features that `lunar.toml` lists and `lunar.lock` does not lock stops every command that reads the lock with `vendor.not_locked` (`next` `lunar vendor lock`), when the `main` of its local clone lists plugins. A plugin that its `vendor.toml` declares but `lunar.lock` does not lock with the same commit, path and permission is listed with `from` `vendor:<id> (not locked)`, and `plugin run` refuses it with `plugin.not_locked` (exit code 4).
  - Source check: when `lunar vendor lock` writes a row of permission `network` or `host` that the previous lock did not have with the same URL and commit and at least that permission (a new plugin, a new commit or URL, a higher permission, or a project override that went away), lunar checks that the locked commit is on the `main` branch of the vendor's `url`: the remote tip equals it, or it is an ancestor of the tip, tested in a temporary bare repository (a URL that git rewrites with `insteadOf` cannot be checked). A commit that is not on it, or cannot be checked (offline, say), needs a confirmation at a terminal and is refused without one (`trust.unconfirmed`: "commit X is not on the main branch of <url> (or could not be checked); its network or host plugins would run code that the trusted URL does not have"); a commit that is on it is only noted ("on <url> main"). One commit of one URL is checked once per `vendor lock`, and a row that did not change causes no network request. `lunar plugin run --no-sandbox` checks the same again before it puts a plugin of a vendor on the host (see **Permission and sandbox**).
  - Scope: the plugins of a vendor without features act on the vendors that require it ([Scope](#scope)).
  - Names: a plugin's name is unique across all vendors.
- **Vendor Rust plugins.** A vendor's plugin may have `[entry] cargo = "<package>"` too (letters, digits, `-` and `_`, starting with a letter, at most 64 characters), a package with a `bin` of the same name. `lunar plugin list` shows `cargo:<package>` as the entry, and FOUND is `yes` once the plugin is built.
  - Its directory is the Cargo package: `Cargo.toml` (a package of its own; an empty `[workspace]` table keeps it out of any workspace around it in a working tree) and `Cargo.lock` are required, so each Rust plugin has its own pair, else running it is `config.invalid`. `lunar plugin run` builds it first with `cargo build --release --locked --offline --manifest-path …`. Without a fetch it fails with `plugin.not_fetched` (exit code 4).
  - Every Cargo input stays inside the plugin directory. For each `Cargo.toml` in it, a `path` of a dependency (also of `[target.*.*]` tables and `[workspace.dependencies]`), of `[patch.*]` or `[replace]`, `package.workspace`, `package.build`, the `path` of `[lib]`, `[[bin]]`, `[[example]]`, `[[test]]` or `[[bench]]`, and the `members` and `exclude` of a `[workspace]` must lead to a place in the directory (a `members` or `exclude` pattern longer than 4096 bytes is refused before it is expanded), and a package that inherits with `workspace = true` needs a workspace root in the directory that has it as a member. A workspace of several packages inside one plugin directory is fine. A top-level `target` or `.git` entry in the plugin directory of the locked commit is refused, too, since the content key leaves it out and the build would see it. `lunar vendor lock` and discovery report each as `config.invalid` that names the file and the key, with `next` `lunar vendor lock`. `lunar vendor lock` checks the plugin directory as it extracts it from the locked commit; when it cannot extract it, the lock stops: a symbolic link in the export is `config.invalid` that names the plugin, its vendor and the link, and the hint says to remove the link or the plugin.
  - Build isolation is the plugin's own. A `host` plugin builds on the host. A `sandbox` or `network` plugin builds in a bubblewrap sandbox without network that mounts the toolchain, the Cargo home and the plugin directory read-only and writes only its target directory; with `--no-sandbox` where bubblewrap is unavailable, the build runs on the host unisolated, with a cleaned environment. cargo runs in `/`, and lunar removes the `config`, `config.toml`, `credentials` and `credentials.toml` files of the Cargo home before each run, so no `.cargo/config.toml` of the vendor, the project or the user is read. A sandbox mounts only `cargo`, `rustc`, `lib/rustlib` and the shared libraries rustc loads of a toolchain outside `/usr`, never the rest of its prefix. `_cargo` is lunar's user's alone (mode 0700), and no set-id bit stays in a target directory after a sandboxed build. The toolchain is the one that `rustc --print sysroot` names, run from `/`; without one the run fails with `plugin.build_unavailable`. A failed build is `plugin.build_failed` and shows the end of cargo's output; both exit with code 1.
  - Cache: `$LUNAR_HOME/plugin-cache/vendor/<key>/_cargo/` holds `home` (the Cargo home), `fetched/<SHA-256 of Cargo.lock>`, `target/<content key>/<plugin>` and `bin/<content key>/<plugin>/<package>` (the built binary), where the content key is the SHA-256 of the plugin directory's files (sorted relative paths, permission bits and contents, the top-level directories `target` and `.git` left out; a file or a link of either name counts; a FIFO, a socket or a device in the directory is an error, never opened, and the key reads at most 256 MiB). The build sandbox and the hook sandbox hide those two directories under an empty read-only tmpfs, so nothing the key leaves out is an input. So a locked commit and a vendor working tree (`--vendor-dir`) with the same files share the binary, and the same Cargo.lock shares the fetch. The plugin's own cache is `plugin-cache/vendor/<key>/<name>`.
  - `lunar plugin fetch` only fetches Cargo dependencies, with `cargo fetch --locked` at the locked commit for every locked vendor plugin with a `cargo` entry; it fetches no git repository. A Rust plugin of `lunar` fetches by its own permission: on the host with permission `host` (a private git dependency needs the user's credentials), otherwise in the network sandbox. All the Rust plugins of a vendor without features fetch on the host when that vendor has an effective host plugin with a `cargo` entry (no project plugin overrides it) that `lunar.lock` locks as declared; otherwise they fetch in the network sandbox. A host plugin with an `exec` or `bin` entry does not count. A plugin that `lunar.lock` does not lock as declared is reported with `plugin.not_locked`, and one that cannot be extracted from the locked commit is listed by name with its error; the others go on, and the exit code is 1. The text form lists PLUGIN, FROM, COMMIT and CARGO (`fetched on the host`, `fetched in the network sandbox` or `-`). `--json` prints `schema_version` 2 and `vendor_plugins` (`name`, `from`, `path`, `commit`, `cargo`, `error`); it has no `repositories`. `lunar plugin fetch --vendor-dir <dir>` fetches instead the Rust plugins with hooks that the vendor working tree `<dir>` declares, read in place, by their own `Cargo.lock`, as a build with `--vendor-dir` runs them (on the host for permission `host`, otherwise in the network sandbox); the locked plugins are left to the command without the option, and a plugin above the `plugins` level that `trust.toml` gives the repository of the tree is not fetched (`plugin.not_locked`). No other command uses the network for a plugin: a run or a hook whose binary is not built and whose dependencies are not fetched fails with `plugin.not_fetched` (`next` `lunar plugin fetch`, or `lunar plugin fetch --vendor-dir <vendor working tree>` for a plugin of a working tree).
- **Permission and sandbox.** `permission` in `plugin.toml` says what the entry point may do; without it the plugin is `sandbox`. A plugin without `[entry]` has no entry point, and its permission is `none`. Whoever brings the plugin, it runs with its own permission; the one exception is `--no-sandbox` (below) on a host that cannot sandbox.
  - `sandbox`: the entry point runs in bubblewrap (`bwrap`) with new user, mount, PID, IPC, UTS, cgroup and network namespaces (`--unshare-all`, with `--unshare-user` given as well, because `--unshare-all` makes the user namespace optional when bwrap runs as root), no nested user namespaces (`--disable-userns`, when bwrap knows it), `--die-with-parent`, `--new-session` and no capabilities (`--cap-drop ALL`). Its environment is cleared (`--clearenv`) and holds only `PATH` and `LANG` of lunar's environment, lunar's other `LUNAR_PLUGIN_*` variables, and the three variables above. It sees, read-only: `/usr` with the `/bin`, `/sbin`, `/lib`, `/lib32`, `/lib64` and `/libx32` of the host (the same links on a merged-`/usr` system); from `/etc` only `ld.so.cache`, `ld.so.conf`, `ld.so.conf.d`, `alternatives`, `localtime`, `passwd`, `group` and `nsswitch.conf`; the plugin directory; the entry program and the lunar executable when they are outside the plugin directory and `/usr` (a `bin` next to lunar); and the build's `dist/<id>`. It gets a new `/proc`, with `/proc/sys`, `/proc/sysrq-trigger`, `/proc/irq` and `/proc/bus` read-only, a minimal `/dev` and an empty `/tmp`. It can write only its run directory and its cache in `$LUNAR_HOME/plugin-cache`. No file descriptor that lunar inherited from its caller (a jobserver pipe, a directory left open) reaches it: lunar marks every descriptor above stderr close-on-exec before bubblewrap starts (the ones `/proc/self/fd` lists; without `/proc` the entry point does not start). Every path is bound at its own path, so the paths of the context stay valid. Nothing else of the host exists inside: not the home directory, the SSH agent socket, git credentials, the rest of `LUNAR_HOME` or the project. No network: not even the host's loopback.
  - `network`: the same sandbox with the host's network (`--share-net`), and from `/etc` also `resolv.conf`, `hosts`, `host.conf`, `gai.conf`, `services`, `protocols` and the CA certificates (`/etc/ssl/certs`, `/etc/ssl/openssl.cnf`, `/etc/ca-certificates/extracted`, `/etc/pki/ca-trust`, `/etc/pki/tls/certs`, `/etc/pki/tls/openssl.cnf`), never all of `/etc/ssl` or `/etc/pki`, whose `private` directories hold host keys.
  - `host`: not isolated; the entry point runs on the host with lunar's environment, as every plugin did before permissions existed. Plugins that use a real device (adb) or call lunar back need it (a sandboxed plugin that `--no-sandbox` runs on the host can do both, but that switch acts only on a host that cannot sandbox, so such a plugin declares `host`): a plugin that runs adb or calls `lunar qemu run` is of this kind. Listings show it as `host (not isolated)`.
  - When lunar runs as root (a container, `sudo`), the entry point is root of its user namespace and owns what it creates as root on the host. The read-only `/proc/sys` keeps it from changing the kernel's settings. After the run lunar clears the setuid and setgid bits of the run directory, the cache, and every regular file and directory below them, which outside the sandbox's `nosuid` mounts would work. Links, FIFOs, sockets and devices are left as they are (their bits mean nothing). The sweep opens each name below the descriptor of its directory and never follows a link, so no path length stops it, but it holds about one open directory per level, so a tree deeper than lunar's open file limit cannot be walked to the bottom; a directory that its owner may not read is given `u+rwx` first. Whatever it cannot read or change is not skipped: `run.json` records `set_id_cleared: false`, `error` names each path, the run's outcome is 1, and lunar makes the run directory and the cache `0700` (through the descriptors it swept with), so that no other user can reach a set-ID file that may be left below them (`set_id_cleared` is `true` after a clean sweep, `null` for a host run). While the entry point runs, such a file exists there, so keep `LUNAR_HOME` closed to other users (a root lunar's home usually is).
  - A run holds an exclusive lock on the plugin's cache from before the entry point starts until the sweep is done, so runs of one plugin take turns: a second run prints `waiting for another run of plugin <name> to finish with its cache` and starts when the first is done. No other run writes the cache while lunar sweeps it.
  - The context still names `lunar.exe` and `argv_prefix`, but only a plugin that runs on the host (a `host` plugin, or one that `--no-sandbox` ran there) can call lunar back: in a sandbox the project, `LUNAR_HOME` and the runner do not exist.
  - Mount policy: every sandbox that runs plugin code (`lunar plugin run`, the build hooks of every stage, a command plugin, and the `cargo fetch` and `cargo build` of a Rust plugin) is checked before bubblewrap starts, on the very options that lunar passes to it. Each bind source (the system directories, the files of `/etc`, the toolchain, the Cargo home, the package or plugin directory, the entry program, the build, the run directory) is resolved with every link followed; an optional source that is not there is skipped, and one that does not exist yet counts as its nearest existing ancestor, resolved, plus the names below it. No source may be, contain or lie inside a protected tree of `LUNAR_HOME`, each resolved the same way, whether it exists yet or not: `keys` (the build keys), `tmp` (lunar's scratch directory, which holds the run directories of hooks and command plugins, the sources staged for command plugins and the extracted locked plugins), `work` (the source and out trees of every build), `modules` (the module sets) and `cache` (the Git repositories, sources, ccache and toolchains that builds reuse). In `tmp` a sandbox binds only the directories that lunar created for it, each exactly as itself and read-only unless noted: a hook's or command plugin's own run directory (writable), the sources that lunar laid out for a command plugin next to its run directory, a locked vendor plugin's extracted directory (also its Cargo package), and the plugin's directory in it for `plugin run`; never `tmp` itself, never a directory that holds another sandbox's, and never a plugin directory that lunar read in place (a vendor working tree that lies in `tmp`). A sandbox that breaks the rule does not start: `plugin.sandbox_unsafe` (exit code 4) names the bind source and the protected tree. The usual cause is a `LUNAR_HOME` below a directory that every sandbox binds, such as `/usr`, or inside a plugin directory; move it out. Each sandbox keeps its network as above: the Cargo fetch has the host's network, the build and the hooks have none, and `plugin run` follows the plugin's permission. Out of scope: a host bind mount that shows a protected tree at another path (lunar sees two unrelated paths), and a local user who renames directories between the check and the start of bubblewrap (that user can read the keys anyway).
  - lunar finds `bwrap` in `PATH` (made absolute, as is a `bin` entry, because the entry point starts in the run directory) and, once per run and kind of sandbox, starts lunar itself (no program of `PATH` but `bwrap`) in the namespaces of that kind (a `network` probe shares the host's network, as the plugin will) to report its user namespace, which must be a new one. When `bwrap` is missing, cannot create the namespaces, or runs the command without a user namespace of its own, a `sandbox` or `network` plugin does not run: `plugin.sandbox_unavailable` (exit code 1), before a run directory is created. lunar never runs such a plugin on the host on its own (only `--no-sandbox`, below, does). Both runners use the same sandbox: the entry point never runs in the build container. Where user namespaces are refused (Ubuntu 24.04 restricts them through AppArmor), allow them for bwrap only with an AppArmor profile in `/etc/apparmor.d/bwrap`, loaded with `sudo apparmor_parser -r /etc/apparmor.d/bwrap`:

    ```
    abi <abi/4.0>,
    include <tunables/global>
    profile bwrap /usr/bin/bwrap flags=(unconfined) {
      userns,
      include if exists <local/bwrap>
    }
    ```

    Only failing that, set `kernel.apparmor_restrict_unprivileged_userns` to `0`, which allows user namespaces for every program.
  - `--no-sandbox`: where neither can be done (inside an Android chroot, or in a Docker container under its default seccomp profile, bubblewrap often cannot start; not tested), `lunar plugin run --no-sandbox <name> <BUILD>` runs a `sandbox` or `network` plugin on the host. It takes effect only when the probe above shows that this host refuses the sandbox: the kernel cannot start any `bwrap` of `PATH` (lunar tries each in order, as a shell does: `EPERM`, `ENOENT`, `ENOEXEC`, `EACCES`, `ENOTDIR` or `EISDIR`); `bwrap`'s first line (`bwrap: …`, read with `LC_ALL=C`), about setting up the namespaces (creating them, the uid or gid map, mounting `/proc` or the new root, `pivot_root`, the loopback device) says `Operation not permitted`, `Permission denied`, `Invalid argument` or `Function not implemented`, or that the kernel does not allow or support them; seccomp kills `bwrap` or its setup (`SIGSYS`, or exit code 128 + `SIGSYS`); creating the namespaces fails with `ENOSPC` while `user.max_user_namespaces` is 0; or `bwrap` runs the probe in lunar's own user namespace; each but the first on two probes in a row, so that a race with the host does not count. No other failure counts, and the plugin does not run (`plugin.sandbox_unavailable`, whose message ends `which this failure does not show`): running out of processes, memory, descriptors or namespaces, being killed by another signal, failing to bind the host's files (`Can't bind mount`; a mount that the host unmounts meanwhile can cause it), a `bwrap` that the dynamic loader or a wrapper script cannot start (exit code 126 or 127 without a `bwrap:` line; lunar then tries the next one, and after it only one that works counts), and a failure after `bwrap` set the sandbox up: lunar died in it, could not be started there (`bwrap: execvp`; keep lunar where the sandbox can reach it, not below a directory that only its owner may enter), or failed or reported no namespace without a `bwrap:` line. Where bubblewrap works, the plugin still runs in its sandbox and lunar prints a `note:` that the switch changes nothing (it does the same for a `host` plugin). The switch exists only on the command line, never in `lunar.toml` or as an environment variable: the project repository is shared, and a setting there would turn the sandbox off for everyone who uses it, CI included. A plugin of a vendor runs this way only when `trust.toml` gives its repository `plugins = "host"` and its locked commit is on the `main` branch of the vendor's `url` (lunar checks that now, as `lunar vendor lock` does; a commit that is not on it, or that cannot be checked, is refused with `trust.unconfirmed` and never asked, since `plugins = "host"` trusts the repository, not a commit that only the local clone has); below that the run is refused with `trust.unconfirmed` (exit code 4, `at` `lunar.lock: plugin <name>`, `next` `lunar trust add '<url>' --plugins host`) before a run directory is created. The project's plugins are not capped. Such a run has no isolation: the entry point can read and write whatever lunar's user can, and reaches the network. It keeps two things of the sandbox: the environment (`PATH`, `LANG` and the `LUNAR_PLUGIN_*` variables, nothing else of lunar's), and no file descriptor that lunar inherited reaches it. lunar does not sweep set-ID bits after it (`set_id_cleared` is `null`). On every such run lunar prints `warning: plugin <name> is not isolated (--no-sandbox): <reason>` to stderr, the text form shows `host (not isolated: --no-sandbox)`, and `run.json` (and `--json`) records `isolation` `host` with `sandbox_skipped`.
  - Known limits: trusting a vendor repository means trusting its Makefiles and scripts, which run during the build; the container runner isolates the build, the host runner does not. The plugin sandbox only keeps a plugin from being more dangerous than the build itself. A `network` plugin shares the host's network namespace, so it can reach services that listen on the host's loopback and abstract Unix sockets; on a desktop whose X11 display admits local clients without a cookie, that includes the display, and keystrokes sent to it act as the user. `lunar trust add --plugins network`, `trust init` and the confirmation of a lock change say so where they grant the level. The sandbox is no seccomp filter: the entry point can make any system call the kernel allows in a user namespace.
- **Context** contains `schema_version`, `plugin` (`name`, `version`, `dir`), `run` (`id`, `dir`, `args`), `lunar` (`exe`, `argv_prefix`), `build` (`id`, `dist`, `profile`, `source`, `kernel_release`, `version`, `features` (`features[].name` from `build.json`), `image`, `config` (`null` if the file does not exist), `build_json`), `runner` (`host` / `container`), `jobs` (the resolved numeric value of `general.jobs`), and `requires` (the judged entries of the plugin's `requires`, left out when it has none; see [Requires](#requires)). Plugins must use `argv_prefix` when calling back into lunar. The prefix always includes the resolved `--home` and `--project` and includes `--runner` only if the user explicitly supplied it. All paths are absolute. Plugins must ignore unknown fields. New fields can be added, but changes to existing fields require bumping `schema_version`. The context omits the merged result of the board and profile layers. Plugins can call `lunar profile show --json` if they need it.
- **Result** data goes in `result.json`, which the plugin writes. It contains `schema_version`, `plugin`, `plugin_version`, `build_id`, `status` (`passed` / `failed` / `skipped`), `summary`, `checks` (same format as the core boot checks, with `name`, `status` set to `pass` / `fail` / `skip`, `expected`, `actual`, and `note`), `metrics` (`name`, `value`, `unit`, and `better` set to `higher` / `lower` / `null`), `artifacts` (relative to the run directory; each must be a file or directory of it, reached without links, and not at or below `run.json`, `result.json`, `context.json` or `run.log`, which lunar keeps for itself), and `notes`. lunar verifies that it can parse the result, that `schema_version == 1`, and that `plugin` and `build_id` match the context. It also verifies that `passed` has no `fail` checks, `failed` has at least one `fail` check, and all `artifacts` exist. The run directory is writable inside the sandbox, so after the entry exits lunar treats what is in it as the plugin's: it reads `result.json` only when it is a regular file of at most 4 MiB (a link, a FIFO or a device is an invalid result and is never opened), checks artifacts without following a link (so the answer says nothing about paths outside the run directory), and writes `run.json` as a new file after removing whatever the plugin left at that name.
- **`run.json`** is written by lunar and contains `schema_version`, `plugin`, `plugin_version`, `build_id`, `from` (`project` for those of `[plugins] paths`, `vendor:<id>` for a locked vendor plugin), `permission`, `isolation` (how the entry point ran: `sandbox`, `network` or `host`, the permission whenever it ran, since a plugin that cannot be isolated does not run, except `host` for a plugin that `--no-sandbox` ran on the host; `null` when the entry point did not start in its sandbox), `sandbox_skipped` (`null`, except when `--no-sandbox` ran a `sandbox` or `network` plugin on the host: `{"requested": "<its permission>", "reason": "<why the probe failed>"}`), `set_id_cleared` (see above), `run_id`, `argv`, `args`, `started`, `seconds`, `timeout` (the seconds the entry point had), `timed_out` (whether lunar killed it at its timeout), `exit_code` (`null` if a signal killed the entry point, with a separate `signal` field), `result` (`valid` / `missing` / `invalid`), `error`, and `outcome` (lunar's exit code).
- **Exit codes** map as follows. An entry point exit code of 0 with a valid `passed` or `skipped` result maps to 0. An exit code of 3 with a valid `failed` result maps to 3. An exit code of 4 maps to 4 (the plugin rejected the arguments or context, the reason is in `run.log`, and no result is required). Other exit codes, termination by a signal, a timeout, a missing or invalid result, or a mismatch between the exit code and `status` map to 1.
- **Service command `lunar qemu run`**: Uses the same boot path as `verify qemu` in boot-only mode. It inserts the raw `--section` text after feature modules are loaded and before declared `runtime_checks` paths are read, with a newline on either side. Without a section the init script is identical. Each `--file` is copied under `/plugin/<destination>`; the default destination is its filename. Destinations must be relative, cannot contain `..`, and cannot repeat; executable permissions are preserved and parent directories are created. `--cmdline` extends the kernel command line. Each `--defer-module <file>` must name a feature module of the build: the boot check does not load it or expect its result, and the file stays at `/lib/modules/<file>` so that a section can load it at the point its test needs (for example after checking how a feature behaves while the module is absent); `qemu.json` lists them in `deferred_modules`. The timeout is `--timeout` plus `--extra-timeout`. A section containing any core marker prefix (`LUNAR-BOOT`, `LUNAR-SYSFS`, `LUNAR-EXISTS`, `LUNAR-RESULT`, `LUNAR-DONE`, `LUNAR-PROBE`, `LUNAR-BEGIN`, `LUNAR-MEM`, `LUNAR-REPLAY`, `LUNAR-INSMOD`) is rejected by substring matching to catch accidental conflicts. Plugins use their own prefixes. `--out` is required: the service writes `qemu.json` (the boot report plus `section`, `files`, `cmdline_extra` and `deferred_modules`) and `qemu.log` there, and never updates the build record or its `verify/qemu-boot.*` reports.
- **Edge cases**
  - `--json` includes `result` whenever `result.json` is valid, even if `outcome` is 1 (for example, when the exit code does not match `status`).
  - If the entry point exits with code 4, `error` in `run.json` is `null`. The reason is in `run.log`.
  - A `--file` destination that is an ancestor directory of another destination is rejected in the same way as a duplicate.
  - A `/` in `[entry] bin` is a configuration error. `[plugins] paths` accepts absolute paths.
  - `--file <source>=<destination>` splits at the first `=`. If the source path contains `=`, the destination must be explicit.
  - After a timeout, lunar waits up to 10 seconds for the killed processes to die and then up to 2 more for the entry point's exit status; an entry point that has still not died (stuck in an uninterruptible system call) leaves none, and `exit_code` and `signal` are both `null`.
  - In a sandbox, bubblewrap reports an entry point killed by signal N as exit code 128 + N, which an entry point can also exit with: `run.json` records that `exit_code` and a `null` `signal`, and lunar does not guess a signal. `signal` is set only when lunar sees the process it started (the entry point, or bubblewrap) die of one.
  - Inside the sandbox bubblewrap starts lunar itself, as a helper, rather than the entry point. The helper tells lunar through a pipe that it runs in the sandbox, marks the pipe close-on-exec and execs the entry point; if the exec fails, it sends the reason. Only bubblewrap and the helper hold that pipe, so the entry point's own output cannot change what lunar records. When bubblewrap cannot set up the sandbox (the helper never reports), or the entry point cannot be exec'd (for example, because of an invalid shebang), lunar exits with code 1 and writes `run.json` with `isolation` `null` and an `error` that says which (`bubblewrap could not set up the sandbox, so the entry did not run under … isolation`, with bubblewrap's `bwrap: ` message, or `the entry could not be started in the sandbox, …` with the reason). An entry point that prints a `bwrap: ` line and exits with 1 ran in its sandbox, and is recorded so. If a `host` entry point fails to start, lunar exits with code 1 and the run directory contains `context.json` but no `run.json` (known limitation).
- **Plugin `device-bench`**, the host-side tool for performance measurements on real devices, is in the official plugin vendor; its `README.md` defines its commands, the raw run directory, the database tables and the metrics.

## Profile keys

A plugin can register keys that a profile writes. lunar reads the `[unsafe]` table of a profile and every other top-level table that a plugin claims, and checks them against the plugins of the build: a key that no usable plugin registers is a `config.invalid` error that names the file and line, never ignored. So is a top-level table that lunar does not read and no plugin claims, also an empty one. A plugin registers keys in `[keys]` of its `plugin.toml`, one entry per key named `"<table>.<name>"`, and claims one top-level table of the profile with `table = "<table>"`:

```toml
name = "tuning"
schema = 1
table = "tuning"
version = "1.0.0"

[keys]
"tuning.level" = {
  default = "normal",
  description = "How hard the tuning works",
  since = "1.0.0",
  type = "enum",
  values = [
    "low",
    "normal",
    "high",
  ],
}
```

- A plugin registers keys of `[unsafe]` ([Unsafe keys](#unsafe-keys)) and of the one table it claims. `table` and each key's table and name are lower-case letters, digits and `_`, start with a letter and have at most 64 characters. The table needs at least one key. It cannot be a key of the profile that lunar reads itself: `cmdline`, `config`, `defconfig`, `device`, `exclude`, `extends`, `features`, `flavor`, `module_groups`, `modules`, `name`, `package`, `patches`, `plugins`, `release`, `source`, `stock`, `tag`, `targets`, `uname` and `unsafe`.
- A plugin without `[entry]` only registers keys. It runs nothing, so it needs no trust level: `lunar vendor lock` locks it with the permission `none`, which listings show as `none (registers keys only)`. Writing `permission = "none"` is refused, and so are `permission` and `timeout` without an `[entry]`. A plugin with neither an `[entry]` nor keys is refused, and `lunar plugin run` refuses a plugin without an entry.
- The fields of a key:

  | Field | Meaning |
  | --- | --- |
  | `type` | Required: `bool`, `int`, `uint` (from 0), `string` (one line), `enum` or `list` (of strings). |
  | `description` | Required: one line of text. |
  | `since` | Required: the plugin version that added the key, `N.N.N`, not newer than the plugin's `version` when that is `N.N.N` too. |
  | `default` | The value when no file writes the key: `false`, `0`, `""` or `[]` when left out. An `enum` must give one of its `values`. |
  | `values` | The values of an `enum`: required for it, each one line, none twice. |
  | `items` | The entries of a `list`: `string` (the default, one line), `name` (letters, digits, `_` and `-`, not starting with `-`), `module` (a module name, where `-` and `_` count as equal) or `feature` (a feature ID). A list holds no entry twice. |
  | `merge` | How the files of an `extends` chain combine the key: `replace` (the last file that writes it wins; the default) or `append` (a `list` only, and its default: the entries of every file in chain order, each once). |
  | `layers` | The files that may write the key, each once: `profile` (the default), and the board layers `soc` and `oem` ([Keys in board files](#keys-in-board-files)). `device` and `stock` are refused for now. A key of `[unsafe]` is written only in a profile. |
  | `selects` | Feature IDs that the build adds while the key's value differs from its default. Each is a feature of the vendor source. A key of plugin Y may not select a feature that names another plugin X (`plugin` in its manifest.toml, [Scope](#scope)); a feature that names no plugin stays selectable. |
  | `doc` | A file of the plugin directory that explains the key, a relative path without `.`, `..` or control characters. |
  | `suffix`, `effects`, `banner` | Only for keys of `[unsafe]`. |

- Where keys come from in this release: the project's own plugins (`[plugins] paths`) and the plugins that the vendors declare in `plugins` of their `vendor.toml` (the root vendor and its members of the vendor repository, and the vendors without features of `lunar.toml`). A vendor plugin's key `selects` name features of the vendor that declares it or of a vendor that one requires. A vendor plugin counts only when `lunar.lock` locks it as `vendor.toml` declares it (same commit, path and permission); otherwise its keys are unknown, and the error points at `lunar vendor lock`. With `--vendor-dir`, every declared plugin counts. A project plugin of the same name replaces a vendor plugin, keys included. A key of a vendor without features selects only features of the vendors that it requires without `optional`, and an unsafe key of it selects no feature. Board files write only the keys whose `layers` list their layer.
- Two plugins that register the same key or claim the same table are `plugin.key_conflict` (exit code 4), reported by `lunar plugin list`, `lunar plugin show`, by `lunar vendor lock` when the vendor declares a plugin that registers keys, and by every command that reads a profile that writes a plugin key; `lunar vendor check` and `lunar check --all` report the same lines as `E-VENDOR` problems.
- `lunar profile show --resolved` lists the keys that the profile writes under `keys`: `key`, `value`, `origins` (`file:line` of each file that writes it), `layers` (the layer of each file of `origins`: `soc`, `oem` or `profile`), `plugin` and `from`. A feature that a key selects shows the layer `key`, and `selected_by` says which key ([commands.md](../spec/commands.md)). `lunar plugin list --json` lists each plugin's `keys` and `table`, and `lunar plugin show` prints its `plugin.toml`.

### Keys in board files

A SoC file (`boards/soc/<vendor>/<codename>.toml`) and an OEM file (`boards/oem/<brand>/oem.toml`) may write a table that a plugin claims, at the top level, like a profile. A key that such a file writes must list the file's layer (`soc` or `oem`) in its `layers`; otherwise the build stops with `config.invalid` naming the file and line. The keys are checked with the profile's, in merge order: the SoC file of the profile's device, its OEM file, then the profile's `extends` chain, the base first. `merge` combines them in that order. The OS version, device and stock files cannot write tables of plugins, and no board file can write `[unsafe]` or a table that a profile reads itself (an unknown field there).

## Unsafe keys

An unsafe key is a key of the `[unsafe]` table. It turns on something that weakens a check of the kernel, so lunar, not the plugin, enforces what the build does about it. The plugin chooses the suffix, the effects, the banner and the features; the rest of the contract is fixed:

- The key is a `bool` that defaults to `false`, is written only in a profile and merges by `replace`.
- `suffix` is required: 1 to 16 characters of `a-z` and `0-9`, unique across all unsafe keys (a repeat is refused: `plugin.key_conflict` between plugins).
- `effects` is required: at least one of `module_versions_ignored` (module loads skip the CRC and vermagic checks) and `module_signatures_invalid` (the kernel treats every module signature as invalid), none twice. lunar's checks read the effects, never the key's name.
- `selects` names at least one feature.
- `banner` is optional: at most 3 lines of 1 to 60 printable ASCII characters, which the installer prints.
- `doc` is a file of the plugin directory. The build warning ends with its path.
- `since` is required, as for every key.

A feature that an unsafe key selects carries a marker in its `manifest.toml` ([Checking features (manifest.toml)](features.md#checking-features-manifesttoml)):

```toml
[unsafe]
effects = ["module_versions_ignored"]
key = "force_module_load"
```

Only the key that the marker names selects the feature. A profile, a board layer, another feature's `requires` or `corequires` naming it, or a plugin's plan hook selecting it, fails with `E-UNSAFE-DIRECT`. The key that selects a feature must carry its marker and declare at least the effects the marker lists. A vendor's plugin selects features of its own vendor and of the vendors its vendor requires; an unsafe key of a vendor's plugin selects only features of its own vendor. A key that selects a feature of a vendor of another repository with features (in either direction: a plugin of lunar's repository selecting one of acme's, or the other way round) is registered only as the plugin's row of `lunar.lock` records that vendor in `scope` ([Scope](#scope)).

While an unsafe key is on, which is when its value is `true`:

- The features it selects join the build last among the features, after the profile's features and the providers the build adds. Their patches still come before the profile's own `patches`.
- The per-build part of `uname -r` and the name of the package end with `-<suffix>` for each key, in the order of the key names ([Kernel version string (uname -r)](versions.md#kernel-version-string-uname--r)). A profile with `uname = { stock = ... }` cannot turn an unsafe key on: the stock string has no room for the suffix, and the build is refused.
- `build.json` records `unsafe` (the key names), `unsafe_effects` (the union of the effects) and `unsafe_keys` (for each key: `key`, `suffix`, `effects`, `banner`, `selects`, `plugin`, `from`, `commit` and `doc`), and adds a warning that ends with the path of the doc file. lunar prints the warning at the start and at the end of the build.
- The AnyKernel3 installer prints `WARNING: unsafe option <key> is enabled.` and then the key's banner lines ([Packaging](packaging.md)).
- Module groups that lunar builds are refused, because the IGNORE flags of `force_module_load` would bypass the embedded modules.
- `lunar verify` decides by the effects ([Validation](validation.md)). `lunar verify` and `lunar package` check these fields of `build.json` the same way and refuse one whose fields have another type, whose `unsafe_effects` holds an effect lunar does not know, is empty while keys are on, or is not the union of the effects of `unsafe_keys`, or that lists a key without its entry in `unsafe_keys` (as an older lunar wrote it).
- The final `.config` must have `CONFIG_MODULE_FORCE_LOAD=y` exactly when a key with the effect `module_versions_ignored` is on; otherwise the build fails with `E-UNSAFE-CONFIG`.

The vendor repository registers `force_module_load` this way, with the key-only plugin `plugins/force-module-load` and the feature `core/force_module_load` ([Force loading (unsafe key force_module_load)](kmi.md#force-loading-unsafe-key-force_module_load)).

## Build hooks

Protocol v2 lets a plugin take part in feature resolution. `plugin.toml` names the hooks its entry answers and the data directories its hooks read:

```toml
data = ["blocklists"]
hooks = ["plan", "configure"]
permission = "sandbox"
```

- `hooks`: any of `plan`, `configure`, `embed`, `scan`, `generate` and `inspect`, each once. A plugin with hooks has an `[entry]` and permission `sandbox` (the default); `network` and `host` are refused, since a hook never runs with network or on the host. A plugin of a vendor without features may have hooks and data, but not `embed` (see [Scope](#scope)).
- `embed` ([The embed stage](#the-embed-stage)) is for the plugins of a vendor with features only: a project plugin that lists it is `config.invalid`, since the project brings no kernel source, and a plugin of a vendor without features that lists it is `E-VENDOR` ("a vendor without features has no kernel features to embed into"). A vendor may declare several plugins with an `embed` hook: each selected builtin feature with `generated` entries is written by the embed plugin that it names. A project plugin of the same name shadows a vendor plugin, its embed hook included, which then never runs.
- `scan` ([The scan stage](#the-scan-stage)) is for the one plugin that the Rust runtime provider names, declared by the provider's vendor: a project plugin that lists it is `config.invalid`, and a vendor plugin that lists it without being that plugin is `E-PROV`. It needs `[gates]`.
- `generate` ([The generate stage](#the-generate-stage)) is for the same plugin as `scan`, which must list it too: a project plugin that lists `generate` is `config.invalid`, and a vendor plugin that lists it without being the Rust runtime's plugin is `E-PROV`. It has no gates, so `[gates]` has no `generate` key.
- `inspect` ([The inspect stage](#the-inspect-stage)) is for the same plugin again, which must list all three of `scan`, `generate` and `inspect`: a project plugin that lists `inspect` is `config.invalid` ("hooks lists inspect, which only a vendor's plugin may"), and a vendor plugin that lists it without being the Rust runtime's plugin is `E-PROV`. It needs `[gates] inspect` and `[inspect]`.
- `[gates]` lists, for the stages that have gates (`scan` and `inspect`), the gates the plugin answers. `scan = [ … ]` and `inspect = [ … ]` are lists of `{ id, codes, units }`: `id` matches `^[a-z][a-z0-9-]{0,31}$` and is unique in the list; `codes` are the codes of the findings the gate may report, each in the code table of lunar, of one class ([Classes and levels](../spec/errors.md#classes-and-levels)) within a gate, none twice, and never a code that lunar works out from facts itself (`E-BUDGET`, `W-BUDGET-SLACK` and the `*-ALLOW-*` codes), and may be empty for a gate that only reports facts. `units` is `"feature"` for a scan gate and `"built"` or `"image"` for an inspect gate. Every finding of an inspect gate stops the build, so its codes are error codes or the command codes `kmi.kcfi_mismatch` and `kmi.signature_mismatch`, never lint, warning or note codes; a scan gate takes no command code. `scan` must be in `hooks` for `[gates] scan` and `inspect` for `[gates] inspect` and the other way round, and a list is not empty. An unknown key of `[gates]` is `config.invalid`; a `[gates]` table that lists no stage is too.
- `[inspect]` names what lunar looks for in the objects and the image of a build, and the objects whose DWARF text the plugin reads ([The inspect stage](#the-inspect-stage)). It is there exactly when `hooks` lists `inspect`.
- `data`: names of data directories, each once: lower-case letters, digits, `_` and `-`, starting with a letter, at most 64 characters, never `include` or `allow`. Only a plugin with hooks may have them.
- `lunar plugin show` prints `hooks:` and `data:` lines, a `features:` line (the features that name the plugin that runs) and, for a project plugin that overrides a vendor's, an `overrides:` line for each (`plugin <name> of vendor <id> (<path>)`); its JSON has `features` and `overrides` (`vendor` and `path` of each); `lunar plugin list --json` and the `manifest` of `lunar plugin show --json` list `hooks`, `data` and `gates`.

### Scope

A vendor's plugin acts like a feature of its vendor (the vendor whose `vendor.toml` lists it, the root vendor or a member):

- It sees the features and data of its own vendor and of every vendor whose `requires` lists that vendor directly.
- It writes options only of features it sees.
- It selects downwards only: features of its own vendor or of a vendor it may depend on.
- This holds across repositories with features: a vendor of another repository that requires its vendor adds its features and data to what the plugin sees, and a vendor of another repository that its vendor requires adds its features to what it selects. The plugin acts on the vendors of another repository only as its row of `lunar.lock` records them (below).
- The project's plugins see and select every feature.

A feature binds a plugin with `plugin = "<name>"` in its manifest.toml ([features.md](features.md)): the plugin whose build hooks drive it, declared in `plugins` of the `vendor.toml` of the feature's own vendor. `E-PLUGIN-REF` reports a binding that cannot work (see the code in [errors.md](../spec/errors.md)); a profile or board layer that lists such a feature in `features` is `E-PLUGIN-DIRECT`, while `relations` may still name it. What the hooks may do then depends on the binding:

- A feature that names a plugin is selected (`plan` hook or a key), configured (`configure` hook) and, with `generated` entries, written (`embed` hook) only by that plugin: the plugin of that name that its vendor declares at that directory, or a project plugin of the same name, which overrides it. Any other plugin that selects or configures it fails with `plugin.hook_failed` (`it selects core/blocklist, which names plugin module-blocklist`).
- A feature that names no plugin is selected and configured only by the project's plugins and by plugins of vendors without features; a plugin of a vendor with features acts only on the features that name it (`it sets options of core/x, which names no plugin; a vendor's plugin selects and configures only features that name it`).
- A project plugin that overrides a vendor plugin named by a feature must itself be able to drive the feature (the hook and selection rules of `E-PLUGIN-REF`); lunar checks this when the plugins load, and `lunar plugin list` fails with `config.invalid` otherwise. The embed hook of a shadowed plugin does not run: a build that needs it fails with `build.embed_incomplete`.
- The index reads manifest.toml, build.toml and every plugin.toml once and uses that text throughout. When the build loads a plugin whose plugin.toml differs from the indexed bytes, or the staged manifest.toml or build.toml of a selected feature, or of an unselected feature whose headers the build installs, differs from the indexed text, it fails with `plugin.hook_failed` (the working tree changed while the command ran). A file removed before staging fails staging first, with an error that names it.

A vendor without features has no features or data of its own, so its plugins act on the vendors that require it:

- A vendor with features requires it with `{ id = "<id>", features = false }` (add `optional = true` for a vendor that may be missing; [vendor.md](../spec/vendor.md#vendors-without-features)). The plugin sees the features and data of every loaded vendor with features that lists it directly, and writes options of those features only. A missing optional vendor is not there, and neither are its plugins.
- Its hooks select features of the loaded vendors with features that it requires, with or without `optional`. The `selects` of its keys name only features of the vendors it requires without `optional`, and an unsafe key of it selects none.
- The vendors with features of every repository count, lunar's and the others alike: each of them is in the scope its row of `lunar.lock` records (below).
- Its hooks run only when at least one loaded vendor with features requires it. Otherwise they do not run, and `lunar plugin list` and `lunar plugin show` say so ("plugin <name> (vendor:<id>) acts on no vendor: no loaded vendor requires <id>; its hooks do not run").
- Two channels carry no vendor. The module `groups` in the context of a `plan` hook hold only the groups of the vendors the plugin sees (never those of a branch vendor), and a result with `expect` (`modules_not_loaded` or `not_loaded_log`) is refused with `plugin.hook_rejected` ("a plugin of a vendor without features cannot declare modules expected not to load"), since it would suppress the stock-module and boot-blocklist checks of any feature. `errors` can still fail a build and `record` still goes to `build.json`. A plugin of a vendor with features keeps both channels as they were.
- Its `data` directories are read at the root of each vendor with features that it sees, never at its own repository root. Every plugin's data directory is checked: one that holds a feature, a module group or a subsystem, or that lies in the directory of another vendor (a member's, say), is `E-VENDOR`, reported by `lunar vendor lock`, `lunar vendor check` and the build. A data directory at the root of a vendor of another repository is checked against that vendor's own repository, for the plugins of vendors with features too, once the repositories are composed (`lunar vendor lock`, and every command that reads the project's vendors).
- It has no `embed` hook.

A vendor plugin may act on a vendor of another repository, so the lock records the vendors it may act on. Each `plugin` row of `lunar.lock` gets a `scope` array of the IDs of the vendors with features, other than those of its own repository, that the plugin acts on: those it sees if it has hooks that run, and those whose features its hooks or keys may select. A vendor without features has no repository with features of its own, so every vendor with features it acts on counts. A plugin of lunar's repository counts the vendors of the other repositories with features (acme requires lunar: lunar's plugins see acme's root vendor, and their rows record `acme`), and a plugin of such a repository counts lunar's and the others'. The array is left out when it is empty: in a project with lunar's repository alone and no vendor without features no row has one. When `lunar vendor lock` would widen the scope of a plugin (a vendor starts to require it, it gains a hook or a key, its vendor requires another vendor with features, an optional vendor is no longer missing, or the plugin moves to another vendor), it lists the row with "now acts on <ids>" and asks for a confirmation at a terminal, refusing without one (`trust.unconfirmed`), whatever else changes in that row. A smaller scope is only noted ("no longer acts on <ids>"). The approval does not carry over to a plugin from another source, nor to a vendor that has moved to another repository or whose repository changed its URL since ([trust.md](../spec/trust.md#scope-of-a-plugin)). The lock is the approval record, as it is for the rest of `lunar.lock` ([trust.md](../spec/trust.md)). `lunar vendor check` and the `lock` section of `lunar check --all` compute each row's scope again from the locked commits and report a different one, wider or narrower, as `vendor.lock_mismatch`. A build and `lunar plugin list` or `show` compute it too, for a locked plugin and for one read in place from a `--vendor-dir` tree alike: a plugin that would act on a vendor that its row does not list is not available, with `plugin.not_locked` ("plugin <name> would act on vendor <id>, which lunar.lock does not record for it; run `lunar vendor lock` to confirm"), while a smaller scope is fine there. Only the row of its name from its own entry at its entry's URL counts, and each vendor it acts on must belong now to the repository it belonged to at the commits of `lunar.lock`; otherwise it is not available either. Its hooks do not run and its keys are not registered, so a profile that writes one of its keys fails with `config.invalid`, with that text in the note of the message.

### Data directories

For each name of `data`, a hook reads `<name>/` at the root of each vendor of the plugin's scope (`<member dir>/<name>/` for a member), from the indexed vendor source: the commit of lunar.lock, or the `--vendor-dir` tree. The index treats these directories like `skip` ([vendor.md](../spec/vendor.md#directories-the-index-skips)): a data directory that is or holds a feature is `E-VENDOR`.

- Only `*.toml` files directly in the directory are read; subdirectories and other files are left out, and so are links. A data directory that is a link, or that is reached through one below the vendor root, gives no files, in a `--vendor-dir` tree as at a commit. In a `--vendor-dir` tree, a file in the directory whose name is not UTF-8 or that is a link is `E-VENDOR`: lunar neither renames nor follows what it reads. A commit's listing leaves links out.
- Each file is parsed as TOML and handed to the hook as JSON in `data`, with its vendor, the data directory name and its path from the vendor root, in vendor order and then by path.
- A file that does not parse is `config.invalid` with its file and line.
- One hook call reads at most 256 files, none over 1 MiB, at most 4 MiB in all; more is `config.invalid`.

### Protocol v2

A hook runs the plugin's entry once per stage in bubblewrap without network: the plugin directory read-only at `/lunar/plugin` (its top-level `target` and `.git` directories hidden), a fresh run directory at `/lunar/run` (the working directory and the only writable place, removed afterwards; on the host it and its parent below `$LUNAR_HOME/tmp` have mode 0700), the system directories read-only, and nothing else of the host. An entry program from outside the plugin directory and `/usr` (a built Rust plugin) is shown read-only at `/lunar/entry/<file>`. The environment holds only `PATH`, `LANG`, `LUNAR_PLUGIN_OUT` (the run directory) and `LUNAR_PLUGIN_CONTEXT` (`/lunar/run/context.json`).

- The context goes to the entry's stdin and to `context.json`. The entry writes `result.json` into the run directory and exits 0; any other exit is a failed hook.
- The timeout is 60 s unless plugin.toml sets `timeout`. On a timeout lunar kills the entry and every process it started.
- Hooks run in plugin name order. lunar remembers a result within one command: the same plugin (name, origin and the content of its directory) with the same context bytes is not run again. Nothing is cached on disk.
- A hook plugin that cannot run is an error for every profile that runs its stage: no working bubblewrap (`plugin.sandbox_unavailable`), a Rust plugin whose dependencies `lunar plugin fetch` has not fetched (`plugin.not_fetched`), or a vendor plugin that lunar.lock does not lock as declared (`plugin.not_locked`; the lock row of a plugin with hooks also holds its `hooks`, `gates` and, for the Rust runtime's plugin, `[inspect]`, and a `plugin.toml` at the locked commit that differs from them is not locked as declared: "lunar.lock locks it with hooks […] and gates {…}, but its plugin.toml at the locked commit declares …; run `lunar vendor lock` and review the change"). A vendor working tree (`--vendor-dir`) is not locked, and its plugin has no lock row to compare: the gates are those of its `plugin.toml`, and a Rust plugin whose dependencies are not fetched asks for `lunar plugin fetch --vendor-dir <vendor working tree>`. There a declared plugin whose directory or `plugin.toml` is reached through a link or is a special file stops the profile keys and every hook stage, and a hook plugin whose permission is above the `plugins` level that `trust.toml` gives the vendor's repository does not run; both are `plugin.not_locked` too, with `lunar trust add <url> --plugins <level>` in the hint.

The context (`schema_version` 2):

```json
{"schema_version": 2, "stage": "plan",
 "plugin": {"name": "module-blocklist", "version": "1.0.0", "dir": "/lunar/plugin", "vendor": "lunar"},
 "run": {"dir": "/lunar/run"},
 "build": {"profile": "gki-android16-6.12", "branch": "android16-6.12", "device": null, "sets": []},
 "keys": {"modules.block": {"value": ["rdbg"], "origins": ["profiles/x.toml:14"]}},
 "features": [{"id": "sched/walt", "vendor": "lunar", "mode": "builtin", "replaces_modules": ["sched_walt"]}],
 "data": [{"vendor": "lunar", "dir": "blocklists", "file": "blocklists/qcom-debug.toml", "value": {"modules": ["rdbg"]}}]}
```

- `plugin.vendor`: the vendor that brings the plugin; `null` for the project's own.
- `build.sets`: the stock module sets of the profile's device, in the device's order.
- `groups` (`plan` only): the selected module groups that lunar builds, each `{"id": …, "vendor": …}`. A plugin gets the groups of its own repository with features and of the source repository vendors, and a group of another repository with features only when it sees the group's vendor ([Scope](#scope)); a plugin of a vendor without features gets only those of the vendors it sees.
- `keys`: every key the plugin registers, with the merged value (the default when no file writes it) and the `file:line` of each file that writes it.
- `targets`: the sorted IDs of the features in the vendor source that name this plugin (the plugin that runs, a project override included) and are in its scope. Given at `plan`, `configure` and `embed`; a plugin that does not know the field ignores it.
- `features`: the features of the plugin's scope. At `plan`, those the profile, the board layers and the keys name; at `configure`, the planned ones, each with `options`: its declared options by name, each with its `type` (`bool`, `tristate`, `string`, `int`, `hex` or `enum`).
- `requires`: the judged entries of the plugin's `requires` ([Requires](#requires)), left out when it has none.
- `data`: the files of the data directories ([Data directories](#data-directories)).

The result:

```json
{"schema_version": 2,
 "select": ["core/blocklist"],
 "options": {"core/blocklist": {"names": "a,b"}},
 "expect": {"modules_not_loaded": [{"name": "rdbg", "origin": "list:qcom-debug"}],
            "not_loaded_log": "lunar: module {name} is blocked by the kernel blocklist"},
 "record": {},
 "warnings": [],
 "errors": []}
```

- `plan` may answer only `select`, `warnings` and `errors`; `configure` only `options`, `expect`, `record`, `warnings` and `errors`; `embed` only `embed`, `record`, `warnings` and `errors`. A field of another stage, or a field lunar does not know, fails the hook.
- `select`: feature IDs that exist in the vendor source, that the plugin may select (downwards), not marked `[unsafe]`, and of a vendor that serves the build's branch (`vendor.branch_unsupported` otherwise).
- `options`: values of declared options of planned features of the plugin's scope; each value fits its type (`bool`: true or false, `tristate`: `"y"`, `"m"` or `"n"`, `int`: an integer, `hex`: `"0x…"`, `string` and `enum`: a string without a control character, `$`, `#`, `"` or `\`, which module form would pass on to make).
- `expect`: modules the build expects not to load, each a module name with its origin, and the kernel log line with exactly one `{name}`, at most 200 characters, which says only that the plugin's own names were not loaded.
- `record`: what the build records for the plugin, at most 64 KiB as JSON.
- Limits: `result.json` at most 1 MiB; warnings, errors and origins at most 4 KiB each, without control characters.
- `errors` stops the build with `plugin.hook_rejected`, each line prefixed `plugin <name> (<from>): `. A crash, a timeout, a missing result or one that breaks these rules is `plugin.hook_failed`.

### The embed stage

An `embed` hook writes the `generated` files ([features.md](features.md)) of the selected builtin features that name it (`plugin` in their manifest.toml); lunar writes the binary blobs. Feature resolution never runs it: `build --plan`, `check --all`, `profile show`, `explain` and `lunar device gaps` do not. The run is the same sandbox as for the other stages, with a fresh run directory for every call and no remembered results.

The context adds to the fields above:

```json
{"schema_version": 2, "stage": "embed", "round": 2,
 "build": {"profile": "p", "branch": "android14-6.1", "device": "aurora", "sets": ["aurora-OS3.0.305.0.WNACNXM"]},
 "features": [{"id": "core/module_swap", "vendor": "lunar", "mode": "builtin",
               "generated": ["blobs/", "generated_blobs.S", "generated_table.h"], "blobs": "blobs/"}],
 "groups": [{"id": "groups/demo/wifi", "name": "wifi", "vendor": "qcom", "members": ["net0"], "providers": ["hwid"]}],
 "modules": [{"name": "net0", "group": "groups/demo/wifi", "raw_sha256": "…", "sha256": "…", "size": 1, "zst_sha256": "…", "zst_size": 1}],
 "facts": "facts.json"}
```

- `round`: 1 for the placeholders before the first kernel build pass, 2 for the files of the second pass.
- `features`: exactly the selected targets assigned to the plugin (the selected builtin features with `generated` entries that name it), each with its `generated` entries and its blob directory (`blobs`), if it has one, in both rounds.
- `groups`, `modules`, `facts`: only for the embed plugin that the consumer (the feature with the blob directory) names. Round 1 gives the groups without `members` and `providers`, and no `modules` or `facts`. Every group lies in that plugin's scope as for `plan`: a group of another repository with features whose vendor it does not see stops the build before the plugin runs ("module group <id> of vendor <v> is outside the scope of embed plugin <name>, which gets the modules of every module group of the build", `config.invalid`).

The result answers `embed`, one entry per feature:

```json
{"schema_version": 2,
 "embed": [{"feature": "core/module_swap", "files": ["generated_blobs.S", "generated_table.h"], "blobs": ["net0"]}],
 "record": {}, "warnings": [], "errors": []}
```

- `files`: `generated` entries of the feature, each written by the plugin at `files/<feature id>/<path>` in the run directory.
- `blobs`: modules of the context's `modules`, whose blobs lunar writes into the feature's blob directory.

How lunar runs a round:

- It runs the embed plugin that each selected builtin feature with `generated` entries names, and no other. A named plugin that is absent or shadowed by a project plugin fails the resolution with `build.embed_incomplete`; `build --plan` checks the same. The run directory holds `context.json` and, for the plugin that gets the modules in round 2, the `facts.json` lunar wrote; nothing else.
- The plugin may leave `log.json` (JSON, at most 8 MiB) in its run directory. lunar copies it to the build's log directory as `<plugin>.embed-<round>.json`, also when the hook fails or is rejected, and keeps the sha256 of the copy for the build record.
- lunar reads each file once, as `files/<feature id>/<path>` below the run directory without following a link (not at `files`, not at a part of the feature ID, not at the file), and checks every result of the round before it writes anything. A result fails the hook (`plugin.hook_failed`) when an entry names a feature that is not one of the selected builtin features with `generated` entries that name the plugin, or names one twice; when a file is not a `generated` file of the feature, is missing, is not UTF-8, holds a NUL or is over 1 MiB (4 MiB per feature); when it asks for a blob in round 1, into a feature without a blob directory, or of a module its context does not list; or when it answers `record` in round 1. `errors` is `plugin.hook_rejected`.
- The text lint (a lint, not a wall: a vendor's plugin is trusted like its kernel sources): every `.incbin` is in a generated `.S` source bound to the blob directory ([features.md](features.md)) and names exactly `__stringify(<M>/<module>.ko.zst)` with that macro and a module the entry asks for; each module it asks for is included exactly once; no `#include`, `.include` or `.incbin` path has `..` or starts with `/`.
- Across the results (`build.embed_incomplete`): each `generated` file of each target is written by exactly one result, and in round 2 each module lunar signed is asked for exactly once. An entry that is, lies inside or holds a file staging wrote into the feature is `build.embed_incomplete` too.
- Before it writes anything, lunar checks every destination of every feature of the round (`build.embed_incomplete` again; each line names the path, the reason, the feature and its embed plugin): `lunar/` and each part of the feature ID, which staging made, are still there and are directories, not links (a missing one is `build.embed_incomplete` too); each directory that is there on the way to a generated file or the blob directory is a directory and not a link (one missing below the feature's directory is no problem: lunar makes it when it writes); what it wrote in the previous round can be removed (its directories hold nothing else, names compared byte for byte, and nothing changed kind: a file it wrote is still a regular file, not a link, FIFO, socket or directory, and a directory it made is still a directory); nothing, a link included, is where a generated file goes; and a blob directory that lunar did not make holds nothing but the blobs lunar wrote into it in the previous round, not even a directory. So after `build.embed_incomplete` the staged tree is as it was, and what stands in the way is left as it is. An I/O error while lunar checks (a directory it may not read, for example) is a plain error that names the path, the feature and its embed plugin; nothing of the round is written then either.
- Then lunar writes each feature from a descriptor of the staged kernel tree, through `lunar/` and each part of the feature ID, never following a link: it removes what it wrote there in the previous round (and nothing else), creates each file where nothing is, creates the blob directory (empty in round 1) and writes `<module>.ko.zst` from the modules it signed. It writes the bytes it checked; the run directory is gone by then. A failure while it writes (an I/O error, or a tree changed after the check) is a plain error, and what the round wrote before it stays.

- Limits: the hook runs for 60 seconds unless `timeout` in `plugin.toml` says otherwise; the result is at most 1 MiB and the `record` (round 2 only) at most 64 KiB; a file is at most 1 MiB, the files of one feature 4 MiB, and `log.json` 8 MiB. A module name in `modules` has 1 to 55 letters, digits or `_` and is neither `linux` nor `unix`.

#### facts.json

In round 2 lunar writes `facts.json` into the run directory of the embed plugin that gets the modules. It holds what lunar parsed, so the plugin never reads a binary or a host path. The same inputs give the same bytes.

```json
{"schema_version": 1,
 "kernel": {"exports": [["sym", "0x1234abcd"]], "builtin": ["a"],
            "built": [{"file": "foo-bar.ko", "name": "foo_bar", "exports": [["sym", null]]}],
            "not_loaded": ["b"]},
 "groups": [{"id": "groups/demo/wifi", "name": "wifi",
             "members": [{"file": "net0.ko", "module": {"parse": {"ok": {"name": "net0", "vermagic": "…", "undefined": [], "exports": [], "imports": [], "modinfo": [], "signed": false}}, "this_module": {"ok": "net0"}}}],
             "crcs": {"hwid": [["sym", "0x…"]]}, "complete": ["hwid"], "msm": [["sym", "0x…"]]}],
 "sets": [{"name": "aurora-OS3.0.305.0.WNACNXM",
           "files": {"vendor_dlkm/net0.ko": {"sha256": "…", "trailer": "ok", "module": {"parse": {"error": "…"}, "this_module": {"error": "…"}}}},
           "read": [{"name": "net0", "file": "vendor_dlkm/net0.ko"}],
           "stock": [{"key": "net0", "file": "vendor_dlkm/net0.ko"}],
           "scope": {"net0": ["qcom_hwid"]}}]}
```

- `kernel`: `exports` are the rows of `vmlinux.symvers` that belong to vmlinux, with the CRC normalized; `builtin` the names in `modules.builtin` (none when the file is missing); `built` the modules of module-mode features of this build, in build order, each with its file name, its normalized name and its exports (a missing CRC is `null`); `not_loaded` the names of `expect.modules_not_loaded`.
- `groups`: one entry per module group that lunar built, with `members` as the group build made them (the raw module, before stripping and signing). A module is `{"parse", "this_module"}`; both are `{"ok": …}` or `{"error": "<text>"}`, independently, because a malformed module can fail one and not the other. `parse.ok` has `name` (the modinfo name, else the file name), `vermagic`, `undefined`, `exports`, `imports` (the symbols with their CRCs), `modinfo` and `signed`. `crcs` are the CRCs that lunar computed from source for the stock providers of the group, by provider name (`complete` lists the providers whose table must cover every stock export), and `msm` is the `Module.symvers` of the vendor's kernel tree.
- `sets`: one entry per module set of `build.sets`, in order. `files` is keyed by the label `<partition>/<file>`, which is also what error texts use instead of a host path: `sha256` is the image with its signature cut off, `trailer` is `"ok"`, `"none"` or `{"bad": "<reason>"}`. `read` is the view of the module set that `lunar verify static` loads (the modules of the partitions that `meta.toml` lists, with the modinfo name), `stock` the images found by a scan of `vendor_boot`, `vendor_dlkm` and `system_dlkm` for each member name, and `scope` the stock modules that provide symbols to each member name.

### The scan stage

The source checks of the features that use the lunar crates (the unsafe budgets and source rules, the kernel imports, the macro style, the order of Rust items and the `lunar_` prefix) are not in lunar. A vendor plugin, `lunar-rust` of the lunar vendor, answers them in the `scan` stage: it reads copies of the sources in the sandbox and reports facts and findings. lunar keeps every judgment: the code and level of every finding, the `allow` entries, the budgets (`E-BUDGET`, `W-BUDGET-SLACK`) and the exemption entries ([allow.md](../spec/allow.md)), so what a check prints is the same whoever reads the sources. The same answer holds the source facts that lunar derives the definitions of the features in scope from ([Source facts](#source-facts)), so the stage runs in every command that reads the vendor index of a vendor with a Rust runtime: builds and their plans, `lunar profile show --resolved`, `lunar explain`, `lunar check --all` (its `vendor` section), `lunar vendor check`, `lunar vendor bless`, and the `lunar allow` commands that tell whether a `macro-style` or `lunar-kernel-api` entry is still in use.

Which plugin: the feature that `[provides] rust_runtime` ([features.md](features.md#checking-features-manifesttoml)) names it in `plugin`. It must be a plugin that the provider's vendor declares, with `scan`, `generate` and `inspect` in `hooks`, its gates in `[gates]` and an `[inspect]` table; any other vendor plugin that lists `scan`, `generate` or `inspect` is `E-PROV`, as is a plugin of that name whose `hooks` lack `generate` or `inspect`, as is a provider whose vendor declares no such plugin, and a project plugin with the name of the runtime's plugin never stands in for it (`lunar vendor lock` refuses to lock, and a build refuses to run, with `config.invalid`).

Scope: the features of the provider's vendor and of the vendors that require it directly ([Scope](#scope)), each one a unit, in whichever repository with features they lie. The plugin reads one tree all the same: lunar copies each unit from its own repository (in a build, the directory that repository is staged in) into the one input it hands the plugin, and refuses features of two repositories where one lies in the other (`vendor.not_supported`). The provider must be a feature of lunar's repository: a Rust runtime that another repository with features provides is `vendor.not_supported`. A feature with Rust sources in any other vendor is `E-VENDOR` ("`<id>` has Rust sources, but vendor `<v>` does not require `<provider's vendor>` directly; a vendor that uses the lunar crate requires the provider's vendor directly"); it is not handed to the plugin. Without a provider the same feature is `E-PROV`.

What the plugin gets: lunar copies each unit's `.rs`, `.c` and `.h` files below `/lunar/in` (read-only; the other files of the feature are listed by name only) and writes `context.json` (`schema_version` 2, `stage` `scan`) to the run directory and to stdin:

```json
{"schema_version": 2, "stage": "scan",
 "plugin": {"name": "lunar-rust", "version": "1.0.0", "dir": "/lunar/plugin", "vendor": "lunar"},
 "run": {"dir": "/lunar/run"},
 "view": "full",
 "runtime": {"feature": "rust/lunar", "crates": ["lunar", "lunar_core"]},
 "gates": ["macro-style", "unsafe", "kernel-imports", "rust-order", "lunar-prefix"],
 "units": [{"id": "core/x", "vendor": "lunar", "dir": "src/core/x", "real": "/path/core/x", "files": ["build.toml", "ffi/mod.rs", "main.rs"], "unread": [], "boundaries": {"dirs": ["ffi"], "bindgen": null},
            "rust_roots": [{"path": "main.rs", "glue": true}], "bindgen_types": [], "kernel_types": ["task_struct"]}]}
```

- `view`: `full` for the vendor tree that a command reads (every feature in scope, for the checks and for the definitions), `staged` for the staged vendor view of a plan or a build, the bytes that it compiles, of the selected features.
- `gates`: the gates of the plugin's lock row (of its `plugin.toml` in a working tree), in order. `units[].boundaries` are the FFI boundaries of the feature that lunar works out (`null` when it cannot); exemption entries are never part of the context.
- `units[].rust_roots`: the Rust roots of the feature's objects (each `.rs` source of an object and its parts, in object order, each once), `glue` for the Rust leaf of an object with `glue = true`. `bindgen_types`: the struct tags that `[rust.bindgen]` generates, the kernel types of the golden and the types of the feature's own headers. `kernel_types`: the kernel types that the golden `abi/kernel-types.txt` lists, with or without `[rust.bindgen]`. lunar works them out from the unit's `build.toml` and golden, which it reads once, while it copies the sources and by the same rules; they are not copied for the plugin, and one that is a link, a special file or has more than one hard link keeps the feature from the plugin as a source would.
- The entry answers `result.json`: for each unit, one entry per gate (`findings`, each with a `code` of the gate's `codes`, a `file` of the unit and a `line` from 1, or a `failure` with a `kind` and the chain of causes) and all 24 kinds of fact, each complete or unreadable with why: the seven that the gates read (`unsafe_sites`, `macro_style`, `raw_sites`, `kernel_paths`, `public_kernel_paths`, `unstable_paths` and `core_ffi_paths`) and the 17 source facts ([Source facts](#source-facts)). The types are in `crates/plugin-api/src/scan.rs` and `crates/plugin-api/src/facts.rs`, which a vendor plugin copies verbatim.
- Exit 0 means the result is there; exit 4 means the plugin cannot read the context (another `schema_version`); anything else fails the hook. The timeout is 600 s unless `timeout` in `plugin.toml` says otherwise, and `result.json` is at most 16 MiB. lunar remembers a result within one command by the plugin's content, the context and the digest of the copied input.

#### Source facts

The source facts say what the sources write about lunar's Rust conventions; lunar judges and derives everything from them, and reads none of these sources itself:

| Fact | What the plugin reports |
|---|---|
| `native_exports` | the `#[lunar::export]` items of every `.rs` file and each entry of its `lunar::export_var!` blocks (`vars`: the `line` of the entry's name and the entry, written only when the file has one; the entry gives `symbol`, the Rust type `rust`, the C storage type `c`, `gpl`, `namespace`, the `crc_pin` as `pin`, and `default` as a C initializer or `null`), and for each Rust root the names it defines and the native exports derived in it |
| `header_refs` | the `lunar::export_headers!` lists of every `.rs` file |
| `c_data_sites` | the `LUNAR_RUST_EXPORT_VAR*` definitions of every `.c` file |
| `imports` | the `lunar::import!` blocks and bare `extern` blocks of every `.rs` file |
| `provider_index` | what every `.rs` file defines for the features that import from the unit |
| `bindgen_uses` | what the Rust sources take from the bindgen output |
| `kernel_type_roots` | the kernel type names that the Rust sources use |
| `modules` | the module macros (`lunar::module!` and the driver macros built on it) |
| `params` | the `lunar::params!` declarations |
| `crates` | the files that each Rust root reaches, the root first |
| `glue` | the glue macros of each glue root |
| `hook_sites` | the vendor hook registrations of the `.rs`, `.c` and `.h` files, the C bridges included |
| `abi` | the ABI surface nodes that the Rust sources declare, and the ABI patterns of the `.rs` files |
| `path_attrs` | the `#[path]` attributes |
| `trace_decls` | the trace systems that the `.rs` files declare (`lunar::trace_system!`) |
| `facade_uses` | the paths into the runtime's crates that the `.rs` files name, with the `cfg` that gates each use and what gates each file from the Rust roots |
| `facade_table` | what each crate root of the runtime (`src/lib.rs` for `lunar`, `core/lib.rs` for `lunar_core`) exposes under a `cfg`; empty for every unit but the runtime provider |

They feed feature resolution and the checks as lunar's own readers did: `relations.requires` (imports, and the ungated uses of a runtime facade, [features.md](features.md#derived-and-default-values)), the objects and module names, `[params]`, the native exports and export goldens, the glue, the bindgen `vars` and `functions`, the kernel types, the ABI surface, the restricted hook accounting and the generated trace headers. A build takes them from the `staged` scan, every other command from the `full` scan. The values are the text that the plugin read, a control character included; only messages and failure chains are held to the control character rule below. A source fact that breaks its listing rule (a file that is not one of the copied files, a line 0, a Rust root that is not the first file it reaches, a trace system whose name is not an identifier or whose header is not a relative path) is unread. A feature with an unread source fact, or one that lunar did not hand over, is one `E-RUST` problem in a check, whose other features are checked as usual; a build that needs the fact fails with why ("cannot read the <kind> facts of the sources: …").

Inputs are copied, never followed. lunar opens the vendor root once (a link there is the user's choice) and every file and directory below it without following links. What reaches the plugin are the files with one of the copied extensions (`.rs`, `.c`, `.h`); every other file is listed in `files` by name, a special file or a file with more than one hard link included, and the plugin never sees its contents. lunar itself opens two of those files of each feature while it copies, for the scan context, and hands neither to the plugin: `build.toml` (the Rust roots and bindgen types) and `abi/kernel-types.txt` (the kernel types). It reads them under the rules of the copied files and never opens them again. Every other file outside the copied extensions is never opened. A symbolic link anywhere in a feature, a special file (FIFO, socket, device) or a file with more than one hard link that has a copied extension or is one of those two files, a name that is not UTF-8 or has a control character, and a copied file or one of those two files over 16 MiB is an error, not skipped: lunar does not hand the feature to the plugin, and the `unsafe` check reports it as `E-RUST` with the path; the other gates do not run on it, and its exemption entries are not judged on facts that lunar does not have (no `W-BUDGET-SLACK` or `W-ALLOW-UNUSED` for them). A symbolic link is reported in the words of the unsafe source scan ("unsafe source scan does not support symlinks: …"), anything else with "…; lunar copies only regular files with one link into the plugin sandbox". Copied files and those two files of every feature over 256 MiB in all fail the whole scan, not one feature. Any name of a feature that lunar cannot look at, list or read while it copies (a directory, a `.rs`, `.c` or `.h` file inside `patches/` or not, or a name whose kind it could not tell) leaves every source fact of the feature unread, with the error of the first such path in lunar's path order ("cannot read <path>: …"); such an error in a directory above a nested feature leaves the nested feature's facts unread too. This holds whatever the plugin answers for the feature, and it comes before "lunar did not hand <ID> to the plugin". A feature whose directory holds, is or lies in the `allow/` directory of a vendor root (its exemption entries) is `config.invalid` before anything is copied.

What lunar reconciles before it uses an answer, each failure being `plugin.hook_failed` ([errors.md](../spec/errors.md)): another `schema_version` or an unknown field; a unit missing, extra or twice, including a unit that lunar did not hand over; a gate missing, twice or not in the lock row; a finding with a code outside its gate's `codes` (a finding with a control character in its code, file or message is the gate's malformed answer below, not this, even when its code is outside the `codes`; each finding counts on its own, so a clean finding with a code outside the `codes` fails the hook even when another finding of the gate has a control character); findings together with a failure of one gate; an empty failure chain; a string over 64 KiB, or one with a control character other than a tab outside a finding and outside the values of the source facts; a crash, a timeout, a result over the limit. A finding for a file the unit does not have, at line 0, or with a control character in its code, file or message (a source can put one in a message) makes that gate's answer for the unit malformed, and the other gates are judged as usual; the diagnostic shows the character escaped; a kind of fact left out makes the unit's whole answer malformed, whether a judgment reads that kind or not (every kind is due for every unit): one `E-RUST` problem for the feature in `lunar check --all`, an error of a build or of `lunar vendor bless`, and in `lunar allow list` and the allow section of `lunar check --all` an `E-RUST` problem for each of the feature's `macro-style` and `lunar-kernel-api` entries, which are not judged (never `W-ALLOW-UNUSED`), or one `E-RUST` problem for the feature itself when it has no such entry (their scan asks for every feature), the other features being judged as usual; a fact that does not match the copied sources (files that are not exactly the copied `.rs` files, a line 0) makes every judgment that uses it malformed. The `W-CORE-FFI` findings of `kernel-imports` must be one per source that names a C type of `core::ffi`, at its first site and with that code, else the gate is malformed; lunar reports them as `W-CORE-FFI` whatever the gate's `codes` say. Problems come in lunar's path order, whatever order the plugin lists the files in. A malformed answer fails the check with a message in lunar's words, never a silent pass.

The plugin runs only when lunar may rely on it, before anything is copied: the host can sandbox (a scan has no `--no-sandbox`; without bubblewrap it is `plugin.sandbox_unavailable`); a Rust plugin is built offline from its fetched dependencies, so they must be fetched even when its binary is already built (`plugin.not_fetched`; for a vendor working tree `lunar plugin fetch --vendor-dir <vendor working tree>`); and in a locked build `lunar.lock` locks the plugin as declared, `hooks`, `gates` and `inspect` included. lunar takes the content key of the plugin directory once, there: the memo and the build record (`revision` of a working tree) use it. Each scan checks again, before it copies anything or looks in the memo, that the dependencies are still fetched (`plugin.not_fetched`) and that the directory has not changed; a plugin whose directory changed is not run (`plugin.hook_failed`). Before a scan returns, whether the plugin ran or the memo answered, lunar takes the key once more: a directory that changed while the input was copied or the plugin ran fails the scan (`plugin.hook_failed`), and an answer of the plugin is then neither remembered nor recorded. `lunar vendor lock` writes `hooks` and `gates` to the plugin's row of every vendor plugin that has hooks, and `[inspect]` as `inspect` to the row of one that has the table (cut to a few gates and markers here):

```toml
plugin = [
  {
    name = "lunar-rust",
    commit = "66326cd772eb5a3a528536988c4398912a7de177",
    from = "vendor:lunar",
    hooks = [
      "scan",
      "generate",
      "inspect",
    ],
    path = "plugins/lunar-rust",
    permission = "sandbox",

    gates = {
      scan = [
        {
          codes = [],
          id = "macro-style",
          units = "feature",
        },

        {
          codes = [
            "E-RUST",
          ],
          id = "unsafe",
          units = "feature",
        },
      ],

      inspect = [
        {
          codes = [
            "kmi.kcfi_mismatch",
          ],
          id = "hooks",
          units = "built",
        },

        {
          codes = [],
          id = "legacy-list",
          units = "image",
        },

        {
          codes = [],
          id = "export-records",
          units = "built",
        },
      ],
    },

    inspect = {
      dwarf = {
        symbols = [
          "lunar_rust_vh_",
        ],
      },

      markers = {
        objects = {
          sections = [
            ".rodata..lunar_kcfi",
          ],
          symbols = [
            "lunar_rust_vh_",
          ],
        },

        image = {
          symbols = [
            "lunar_rust_vh_",
          ],
        },
      },
    },
  },
]
```

A plugin whose `plugin.toml` at the locked commit differs from its row in `hooks`, `gates` or `inspect` is `plugin.not_locked`; run `lunar vendor lock` and review the change. A locked run looks for the markers of the row, never those of a working tree. A working tree (`--vendor-dir`) has no row: its gates are those of its `plugin.toml`, and its plugin runs only up to the `plugins` level that `trust.toml` gives the vendor's repository ([trust.md](../spec/trust.md)).

The build record: every build from a vendor writes its scan under `plugins.<plugin>.scan` in `build.json`, where `<plugin>` is the Rust runtime's plugin. A build that stages no vendor (an empty profile, or plan hooks that select nothing) writes none, even though it read the vendor index:

```json
{"schema_version": 1, "runtime": "rust/lunar", "from": "vendor:lunar", "origin": "locked", "revision": "<commit>",
 "gates": ["macro-style", "unsafe", "kernel-imports", "rust-order", "lunar-prefix"],
 "units": ["core/x"], "outside": ["drivers/y"], "covered": 5, "inputs": "<sha256>",
 "findings": {"W-RUST-ORDER": 0}}
```

- `runtime` is the feature that provides the Rust runtime in the build's vendor, whether or not the build planned it. `units` are the planned features that the plugin scanned and `outside` the planned features outside the scope; they do not overlap and together make the planned features. `covered` is the number of units times the number of gates. `inputs` is the digest of the copied input; `findings` counts the plugin's findings by code, each code of its gates once. A build without a feature in scope has `units` empty and no `from`, `origin`, `revision` or `inputs`.
- A vendor without a Rust runtime provider has no plugin to record under, so lunar writes `plugins.lunar.scan` with `runtime` null and every planned feature in `outside`:

  ```json
  {"schema_version": 1, "runtime": null, "gates": [], "units": [], "outside": ["drivers/y"],
   "covered": 0, "findings": {}}
  ```
- `origin` is `locked` (`revision` is the locked vendor commit) or `working-tree` (`revision` is the content key of the plugin directory).
- `lunar verify` and `lunar package` refuse these builds (the vendor record is the `lunar` row of `vendors` in `build.json`):
  - a build with a vendor record but no scan record;
  - a build whose `features` is not a list of objects that each have a `name`, or names a feature twice, whatever its vendor (lunar writes every planned feature once with its name, so unreadable features never pass for none, and one scan unit never covers two modes of one feature);
  - a build without a vendor record that planned features, selected a Rust runtime provider (`capabilities.rust_runtime` in `build.json`) or has a scan record. lunar plans features only from a vendor, so only a build without features has neither;
  - a vendor record that is neither locked (a commit, `dirty` false, no `path` or `head`) nor a working tree (no commit, `dirty` true, a `path`);
  - a record whose `origin` does not agree with the vendor record of the build;
  - a record that leaves the runtime provider out of `units` while the build planned or selected it (the provider is always in the runtime's scope), that names another provider than the selected one, whose `runtime` the build planned but does not record as `capabilities.rust_runtime` (lunar records the provider of every build that plans it), or whose `runtime` is null while the build selected a provider, while it has units, or under another plugin than `lunar`;
  - a record whose sets and counts do not add up (a feature or a gate listed twice, a `covered` that is not units times gates, an `inputs` that is not a sha256, a working-tree `revision` that is not a sha256 in lowercase hex, a code that lunar does not know in `findings`).
- For a locked build they work out the runtime provider, the units, the gates and the gates' codes again from the local clones at the recorded commits: each repository with features at the commit its row of `vendors` records, composed as the build composed them, so that the features of another repository in the runtime's scope count as they did in the build. A record therefore cannot name another provider or claim fewer features or gates than the commits give, and `findings` must count exactly the codes of those gates. A commit that a clone does not have is refused with a hint to fetch it (`vendor.commit_missing`), and a row of a repository that `lunar.toml` does not list is refused. A working tree is gone after the build, also when it was another repository's, so its record is trusted as far as it agrees with itself and with `build.json`, and the package says that the vendor was dirty.

What can differ from the checks that lunar ran itself before the scan stage, for sources that no tree holds today:

- The plugin resolves the target of `include!` and `#[path]` by its words against the files that lunar lists, never against the file system. A target through a directory that holds no file (`empty/../x.rs`), which the earlier lookup accepted because the directory existed, is the source rule's `E-RUST` now. A git tree has no empty directories, so only a vendor working tree can show this.
- A control character in a finding's message (from a target path with an escape, say) is written as its `\u{..}` escape (`\u{a}` for a line feed), and does not fail the scan.
- A feature outside the runtime's scope has no source facts: nothing is derived from its sources, and the `LUNAR_RUST_[R]VH` bridge registrations of a C feature there are not counted by the restricted hook accounting or by `lunar device gaps`. Every C feature that registers one is in scope today.
- The names that a Rust root defines, from which its native exports are derived, are read also from a file that is not UTF-8, with its invalid bytes replaced; lunar skipped such a file.

### The generate stage

Staging writes sources for the features that use the lunar crates: the C glue of the native exports and of the objects, the bindgen header of the glue helpers, the trace files and the extension layout. The vendor plugin that answers `scan` renders their text in the `generate` stage. lunar keeps every judgment and does every write. It judges each feature in its staged copy first (the native exports and their baselines, the object glue, the trace declarations, the extension layout), sends the plugin only the requests it judged, checks the whole answer, and writes nothing unless all of it passes.

Which plugin: the one that `[provides] rust_runtime` names in `plugin` ([The scan stage](#the-scan-stage)). Its `hooks` must list `scan`, `generate` and `inspect`. A plugin of that name without `generate` is `E-PROV`, and so is any other vendor plugin that lists `generate`; a project plugin that lists it is `config.invalid`. The plugin must be usable under the same conditions as for the scan stage: lunar can sandbox, the plugin's dependencies are fetched, and in a locked build `lunar.lock` locks it as declared.

When it runs: once for each staging pass that has something to render. The builtin features of the kernel tree go together with the runtime's extension layout, and the module features go together for the module build. A pass with no request starts no plugin, and a feature with nothing to generate has no unit.

What the plugin gets: lunar writes `context.json` (`schema_version` 2, `stage` `generate`) to the run directory and to stdin. The plugin gets no input directory and reads no file, because every request is in the context. Version 2 added the `vars` of `native`: a plugin that read version 1 would ignore them and leave their C storage out, so it refuses the context (exit 4) instead.

```json
{"schema_version": 2, "stage": "generate",
 "plugin": {"name": "lunar-rust", "version": "1", "dir": "/lunar/plugin", "vendor": "lunar"},
 "run": {"dir": "/lunar/run"},
 "runtime": {"feature": "rust/lunar", "crates": ["lunar"]},
 "marker": "@generated by lunar. Do not edit; run \"lunar build\" to regenerate.",
 "mode": "builtin",
 "units": [{"id": "core/x", "vendor": "lunar",
            "request": {"kind": "feature",
                        "objects": [{"name": "x", "sources": ["x.rs"]}],
                        "native": [{"object": "x", "root": "x.rs", "headers": ["linux/sched.h"],
                                    "exports": [{"export": {"name": "x_get", "gpl": true, "namespace": "",
                                                            "pin": "0x12345678", "ret": "int", "params": ["unsigned int"],
                                                            "rust_args": ["u32"], "rust_ret": "i32",
                                                            "signature": {"params": [{"c": null, "rust": "u32"}],
                                                                          "ret": {"c": null, "rust": "i32"}}},
                                                 "args": ["n"]}],
                                    "vars": [{"symbol": "x_ready", "rust": "i32", "c": "int", "gpl": true,
                                              "namespace": "", "pin": "", "default": "-1"}]}],
                        "glue": [], "helper_header": null, "traces": []}}]}
```

- `marker`: the comment text that every generated file carries.
- `mode`: `builtin` for the builtin features that are staged in the kernel tree, `module` for the module features that are staged for the module build.
- `units`: one per feature with something to generate, each with the feature `id`, its `vendor` and a `request`. A `request` of `kind` `feature` has the feature's `objects` (each with its `sources` before anything is generated), `native` (the native exports of each exporting object, derived and checked against their baselines, and its `vars`: the approved `lunar::export_var!` entries whose C storage, export and CRC pin the object's generated C file defines, in symbol order, left out when there are none), `glue` (the glue of each object with `glue = true`), `helper_header` (the bindgen header that declares the glue helpers, or `null`) and `traces` (the trace systems, each with the file that declares it). Paths are relative to the staged feature directory.
- The runtime unit has the runtime provider's feature as `id` and a `request` of `kind` `runtime`, which asks for the extension layout of the build: `hash`, `totals` (the size and alignment of each kind's whole area), `features` (the planned features that declare `[ext]`, with their placed areas) and `provider_builtin` (whether the runtime provider is a builtin feature of this build).

What the plugin answers: `result.json` (`schema_version` 2) with one entry per unit, by `id`. lunar rejects a result with a field it does not know. A feature unit has these fields:

- `files`: the files to create, each with a `path` and a `text`.
- `append`: text that lunar appends to a staged source that the request names (the Rust root of an object with native exports, the file of a trace system). An entry holds only the suffix.
- `members`: where a created `.gen.c` file goes among the `sources` of an object, with `object`, `file` and `index`, applied in order.
- `flags.local_include_dirs`: the include directories of the feature that the created files need. lunar adds the ones that the feature does not list yet, in order.
- `failure`: instead of the fields above, a `kind` (`malformed` when the request is not what the plugin can render, `internal` when the plugin failed) and a `chain` of causes, outermost first. A `failure` fails the stage with `plugin.hook_failed`.

The runtime unit has `runtime` only: `ext_layout_h`, the text of `include/lunar/ext_layout.h` in the kernel tree, and `ext_layout_rs`, the text of the layout module at the provider's `ext_layout`, exactly when `provider_builtin` is true.

What lunar checks before it writes anything, each failure being `plugin.hook_failed` ([errors.md](../spec/errors.md)):

- The result has one entry for each unit that lunar asked for, and none for another unit.
- Each text is UTF-8 without NUL and at most 4 MiB.
- A created file is named `[A-Za-z0-9_.-]+.gen.c` or `.gen.h`, lies in the feature's directory or the directory of one of its objects, is not below `contrib/` or a nested feature, does not exist yet, is not in the feature's `generated` list and is listed once.
- A created `.gen.c` file does not have the stem of a source of the feature (its path without the extension, directory included), since the two would compile to the same object. Whether each object with native exports or glue got its generated members is checked when lunar reconciles the inspect answer. A feature with helpers also creates its bindgen header.
- An `append` names a regular staged file that the request names. The file is not generated or a binding file, and not below `contrib/` or a nested feature.
- A member is a created `.gen.c` file of an object that the feature has, it is added once, and its `index` is not past the end of the object's sources at the time it is applied.
- An include directory is `.` or plain `[A-Za-z0-9_-]` parts, and a directory of the feature.
- The layout files come with the runtime unit only. `ext_layout_h` is not empty, and `ext_layout_rs` is present exactly when the provider is builtin and replaces a regular file of the provider's own staged sources.

Two layout checks come before the plugin runs, so their failure stops staging without starting it: the kernel tree must not have `include/lunar/ext_layout.h` yet, and the provider's `ext_layout` must be a regular file of its own staged sources that is not generated or a binding file and not below `contrib/` or a nested feature. The answer is checked against the second rule again, and the header is created only if it still does not exist.

Limits: exit 0 means the result is there, exit 4 means the plugin cannot read the context (another `schema_version`), and anything else fails the hook. The timeout is 600 s unless `timeout` in `plugin.toml` says otherwise. `result.json` is at most 16 MiB, and each text in it is at most 4 MiB.

lunar does not remember a generate result, and a generate run adds no record to `build.json`.

### The inspect stage

The checks of the objects that a build compiles are not in lunar either. After the objects exist, the same vendor plugin, `lunar-rust`, answers them in the `inspect` stage: it reads copies of the objects in the sandbox and reports facts and findings. lunar keeps every judgment (which aggregates passed by value it approves, the slots against `[kmi] slots`, the legacy export list against the declarations, the export records, the export markers and the glue kCFI readings against what the sources declare, which features need objects, the object format and the markers below), so what a check prints is the same whoever reads the objects. lunar itself reads no kCFI record, DWARF text, slot record, legacy list, export record, export marker or glue kCFI function any more. For this stage it reads the objects only for their format and for the markers; the checks that lunar keeps outside the stage still read them too: the C data definitions and their markers, the CRC pins of each object and the `[abi] kcfi_typeid` words (step 4 of the judgments below).

Which plugin: the one that `[provides] rust_runtime` names in `plugin` ([The scan stage](#the-scan-stage)). Its `hooks` must list `scan`, `generate` and `inspect`, and it must have `[gates] inspect` and `[inspect]`. A plugin of that name without `inspect` is `E-PROV`, and so is any other vendor plugin that lists `inspect`; a project plugin that lists it is `config.invalid`. The plugin must be usable under the same conditions as for the scan stage, and `lunar.lock` locks it as declared, `inspect` included. The inspect gates are a closed set of five that lunar judges, so the plugin answers exactly these (an unknown or a missing one is `E-PROV`, "… answers inspect gate <id> for <units> units, which lunar does not judge …"):

| Gate | Units | Codes | What it reads | Fact |
|---|---|---|---|---|
| `signature` | built | `kmi.signature_mismatch` | The C and Rust halves of each hook bridge and export bridge, from the DWARF text of the objects that define one | `by_value_uses` |
| `hooks` | built | `kmi.kcfi_mismatch` | The kCFI hash of each Rust hook, parameter and callback definition and of each checked indirect call, against the C side in the objects and in `vmlinux` | `kcfi` |
| `slot-records` | built | none | The `.rodata.lunar_slots` records of each object | `slot_records` |
| `legacy-list` | image | none | The legacy export list of `vmlinux` | `legacy` |
| `export-records` | built | none | The export records of the Rust roots, the export markers of the generated C units and the kCFI of the generated glue; checks that each record is well formed and the checks of each glue object | `export_records`, `export_markers`, `glue_kcfi` |

Every finding of an inspect gate stops the build. A gate that fails to read what it was given reports a failure with the chain of causes: the build stops with `runtime.failed` and the chain. `export-records` has no codes and never a finding, only a failure: `unreadable` when an input could not be read or an object is not ELF, `malformed` when it was read and is wrong (an export record that is not well formed, or an object glue that breaks a rule below).

Units: a built unit is the object directory of one planned feature that has a directory of its own, `out/lunar/<id>` for a builtin feature or the staging directory of a module, with every `.o` and `.ko` below it, nested features included, in path order. A contributor of an extension point has no unit: its objects are in its host's. The image unit is the linked `vmlinux`. A unit has the ID of its feature, and a feature may not have the ID `image` when a Rust runtime is loaded (`config.invalid`).

When it runs: once for the builtin features after the first Image is linked (with the image unit), and once for each module in the runtime's scope after it is built and before it is stripped and signed. Only the units of the features in the runtime's scope go to the plugin ([The scan stage](#the-scan-stage)). A build with no planned feature in scope starts no plugin; its legacy list is then `absent`. The plugin has the same preconditions as for the scan stage and runs in the same sandbox without network.

What the plugin gets: lunar copies the objects of each unit, the image and the DWARF text below `/lunar/in` (read-only) and writes `context.json` (`schema_version` 2, `stage` `inspect`) to the run directory and to stdin. There is no `.config`, symvers file or copy of the vendor's sources in it; the build description of each feature, resolved by lunar, is in the context.

```json
{"schema_version": 2, "stage": "inspect",
 "plugin": {"name": "lunar-rust", "version": "1.0.0", "dir": "/lunar/plugin", "vendor": "lunar"},
 "run": {"dir": "/lunar/run"},
 "runtime": {"feature": "rust/lunar", "crates": ["lunar", "lunar_core"]},
 "mode": "builtin",
 "gates": ["signature", "hooks", "slot-records", "legacy-list", "export-records"],
 "vmlinux": "kernel/vmlinux",
 "units": [{"id": "core/x", "kind": "built", "dir": "units/0", "provider": false,
            "objects": ["x.o", "y.o"],
            "build": {"objects": [{"name": "x", "sources": ["main.rs"], "generated": ["x_glue.gen.c"],
                                   "glue": true, "exports": false,
                                   "derived_glue": {…}, "params": []}]},
            "dwarf": [{"object": "x.o", "text": "dwarf/0/x.o.txt"}]},
           {"id": "image", "kind": "image", "dir": "", "objects": [], "provider": false, "dwarf": []}]}
```

- `mode` is `builtin` (the builtin features and the image) or `module` (the one module, which is the only unit). `gates` are the inspect gates of the plugin's lock row (of its `plugin.toml` in a working tree), in order. `vmlinux` is the copy of the image, whose C functions the kCFI checks compare with.
- `units[].objects` are the objects of the unit, relative to its `dir`. `build` is the feature's build description, `null` for the image. Each object has its `name`, its `sources` (Rust roots by their staged names), `generated` (the `.gen.c` files that generate added to the object, relative to the feature's directory, in the order of its answer; empty when it added none), `glue`, and three fields for the export-records gate: `exports` (true when the object owns at least one native export; always false in a feature with a glue object), `derived_glue` (the glue that lunar derived for a glue object, else `null`) and `params` (the run-time parameters with a prefix and without `#[cfg]` that the Rust sources of a glue object declare, in source order; empty for any other object).
- `units[].dwarf`: the DWARF text of each `.o` of the unit (not a `.ko`) that defines a symbol with a prefix of `[inspect] dwarf.symbols`, printed by the toolchain's `llvm-dwarfdump --debug-info` that the build pins. lunar runs it on the copy and never on the original; where the build runs in a container, on a second copy in a directory of the build that nothing else shares. A selected object that is not readable ELF fails the build. The plugin never runs a tool of its own for DWARF.

Inputs are copied, never followed. lunar opens the directory the build wrote once, and every directory below it without following links; it looks at each object and reopens the same file for reading. A symbolic link, a special file (FIFO, socket, device) or a file with more than one hard link with an object's name, and an object that it cannot read, is an error that names the path, never skipped (a symbolic link to a directory is not entered). A file is at most 2 GiB (the image with its debug information is several hundred MiB), and the copies and the DWARF text of one run at most 8 GiB; a larger input fails the build. Only the objects reach the plugin. Exit 0 means the result is there; exit 4 means the plugin cannot read the context (another `schema_version`); anything else fails the hook. The timeout is 600 s unless `timeout` in `plugin.toml` says otherwise, and `result.json` is at most 16 MiB. lunar remembers no inspect result.

The answer: `result.json` has one entry for each unit of the context, with:

- `gates`: one entry per inspect gate of the unit's kind (`built`: `signature`, `hooks`, `slot-records`, `export-records`; `image`: `legacy-list`), each with `findings` (`code`, an `object` of the unit or none, `message`) or a `failure` (`kind` `unreadable`, `malformed` or `internal`, and the chain of causes).
- `facts`, each with a `status` of `complete` (the `value`) or `unreadable` (the `chain` of why). A built unit has `kcfi` (`probes`: the definitions whose hash was checked), `slot_records` (each object that has records, with the text of each record), `by_value_uses`, `export_records`, `export_markers` and `glue_kcfi` (below); the image unit has `legacy`, either `absent` or `present` with `entries` (`symbol`, `module`) in link order, repeated entries kept. `by_value_uses` has `objects`, the objects of the unit's `dwarf` whose text the signature gate read, and `uses`: every place where a C and Rust pair passes an aggregate by value, with `call` (`direct` or `indirect`), the place `at` (such as `hook x parameter 2`), the `kind` (`struct`, `union`, `array` or `other`), `name` and `bytes` of each side, and `c_text` and `rust_text` for messages. A kind of fact that a unit needs and the answer leaves out makes the answer malformed.
  - `export_records`: `objects` are the object of each Rust root of the build description, `<root>.o` relative to the unit's directory, in build order (empty when an object of the feature has glue); `records` are the records of those objects in object and section order, each with its `object`, `name`, `gpl`, `namespace`, `pin` and `signature`. The plugin checks only that each record is well formed; duplicates are reported, not rejected.
  - `export_markers`: one entry for each file of `generated` of each object that owns native exports and of each glue object, in build order and then in the order of `generated`, with the `object`, its `kind` (`glue` for a glue object, else `native`), the `file` (`<stem>.o` for the `<stem>.c` file) and the `names` of the markers that file defines (the defined symbols with the prefix `__export_symbol_`, prefix removed, sorted, each once). An object can have more than one generated member (the trace unit goes to the first object), so it can have more than one entry; lunar joins the names of all entries of one object before it judges them.
  - `glue_kcfi`: one entry for each glue object, in build order, with its `owner`, the `names` of the generated functions and the native functions it names (sorted), the `indirect` calls of the glue with their targets, the `functions` that the plugin read (name, section, offset, kCFI prefix hash and the checked calls with their hashes), from the generated glue object and then from the Rust object, and every checked indirect `branches` of the glue object (section and offset).
- `notes`: lines for the build log, each with the `gate`, an `object` or none, and a `text`. With `-v` lunar prints `<unit directory>/<object>: <text>`.

The types are in `crates/plugin-api/src/inspect.rs`, which the vendor plugin copies verbatim.

What the plugin reads and what lunar judges: the plugin reads the export records of the Rust roots (and checks their syntax), the markers of the generated C units, and the kCFI of the generated glue, and for a glue object it checks the object itself (run-time parameters, data definitions, per-CPU locks, SRCU and notifier heads, direct bridges and Rust functions). lunar judges the rest: the records against the exports that the scan declares (name, GPL, namespace, pin and signature), duplicate records, which root owns which record, the markers of each object, the final symvers, the C data exports, the glue markers and symvers of each glue object, then the plugin's failure, then the glue kCFI against `abi/expected-glue.kcfi`. The glue checks of the plugin run for each glue object in build order, and the first failure stops the gate with the three facts still complete, so that lunar judges the markers and symvers first.

Lunar validates the answer before judging it. The following conditions report `plugin.hook_failed`. See [errors.md](../spec/errors.md).

- **Schema and units.** Another `schema_version` or an unknown field; a unit missing, extra or twice.
- **Gates and findings.** A gate that is not an inspect gate of the lock row, of another kind of unit, missing or twice; a finding with a code outside its gate's `codes`, or about an object that the unit does not have; findings together with a failure of one gate, or an empty failure chain.
- **Facts.** A fact missing, of a kind that the unit does not have, or unreadable while its gate did not fail; a `by_value_uses.objects` that is not exactly the unit's `dwarf` objects, in order (the signature gate must have read every one); an `export_records.objects` that is not the roots of the unit's build description, in order, or a record of another object; a Rust root of any object, a glue object's included, whose object lunar did not copy, whatever the facts say; an `export_markers` that has not exactly one entry for the object of each `generated` file of each object with exports and each glue object, with that object and its `kind`, whose `file` is an object of the unit that ends in `.gen.o`, and no other entry (an object with exports or glue and no generated member has no entry, and fails); a `glue_kcfi` that has not exactly one entry for each glue object; one of the three facts unreadable while `export-records` did not fail; a slot record of an object the unit does not have; a note of a gate that did not answer for the unit.
- **Limits and execution.** A string over 64 KiB, or one with a control character other than a tab; a crash, a timeout, a result over the limit.

The judgments, in the order of a call:

1. Object format: every `.o` and `.ko` of every unit that the build compiled, in the runtime's scope or not, is a little-endian 64-bit arm64 ELF file, whether the plugin runs, only the markers are scanned or no Rust runtime is loaded. `vmlinux` is checked the same way whenever lunar reads it: on its copy when the plugin runs, and before the markers scan of the image when the plugin does not run; with no Rust runtime loaded lunar does not read `vmlinux`, so its format is not checked here. Otherwise the build fails with "<path>: kCFI inventory requires little-endian arm64" (or "… requires native ELF"). It comes before the plugin runs.
2. Markers (below).
3. For each feature in scope: a finding of `signature` is `kmi.signature_mismatch` (`at` the feature). Without one, lunar judges `by_value_uses`: it passes only a `direct` call where both sides are structs with the same name and size, and the size is that of `cpumask` (8 bytes) or what the feature's `by-value-aggregate` entry gives ([allow.md](../spec/allow.md)); any other use fails with "<place>: unsupported by-value aggregate: C <type>, Rust <type>" as `kmi.signature_mismatch`.
4. The export checks, the CRC pins and the `[abi] kcfi_typeid` words that lunar keeps, then the objects: a feature that must have some (a builtin feature with Rust objects or subdirectories, every module) and has none fails with "<feature>: no objects found for Rust kCFI hook gate in <directory>".
5. A finding of `hooks` is `kmi.kcfi_mismatch` (`at` the feature).
6. Slots: lunar gathers the records of the unit's objects and requires each to be listed in the feature's `[kmi] slots`, or it fails with `E-SLOT-UNDECLARED` ([validation.md](validation.md#replacement-module-comparison)).
7. After the builtin features, the legacy list of the image (`absent` or the entries) goes through the checks that lunar keeps: the entries against the `[abi] legacy_symbol_get` declarations, the lookup function not exported in symvers. A `present` list when the plugin did not run is not read: such an image carries the marker below and is `E-PROV`.

The progress lines keep their wording ("kCFI hook gate passed (<n> probe definitions)", "slot gate passed (<n> slots)", "C/Rust signatures checked in <n> objects"); lunar counts them from the facts. A feature outside the runtime's scope and a contributor print none.

#### The `[inspect]` table

`plugin.toml` of the Rust runtime's plugin has an `[inspect]` table, exactly when `hooks` lists `inspect`; `lunar vendor lock` copies it into the plugin's row, and a locked run uses the row's, never a working tree's:

```toml
[inspect]
dwarf = { symbols = ["__lunar_rs_", "lunar_rust_export_", "lunar_rust_vh_"] }
markers = {
  objects = { sections = [".rodata..lunar_kcfi", ".rodata.lunar_slots"], symbols = ["lunar_hook.", "lunar_param.", "lunar_rust_vh_"] },
  image = { symbols = ["__lunar_rs_", "__start___lunar_symbol_get_allow", "lunar_rust_vh_"] },
}
```

This is cut: the lunar vendor's plugin lists ten sections and twelve symbol prefixes for objects, and four symbols for the image.

- `dwarf.symbols`: the symbol prefixes that select the objects whose DWARF text lunar prints for the signature gate. It is not empty, and each prefix is also in `markers.objects.symbols`.
- `markers.objects`: the section names (matched whole) and symbol prefixes (matched against symbols that the object defines, labels and linker symbols included) that only an object built against the runtime's ABI has; `sections` and `symbols` together are not empty. `markers.image.symbols`: the same for `vmlinux`, not empty.
- A name is not empty and made of `[A-Za-z0-9_.]`, and a list names it once. A table that breaks a rule is `config.invalid` in a `plugin.toml`, and `E-PROV` in a lock row ("its row in lunar.lock breaks a rule of [inspect]: …").

#### Markers

A marker says that an object or the image uses the lunar crate's ABI, which only the plugin can check. lunar looks for them in the objects it reads itself and refuses what no plugin checked:

- An object of a built unit outside the runtime's scope that has a marker is `E-VENDOR`: "<feature>: <path> carries runtime records (section <s>, symbol <y>), but vendor <v> does not require <provider's vendor> directly; a vendor that uses the lunar crate requires the provider's vendor directly". The same for a contributor outside the scope whose host is in it ("<feature>: contributes objects to <host>, which is in the Rust runtime's scope, so the provider's plugin reads them, but vendor <v> does not require … directly"). The first hit stops the build; the hint says to add the provider's vendor to `requires`.
- When the plugin does not run (no planned feature is in scope) and a runtime is loaded, every object of every built unit and `vmlinux` are scanned. A hit is `E-PROV`: "<path> carries runtime records (…), but no planned feature is in the Rust runtime's scope, so its plugin does not read them". For `vmlinux` an output section named in `markers.objects.sections` counts too (an orphan marker section). The markers come from the plugin's row in `lunar.lock` (`plugin.not_locked` when the row differs from its `plugin.toml` at the locked commit, `E-PROV` when the row or the file has no `[inspect]`), or from its `plugin.toml` in a vendor working tree.
- A plain C object and a kernel image built without the runtime have none of them. With no Rust runtime loaded nothing is scanned, and only the format of the units' objects is checked (`vmlinux` is not read).

#### The build record

A build whose runtime plugin scanned features and inspected them writes `plugins.<plugin>.inspect` in `build.json`, next to the scan record:

```json
{"schema_version": 1, "origin": "locked", "revision": "<commit>",
 "gates": ["signature", "hooks", "slot-records", "legacy-list", "export-records"],
 "units": ["core/x", "image"], "contributors": ["core/y"],
 "counts": {"core/x": {"probes": 12, "signature_objects": 2, "slots": 1, "legacy_entries": 0},
            "image": {"probes": 0, "signature_objects": 0, "slots": 0, "legacy_entries": 3}},
 "pass": 1}
```

- `origin` and `revision` are the scan record's (one plugin answers both); `gates` are the inspect gates the plugin answered, in order. `units` are the planned features in scope that have a directory of their own, and `image`; `contributors` are those without one. Together they are the scan record's `units` and `image`, none twice, and `counts` has an entry for each unit. `pass` is 1: a build whose gate failed has no `build.json`.
- `lunar verify` and `lunar package` refuse a build whose scan record has units but whose inspect record is missing, cannot be read, has another `schema_version`, `pass`, `origin` or `revision`, names a plugin other than the scan record's, lists a unit, contributor or gate twice, leaves a unit without counts or the image out, has no gate or gates other than the five lunar judges (a build recorded with the four earlier gates is refused: build it again), or counts slots, probes or signature objects for the image or legacy entries for a built unit. A build stopped early (`until`) compiled nothing and needs none: it must also record no image, no image size and no module, and one that does is refused.
- For a locked build they also work out the gates and the contributors again from the vendor clone at the locked commit: the record's `gates` are those of the plugin's `[gates] inspect` there, and its `contributors` the planned features in scope that contribute to a host. A record therefore cannot claim fewer gates than the commit gives. A working tree is trusted as far as the record agrees with itself and with the scan record.

### What lunar enforces

A vendor's embed plugin is trusted like the kernel sources of its vendor: those sources are compiled with the build's signing key within reach, so text that the plugin writes into a feature of its own vendor gives it no reach that the vendor lacks. The text checks above are therefore a lint, not a wall: they catch mistakes, they do not stop a hostile vendor. The lint reads only the operands of `.incbin`, `.include` and `#include` as written, so known ways around it include `#include_next`, `#embed` and `#import`, a `#define` or `#undef` of the blob macro or of `__stringify` before an `.incbin` of the exact form, and an assembler `.macro` that builds the directive. Any of them can embed a file that the kernel build can read, such as `certs/signing_key.pem` of the out tree. The rules below hold whatever plugin runs. They protect the persistent build key (`$LUNAR_HOME/keys/<name>/`, which every build of a source reuses), the build record, the features of other vendors, the project's choice of what gets swapped, and the build against a plugin that has a bug.

- Mounts: every sandbox that runs plugin code is checked against one mount policy, as described under Permission and sandbox above; a bind of `keys`, `tmp`, `work`, `modules` or `cache` or of anything that contains or lies inside them is refused with `plugin.sandbox_unsafe`.
- Signing: lunar signs only modules of the module groups that lunar built from source in this build, with the build's key. Each product of the group build is read once, below a fresh directory of lunar, from a regular file that is not a link; the facts, the signature and the name checks use those bytes, and the compressed blob must decompress to exactly the signed bytes that the checks read, or the build stops. No hook runs between the group build and the signing. Nothing that a plugin or the command line hands in is signed. Signing stops the build, listing every problem, when a module has no signature afterwards, when the module name in the file, in `.gnu.linkonce.this_module` and in modinfo `name` differ, or when the vermagic does not match the build's `.config`.
- Blobs and text: lunar alone writes `<blob dir>/<module>.ko.zst` (`zstd -19 --no-check` of a module it signed). The plugin writes text only, and only the files listed in `generated`, at most 1 MiB each and 4 MiB per feature (the lint above).
- Targets: a result writes only the selected builtin features that name the plugin, only the paths of their `generated` list, and blobs only into the blob directory of the feature.
- One consumer: when the device selects module groups that lunar builds, exactly one selected builtin feature has a blob directory (the consumer), and the embed plugin that it names is the only plugin that gets `groups`, `modules` and `facts`. If the project shadows an embed plugin that a selected feature with `generated` entries names, or the build has no such plugin, resolution fails with `build.embed_incomplete`. A consumer without lunar-built groups, or groups without a consumer, is `config.invalid`.
- Record: `build.json` lists each embedded blob under `embedded` ([commands.md](../spec/commands.md#the-build-record-of-module-groups)), with the plugin, where it came from and its revision (the locked vendor commit, or the content digest of a working-tree plugin).
- Completeness: each round, every `generated` path is written by exactly one result, and in round 2 each signed module is requested exactly once. After the second kernel build every blob's whole zstd frame must occur in the final `Image` (presence only; whether the table points to it is the vendor's part).
- Unsafe keys: a build with module groups that lunar builds is refused while an `[unsafe]` key is on.
- Passes: round 2 and the second kernel build pass run exactly when such groups are selected; the signing key check around the pass stays.

### How the build uses the hooks

`lunar build`, `build --plan`, `profile show --resolved` and `check --all` resolve features the same way:

1. Plan the features that the profile, the board layers and the keys name. If plugins with a `plan` hook are in play, their hook sees this closure; the features they select go in at the front of the selection, each once, in builtin mode and in plugin order, and the features are planned again. At the front, a selected feature delays none of the features that order themselves after it (`optional`, `after`), so the order of the other features stays as it was. A feature a plan hook selects shows the layer `plugin` in `profile show --resolved`.
2. The `configure` hooks see the final plan. The options they set go into the layer config of their features, and the features are planned once more with them, so each value is a line of its feature's fragment and asserted like any other option value. An option that the profile or a board layer also sets, or that two plugins set, is `config.invalid` naming both.
3. The modules that the `configure` hooks report not to load (names compared with `-` and `_` alike) feed the checks that stay in lunar: a module the build produces among them, `E-BOOT-BLOCKLIST`, the stock modules of relations (`E-REL`), the preflight (`E-SLOT-STOCK`) and, as `not_loaded` of the facts, the module group checks of the embed plugin. `build.json` records them under `expect.modules_not_loaded` (`names`, `sources`, each origin followed by `(plugin <name>)`, and `logs`, by module name the log lines of the plugins that expect it, which the QEMU check reads: `{"<name>": ["<line>", …]}`), and each hook's `record` under `plugins.<name>.<stage>` (`configure`, `embed`).
4. `lunar device gaps` runs the hooks on its merge the same way without applying the options. When they cannot run, the items they decide are `unchecked` with the reason.

The `scan` hook selects and configures nothing. It runs for the features in the Rust runtime's scope ([The scan stage](#the-scan-stage)): its source facts are what the steps above derive the definitions of those features from, its gates feed the source checks, and a build records its scan in `build.json` under `plugins.<name>.scan`. The `generate` hook selects and configures nothing either: it renders the sources that staging generates from the requests that lunar judged ([The generate stage](#the-generate-stage)). So does the `inspect` hook: it reads the objects that the build compiled for those features and the image, and a build records it in `build.json` under `plugins.<name>.inspect` ([The inspect stage](#the-inspect-stage)).

Our vendor's kernel module blocklist is such a plugin ([Kernel-side module blocklist](build.md#kernel-side-module-blocklist)).

## Requires

A plugin names the plugins and features it needs in `requires` of its `plugin.toml`, an array of
tables:

```toml
[[requires]]
plugin = "device-info"

[[requires]]
feature = "oems/acme/mm/zram"
optional = true
enables = "Checks of the acme zram group"
```

- Each entry names exactly one plugin (by name) or one feature (by ID), each at most once, never
  the plugin itself. An entry has no version.
- A hard entry (without `optional`) must be met for the plugin to run. An optional entry
  (`optional = true`) needs `enables`: one line of at most 200 bytes on what the plugin does only
  when the entry is met. The plugin turns that part off itself when its context says the entry is
  not met. A hard entry has no `enables`.
- A `plugin` entry is met when the plugin of that name (the project's, when it has one) is there,
  may run (locked as declared, within trust) and has its own hard entries met. A `feature` entry is
  met for a build when the feature is active in it: selected, with its final `enable` on
  (`features[].active` in `build.json`). Outside a build (`plugin list`, `plugin show`, `vendor
  check`, a command plugin), an entry on a feature of the vendor source is decided at build time:
  `met` is `null`, which does not make the plugin unavailable. A plugin of an optional vendor that
  the project does not load is never there, nor, outside a build, is its feature. A vendor's plugin
  meets a feature entry only when the vendor source has the feature, in a vendor that its vendor may
  name, whatever an older build recorded; without a readable vendor source its feature entries are
  not met.
- A plugin with hooks or profile keys names only plugins. The plugins its hard entries name, and
  theirs in turn, must be there at every build: each the project's or a vendor's plugin, able to run, without a hard `feature` entry,
  without a cycle. Otherwise every build, `build --plan`, `profile show` and `check --all` fail with
  `plugin.dependency_unmet` (exit code 4), one line per chain. Such a plugin never stays out
  silently, and keeps these rules when another plugin names it. A profile that selects nothing
  reads the vendor source too, and is checked when a plugin of the project or of the locked vendor
  commit has `requires` (always, with `--vendor-dir`).
- A vendor's plugin names plugins and features of its own vendor and of the vendors it requires (a `features = false` entry makes the plugins of that vendor without features nameable; a missing optional vendor is a legal absence, reported as `N-OFF`); a
  plugin with hooks or keys names in hard entries only plugins of its own vendor or of a vendor it
  requires without `optional`, and so does every plugin those name in turn. `lunar vendor check`
  reports what breaks this as `E-PLUGIN-DEP`, and `lunar vendor lock` refuses to lock with
  `plugin.dependency_invalid` (exit code 4). A plugin entry of a vendor's plugin is met only by the
  plugin of a name that one of those vendors declares (or the project's override of it); a
  project's plugin may name any plugin.
- An entry grants nothing: what a hook sees and changes comes from its [scope](#scope), and lunar
  neither passes data between plugins nor orders them. A vendor plugin's profile key selects only
  features of the plugin's own vendor or of a vendor that vendor requires without `optional`, and
  of a vendor of another repository only as the plugin's row of `lunar.lock` records it
  ([Scope](#scope)).
- lunar gives the judged entries to the plugin as `requires` in its context (left out when it has
  none): each entry with `met` (`true`, `false`, or `null` when a build decides it and none is at
  hand), `why` when it is not met or not decided, and `from` (`project`, `vendor:<id>` or
  `vendor:<id>`) for the plugin that meets a plugin entry. A hook's context judges without the build,
  so it shows nothing of the build outside the hook's scope. `build.json` records the judgement of
  each plugin whose hooks the build runs under `plugins.<name>.requires`.
- `lunar plugin run` refuses a plugin whose hard entry is not met in the build with
  `plugin.dependency_unmet` before a run directory exists, and a plugin command is refused the same
  way, judged without a build. A build that an older lunar recorded (its features have no
  `active`) meets no feature entry: build it again.
- `plugin list` and `plugin show` give each plugin's judged `requires`, `available` and, when it is
  not available (a hard entry is not met, or it is not locked as found), `unavailable` (why). They,
  `vendor check`, `check --all` and `build --plan` print `N-OFF` notes: what an optional entry that
  is not met turns off, a plugin with a hard entry that is not met, and, outside a build, each entry
  that a build decides.

## Command plugins

A locked vendor plugin can provide top-level commands through its `[entry]`.
Set `commands = ["<name>"]` in `plugin.toml` and use `permission = "sandbox"`, the default.
Names must match `^[a-z][a-z0-9-]{0,31}$`, appear once, and differ from all built-in names including
`help`. Avoid names close to built-ins. If lunar suggests a built-in for the name, it returns a
usage error before looking up a provider, even if the provider is correctly locked. Only vendor
plugins can declare commands. A project plugin with the
same plugin name hides the locked provider. Command lookup requires readable, matching locks and
extracted trees for the locked plugins. Two visible providers of a word are a `trust.conflict`.
A plugin that `lunar vendor add --global` installed provides commands outside a project too ([Global plugins](#global-plugins)).
`lunar plugin list` and `lunar plugin show` display `commands` and `reads` in text and JSON.

Put global options before the command word. After the word, lunar accepts `--json`, `--out <dir>`,
`--input <JSON>` and the source overrides below (`--vendor`, `--vendor-dir`, `--lunar-dir`, `--plugins` and `--plugins-dir`). Options with a value also take `--option=value`. Each option occurs once
in the tail. `--json` can also appear before the word. lunar removes a bare `--` and forwards every
argument after it verbatim. It forwards all other unrecognized arguments in order, including
`--help` and `-h`. For plugin help, run `lunar <command> --help`.

`--input` takes a JSON object of at most 64 KiB, for example `--input='{"id":"core/info"}'`, and
passes it to the plugin as `command.input`. Any other value is `cli.argument_invalid`, and so is
`--input` for a command that the plugin does not offer in `[mcp.<command>]` with a usable input
schema. lunar checks only that the value is an object: the plugin checks it against its own input
schema.

`reads` lists the sources to mount read-only at `/lunar/src`, each at most once. A source override
requires that source to be in `reads`.

| Source | Locked input | Working tree override |
| --- | --- | --- |
| `vendor` | lunar's repository at its locked commit in its local clone, or with `--vendor <id>` that repository with features at its locked commit | `--vendor-dir [<id>=]<dir>` for the selected repository |
| `lunar` | The pinned lunar commit in the local build repository clone | `--lunar-dir <dir>` |
| `plugins` | The locked commit of one vendor without features, in its local clone | `--plugins-dir <dir>` for the selected vendor |

The `plugins` source lays out exactly one vendor without features. `--plugins <id>` selects it: the vendor must be an entry without `ref` in `lunar.toml` that `lunar.lock` locks, otherwise it is `cli.argument_invalid`. Without `--plugins`, the only locked vendor without features is used. With several ("several vendors without features: name one with --plugins"), or none ("no vendor without features", or "lunar.lock locks no vendor without features of lunar.toml: run `lunar vendor lock`"), the source is unavailable and the command still runs, so that a command that does not need it (`publish vendor`, `publish lunar`) is not forced to choose. `--plugins-dir <dir>` replaces the selected vendor's locked commit with a working tree: with no vendor selected it is `cli.argument_invalid`, and so is a root `vendor.toml` there whose `id` is not the selected vendor's or that has a `namespace`. lunar never picks a vendor by the `id` of the tree. `--plugins` and `--plugins-dir` are also `cli.argument_invalid` for a plugin whose `reads` lacks `plugins`.

Each commit is read as raw Git objects. In a Git working tree lunar copies tracked and unignored
untracked files, skipping deleted tracked files. For other directories lunar walks the files,
skipping a top-level `.git`. Every listed file must be readable, including files a plugin may later
exclude. Symbolic links, non-regular files, duplicate paths and paths with invalid UTF-8 fail the
layout. A working tree that is, holds or lies inside a protected tree of `LUNAR_HOME` (see the mount
policy above; for example a project whose `LUNAR_HOME` is its own `.lunar`) is refused with
`plugin.sandbox_unsafe` before anything of it is copied. The `vendor` source is required when declared. Unavailable optional sources have a null
`dir` and an `unavailable` message. The `plugins` source is mounted at `/lunar/src/plugins`, and `sources.plugins` of the context is a list of at most one element.

The entry runs once, in the same no-network sandbox as build hooks, with the plugin and sources
read-only and `/lunar/run` writable. The private temporary directories are removed afterwards.
The timeout defaults to 600 seconds and `plugin.toml` can override it. The entry reads protocol v2
`CommandContext` from stdin or `/lunar/run/context.json`. The `stage` is `command`. `command`
contains `name`, `args`, `json` and, with `--input`, the object `input`. `out` is null or gives the original `--out` path and the writable
`/lunar/run/out` directory. With `vendor` declared, `vendor_index` carries lunar's original-source
index of vendors, features, visibility, aliases, requirements, groups, subsystems, allow-check
scopes and source problems. `requires` carries the judged entries of the plugin's `requires`
([Requires](#requires)), judged without a build. Readers check the context and index schema versions.

Write a protocol v2 `CommandResult` of at most 16 MiB to `/lunar/run/result.json` and exit normally
with status 0. The result's `exit` controls lunar's exit status. Statuses 0 and 3 require both the
JSON `document` object and `text`. Status 1 requires `error`. Status 4 accepts either a report or
an `error`. lunar prints either the JSON document or escaped text. A crash, timeout, missing result
or invalid result is `plugin.command_failed` and includes available stdout and stderr tails.

`--out` must name an empty directory or a path that does not exist. Before running the plugin,
lunar checks the nearest existing ancestor and the destination itself if it exists. Each must
be a directory owned by the current user or root. A directory writable by its group or others
must have the sticky bit set. lunar copies a passing output into a private staging directory next
to the destination, keeping regular files and directories and rejecting links and special files.
The limits are 200,000 entries, 64 levels and 4 GiB of file data. A root `vendor.toml` with a `namespace` triggers
vendor indexing, and one without it validates the vendor without features and each plugin it lists (a valid `plugin.toml`, an executable `exec` file, no name twice). lunar installs the whole verified tree with one
rename, which can replace an empty directory. A failure leaves the destination as it was.

A command plugin can offer some of its commands to MCP clients as read-only tools, with one
`[mcp.<command>]` table per command:

```toml
commands = ["report"]

[mcp.report]
description = "Lists the features of the vendor tree."
input = "schemas/report.json"
```

Each key must be one of `commands`. `description` is required, not blank and at most 1024
characters. `input` is optional: the path of a JSON Schema file relative to the plugin directory,
without `..`. lunar reads that file without following links. It must hold a JSON object of at most
64 KiB whose `type` is `"object"`. Without `input` the tool takes an empty object
(`{"type":"object","properties":{},"additionalProperties":false}`).

`lunar plugin list --json` and `lunar plugin show --json` give each plugin an `mcp` list, empty
without tools, with `command`, `description`, `input_schema` (the effective schema) and `problem`
for each tool. A schema file that cannot be read or used gives its tool a null `input_schema` and a
`problem`, and leaves the other tools unchanged. The text of `lunar plugin show` has one
`mcp: <command> - <description>` line per tool. [`lunar mcp`](../spec/mcp.md) offers each tool of a
locked sandbox command plugin as `plugin_<command>` and runs it with `--json` and `--input`.

The maintainers provide `lunar publish` through an unpublished command plugin for their own releases.

## Global plugins

`lunar vendor add --global <id>` installs the command plugins of a vendor of the official index for
the user ([Global install](../cli.md#global-install)). They run in every project and outside one,
and belong to no project: not to its `lunar.toml`, `lunar.lock` or `trust.toml`.

### Which plugins can be global

A vendor can be installed globally when it is a vendor without features of the official index with
no hard `requires` of another vendor, in its index row or its `vendor.toml`. Any other is refused
with `install it into a project: lunar vendor add <id>`. Only a project loads other vendors, and a
build must not change with what is installed on one machine.

Of the plugins of such a vendor only a pure command plugin runs: it has `commands`, permission
`sandbox` and an entry in its repository (`exec` or `cargo`; a `bin` entry, a program found next to
lunar or in `PATH`, is not one), and no build hooks, `[gates]`, `[inspect]` table, profile keys,
`table` or data directories. A global plugin never takes part in a build, and `lunar plugin run` refuses it.
There are no `network` or `host` global plugins and no `--no-sandbox`; a working `bwrap` is needed
as for every command plugin. The other plugins of the vendor are listed as unavailable, each with
the reason, by `vendor add --global` and `plugin list`.

### global.toml

`global.toml` is lunar's record of what the user approved. lunar writes it, and nobody edits it
by hand.

```toml
# Written by `lunar vendor add --global`; do not edit.
schema = 1
vendor = [
  {
    id = "acme-tools",
    url = "https://github.com/acme/lunar-tools",
    tag = "v1.2.0",
    commit = "0123456789abcdef0123456789abcdef01234567",
  },
]
plugin = [
  {
    name = "kfmt",
    from = "global:acme-tools",
    path = "plugins/kfmt",
    commit = "0123456789abcdef0123456789abcdef01234567",
    permission = "sandbox",
    commands = [
      "kfmt",
    ],
    reads = [
      "vendor",
    ],
  },
]
```

A `vendor` row is the release installed. A `plugin` row exists only for a command plugin, and is
what the user saw and confirmed on the terminal: its name, `from` (`global:<id>`), directory, the
commit of its vendor, permission (always `sandbox`), commands and `reads`.

- lunar asks on the terminal when it installs a vendor and when it removes one. When it updates
  one it asks again only if a plugin is added or gone, or if a plugin's name, `from`, path,
  permission, commands or `reads` changed; it shows the differences first. A change of the tag and
  the commit alone is written without asking. Without a terminal, or with `--json`, a command
  that has to ask stops with `trust.unconfirmed` and writes nothing. Nothing else confirms a global
  plugin: no file of a project and no option.
- A plugin runs only while its `plugin.toml` at the recorded commit gives the row that
  `global.toml` has, field by field, and the tag of the vendor's bare repository still points at
  that commit. Otherwise the plugin is unavailable and says why: a row that differs, a plugin that
  was never approved or a vendor that now requires another vendor is `trust.unconfirmed` with
  `lunar vendor update --global <id>`, which shows the change and asks; a missing bare repository
  or a plugin that cannot be extracted is `config.invalid`. A moved tag is `trust.unconfirmed` with
  the same command. When that update picks the recorded release (no later release can be
  installed, or `--tag` names it), it stops with `vendor.index_mismatch` and keeps the tag. Check
  what the tag is (`git -C <repository> show -s refs/tags/<tag>`); if it is not yours to keep,
  delete it with `git -C <repository> tag -d <tag>` and run the update again, which imports the
  release that the index checked. When the update moves to a newer release, it imports that one and
  leaves the moved tag of the old release in place.
- A `global.toml` that lunar cannot read at all is `config.invalid` for the global plugins. In a
  project it is a warning, and the project's own commands still run.

### Where the files live

| What | Where |
| --- | --- |
| `global.toml` | `$XDG_DATA_HOME/lunar/global.toml` (`$HOME/.local/share/lunar/` when `XDG_DATA_HOME` is not set to an absolute path), beside the record of `lunar tool install` |
| Writer lock | `global.toml.lock` beside it: a writer is alone, readers share it |
| Vendor repositories | `vendors/<hash>.git` beside it: a bare repository per vendor with the imported objects and the tag. Plugins are read from the commit and never checked out. `vendor remove --global` leaves it and prints its path |
| Cargo home and built binaries of the global Rust plugins | `$XDG_CACHE_HOME/lunar/plugin-cache/global` (`$HOME/.cache/lunar/...`), the same in a project and outside one, so `lunar plugin fetch --global` outside a project feeds an offline build inside one |
| Global plugins extracted for a command | `tmp/<pid>-<time>` in the cache of the global plugins, mode 0700, always made anew (a name that is taken is never used), removed when the command ends; never below LUNAR_HOME, which in a project is the project's own |
| LUNAR_HOME outside a project | `--home`, else `$LUNAR_HOME`, else `$XDG_CACHE_HOME/lunar/home` |

lunar uses these directories only when each one belongs to its user and nobody else can write it
or a file in it, and it is not inside the project lunar runs in. lunar opens each directory without
following a symbolic link at its last component. The directories it keeps below `$XDG_DATA_HOME`
and `$XDG_CACHE_HOME` (all but a LUNAR_HOME that `--home` or `$LUNAR_HOME` names) it opens and makes
level by level the same way, so a link at any level there is refused. A link higher up
(`$XDG_CACHE_HOME` itself, say) is followed. Instead, every directory above, both on the path as
written and on the path that the links lead to, must belong to root or to lunar's user, and others
may not write it unless it has the sticky bit; its group may write it. So nobody else can change
what lunar extracts, keys, builds and runs from the cache only while no directory above
`$XDG_CACHE_HOME/lunar` is writable by another user: a member of the group of such a directory
could rename a part of the path between lunar's check and its use. The files in the directories
are opened without following links, and a built binary or fetch stamp of the cache is opened level
by level from the cache. Anything else is `config.invalid` with what to change (`XDG_DATA_HOME`,
`XDG_CACHE_HOME` or `LUNAR_HOME`). A project cannot write there: only the `--global` commands do,
and the commands that run in a project only read `global.toml`.

### Shadowing

The project always wins. In a project a command word goes to the project's plugin, then to a
plugin of a vendor of the project, then to a global plugin.

- A global vendor with the ID or the URL of a vendor in `lunar.toml` is not used in that project at
  all, and a note says so.
- A global plugin with the name of a plugin that the project uses (its own or a vendor's) is not
  used. `plugin list` shows it as `shadowed by <where>`.
- A command word that a project plugin provides runs that plugin, and a note names the global
  plugin that provides it too.

Built-in command names stay taken. Outside a project only the global plugins provide commands.

### Sources, Rust plugins and `requires`

- In a project a global command plugin gets the sources that its `reads` lists, as any command
  plugin does ([Command plugins](#command-plugins)). Outside a project every source is empty,
  and a plugin whose `reads` is not empty is unavailable there: it needs a project
  (`project.not_found` when its command is run).
- A global Rust plugin is fetched by `lunar plugin fetch --global`, always in the network sandbox,
  and built offline in the sandbox from what it fetched. The rule that fetches the Rust plugins of
  a vendor on the host does not apply.
- A global plugin's `requires` is judged without a build, among the global plugins alone: a
  `plugin` entry is met only by a global plugin that can run, and a hard entry that is not met stops
  the command with `plugin.dependency_unmet`. In a project the `feature` entries of a plugin, and
  those of every plugin reached through its `plugin` entries, are checked against the project's
  vendor source only when the plugin itself has `vendor` in its approved `reads`: a feature that
  the source cannot have is not met, and any other is decided at a build. Otherwise each of them is
  decided at a build (`met` is `null`), so that the plugin learns nothing of the project's
  features, not even through a plugin it names. So for a plugin that does not read the vendor
  source, the plugins it names count as met as far as features go. Outside a project, where there
  are no features, a hard one is not met.
