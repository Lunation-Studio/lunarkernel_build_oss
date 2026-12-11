# Command reference

Chinese copy: [cli.md](../zh-CN/cli.md).

Every `lunar` command with its options. The JSON contracts of the inspection commands are in
[spec/commands.md](spec/commands.md), the error codes in [spec/errors.md](spec/errors.md).

All commands support `--json` (outputs a single JSON document), `--home <dir>`, `--project <dir>`, `--runner container|host` (defaults to `[general] runner` in `lunar.toml`), `--toolchain lock|system` (where the compilers come from: `lock`, the default, mounts the prebuilts `lunar.lock` pins; `system` uses the clang, rustc and bindgen in PATH with the pinned major versions, for arm64 hosts where AOSP has no prebuilts of those versions; it needs the host runner and a build for a channel with `external = true` or a release or beta `--version` refuses it, [System toolchain (`--toolchain system`)](reference/build.md#system-toolchain---toolchain-system)), `--allow-tool-mismatch` (go ahead with a warning when `lunar.lock [lunar]` pins another lunar, `lock.tool_mismatch`; a build for a channel with `external = true` still refuses), `--locked` (fail with `lock.locked` instead of writing `lunar.lock`, like cargo's `--locked`; a command that would leave the lock as it is runs normally), `--warn <code|lints>` and `--allow <code|lints|notes>` (repeatable; lower a lint to a warning, or hide a lint or a note; `lints` names every lint and `notes` every note; an error-class code, and a warning with `--allow`, is refused with `cli.usage`). The environment variables `LUNAR_WARN` and `LUNAR_ALLOW` (comma-separated, same values) do the same with lower precedence, and the `[lints]` table of `lunar.toml` sets the levels for everyone who builds the project ([project.md](reference/project.md#lints)). Under `--strict` or when `CI` is set to anything but empty, `0` or `false`, every lint is an error whatever these say. The class of each code is in [spec/errors.md](spec/errors.md#classes-and-levels). When `lunar tool install` has installed the pinned lunar in this project, the commands that check the pin run that lunar instead of warning or stopping; `--allow-tool-mismatch` turns the hand-over off ([Hand-over to the pinned lunar](reference/project.md#principles)).

`--color auto|always|never` sets when the text output is colored. `auto`, the default, colors a stream that is a terminal, and never when `NO_COLOR` is set to a value that is not empty; `--json` output has no color. Color only styles lunar's own words (the level of a finding, the labels of an error, in the rustc palette), so the text is the same with and without it.

Progress goes to stderr. On a terminal (and not under `CI` or `--json`) a long step shows a spinner with its time, the last five lines of make or clang below it and, for the compile step, `[4/7] Compiling <profile> Image  412/1830 objects  1m02s` (the objects that Kbuild compiled, against the count of the last build of the profile); a finished step becomes one line ending in `✓` or `✗` and its time (`ok` and `FAIL` when the locale is not UTF-8). `lunar build` lists its stages (Planning, Fetching, Staging, Compiling, Checking, Packaging, Booting) with `○` `✱` `✓` `✗` and ends with a `Finished` line, the artifact, the warnings by code and the ccache hit rate. Elsewhere (a pipe, a file, `CI`) each stage and step is one line when it starts and one when it ends, with its time, and the output has no escape sequences and no `\r`. A failed make still shows the first error and the end of its log. Status lines put a fixed verb (Fetching, Checking, Planning, Staging, Compiling, Packaging, Booting, Skipped, Finished) right-aligned in 12 columns, cargo-style. The spinner and count lines of a running step are cut to 60 columns in the middle (the lines that stay keep the whole name), and every line of the live region to the width of the screen, `COLUMNS`, else 80. `-q`/`--quiet` prints only errors and the result line; `-v`/`--verbose` also prints each command lunar runs (`$ make ...`) and the details of a step (URLs, cache keys); `-vv` prints the whole output of make and the other build commands.

Every command that loads the project also checks that `trust.toml` lists each repository that `lunar.toml`, `lunar.lock` and the project's own files name, other than lunar's defaults in their own role (`trust.unconfirmed`); a command that writes `lunar.lock` asks in a terminal before it adds or changes a source, and without a terminal (or with `--json`) refuses a source that `trust.toml` does not list ([spec/trust.md](spec/trust.md)).

| Command | Description |
| --- | --- |
| `lunar doctor` | Check git, podman / docker, qemu, bubblewrap (`bwrap`, found and able to create the namespaces of the plugin sandbox), disk space, whether `LUNAR_HOME` is writable, and the development tools that `lunar check --all` needs; each problem comes with a hint (offline). |
| `lunar init [DIR] [--source <id>]...` | Write the files of a new project from the templates compiled into lunar (`templates/project/` in the build repository) into DIR (default: `--project`, else the current directory; created when missing): `lunar.toml`, `trust.toml`, `toolchains.toml` and `sources/<id>.toml` for each `--source`, or for every source template without one. A file that exists is listed as kept and never replaced, so in a project `lunar init --source <id>` adds one source. It reads no network, writes no lock and needs no project ([Starting a project](reference/project.md#starting-a-project), docs/en/spec/commands.md). |
| `lunar sources list` | List all sources. |
| `lunar sources show <id>` | Show the full resolved configuration. For manifest sources, list the projects to fetch, their paths, and their versions. |
| `lunar sources check <id>\|--all [--tag <tag>]` | Read the upstream tree's constants, gki_defconfig, Makefile, and kernel manifest over the network and compare them with the configuration. |
| `lunar sources sync <id>\|--all` | Print the kernel manifest's default revision and the suggested `prebuilts_ref` without changing any files. |
| `lunar sources tags <id>` | List release tags from oldest to newest by `YYYY-MM_rN`. |
| `lunar sources diff [<id>...] [--apply [--key <key>]...]` | Compare the project's `sources/<id>.toml` (default: every one, and `toolchains.toml`) with the templates of this lunar, key by key: `~` another value or array items the project lacks, `+` a key only the template has, `·` the project's own keys, extra array items and tables where the template has another type (kept). A project source lunar has no template of is skipped. `--apply` takes the template's values into the files (only the `--key` ones when given), keeps the project's own keys, array items, comments and layout, and prints each key it changed. It reads the files without loading the project, so it works when this lunar rejects them; it checks the tool pin. Run it after `lunar lock --tool` to see what the new lunar's templates change (docs/en/spec/commands.md). |
| `lunar toolchain fetch <id>\|--all [--method auto\|archive\|sparse] [--update]` | Download toolchain components to `LUNAR_HOME/cache/toolchains/` and write `lunar.lock` (stream archive extraction and automatically fall back to sparse checkout if it fails). |
| `lunar toolchain list` | List downloaded toolchains. |
| `lunar fetch <id> [--tag <tag>] [--worktree <build-id>]` | Shallow-fetch the git source's tag into a bare repository and write `lunar.lock`. `--worktree` creates a work tree and `--remove-worktree` removes it. |
| `lunar dev start <profile> [<feature>...] [--vendor <id>] [--vendor-dir [<id>=]<dir>]` | Fetch the profile's kernel tag and create an independent Git tree from the vendor working tree. Name features to edit them individually and group intervening patches in base commits. `--vendor <id>` makes the session about another repository with features: it takes that repository's features of the profile and names only features of it. The patches of the other repositories' features are read at their locked commits and applied in base commits, and never exported; `dev export` writes feature patches only into the selected repository's tree, and the profile's own patches into the project as in a session of lunar's repository. |
| `lunar dev new <feature> [-m <message>] [-a] [--profile <profile>]` | Commit a new patch for a selected feature with a `Lunar-Feature` trailer. With no `-m`, Git opens the editor. |
| `lunar dev status [<profile>]` | Show patch changes, untracked files and validation problems in the dev tree. |
| `lunar dev export [<profile>] [--renumber] [--dry-run]` | Verify the queue and write the patch changes for the profile's branch; manifests are left alone. `--renumber` numbers selected feature patches in commit order. `--dry-run` previews the verified export. |
| `lunar dev remove [<profile>] [--force]` | Delete the dev tree when it has no unexported work. `--force` discards that work. |
| `lunar container build` | Build the `localhost/<image>:<first 12 characters of the Containerfile hash>` image with the Containerfile compiled into lunar (`assets/Containerfile` in the build repository) (all podman state goes in `LUNAR_HOME/podman/`, and only this step uses the network). |
| `lunar container status` | Show the engine, version, storage driver, and whether the image has been built, along with its size. |
| `lunar runner check [--source <id>]` | Run a smoke test in the runner selected by `--runner container\|host` to check uid/gid, mounted tools such as clang and make, read and write permissions, and network isolation, and what a chroot may lack: `/proc`, `/dev`, the open file limit, a writable `/tmp`, cgroup `memory.peak` and the free space of `LUNAR_HOME`. With `--toolchain system` it first checks each program of the system toolchain and its version against the pinned ones and mounts what it found ([`lunar runner check`](reference/build.md#lunar-runner-check), §6.4). Rows that are not ok have a hint. |
| `lunar baseline <source> [--tag <tag>] [--force] [--jobs <N\|auto\|half\|all>] [--keep-work]` | Build the unmodified kernel (use only `gki_defconfig` and leave the tree and version string unchanged). Save the results to `LUNAR_HOME/cache/baselines/<tag>/<first 12 characters of the toolchain hash>/` (`vmlinux.symvers`, `.config`, `build.json`, `kmi.json`). Skip the build if the baseline already exists. Compare against the official CRCs (`abi_gki_aarch64.stg`) at the end. |
| `lunar external lock [<id>…]` | Resolve the selected `external` refs in `lunar.toml` and record the commits in `lunar.lock`. Annotated tags resolve to their target commits. Entries with the same URL and ref lock to the same commit. With no IDs, remove entries the project no longer declares and list them in JSON `removed`. |
| `lunar external show` | List externals, the locked commits, and whether each commit has been fetched. |
| `lunar external fetch [<id>…]` | Shallow-fetch the locked commits into `LUNAR_HOME/cache/external/<id>/`. With `path`, fetch only that directory. Entries with the same URL share `cache/external/@<url>/`. A commit mismatch fails without changing the lock. These commands serve vendor module groups. See [Vendor module groups](reference/build.md#vendor-module-groups-module_groups). |
| `lunar ak3 fetch [--update]` | Resolve `ref` in `[ak3]` in `lunar.toml`, shallow-fetch it into `LUNAR_HOME/cache/ak3/<first 12 characters of the commit hash>/` (without keeping `.git`), and write `[ak3]` in `lunar.lock` (commit and content hash). Reuse an existing copy after verifying its content hash. `--update` resolves `ref` again. |
| `lunar package <build-id> [--force]` | Create an AK3 package for `dist/<id>/` with a generated `anykernel.sh`, upstream files (excluding `.git*`, `.github/`, `README.md`, and placeholder), and `Image`. Create a deterministic zip (sorted entries and fixed timestamps / permissions / compression level) and write build information in the zip comment. Use `--force` if a package with the same name has different contents. The package name is `<package_prefix>-<version>-<source ID>[-<suffix>...].zip`. `lunar build` runs this command automatically for profiles with `[package.ak3]` after the KMI check passes. |
| `lunar vendor lock` | Record vendor commits, branch module groups, and declared plugins in `lunar.lock`. Remove vendors that the project no longer declares. See [vendor lock rules](spec/vendor.md#the-vendor-list-in-lunarlock) for branch and tag selection, plugin overrides, and lock errors. See [source trust](spec/trust.md#plugin-source) for the remote `main` check. |
| `lunar vendor show [--global]` | Show the local `vendor.toml` summary, locked commit, local HEAD / `main`, and work tree status for each vendor. An entry with `tag` shows the commit of its local tag instead of `main` and is compared with the lock by it; when the clone lacks the tag, its state names the way to that release (`lunar vendor update <id> --tag <tag>` when a cached index lists it, with `--allow-yanked` and the reason when an index yanks it, or only what lunar it needs when it needs a newer one; else a fetch of just that tag, which is enough: the lock row already names the release, and `lunar vendor lock` would also move every vendor without `tag`); a newer release that a cached index offers is a `note`. A repository with features whose URL has no `features = true` in `trust.toml` shows no `vendor.toml` summary: its state says so and names `lunar trust add '<url>' --features`. With `--global` it lists the global vendors instead ([Global install](#global-install)). |
| `lunar schema vendor\|plugin\|plugin-context\|plugin-result\|index\|index-entry` | Print the JSON Schema of `vendor.toml`, of a plugin's `plugin.toml`, of the `context.json` lunar gives a plugin or of the `result.json` a plugin writes, of an index repository's `index.toml` (`index`) or of its `vendors/<id>.toml` (`index-entry`). The committed copies are `docs/en/spec/<name>.schema.json` ([Build pipeline plugins](reference/plugins.md), [Index repositories](spec/index.md)). |
| `lunar index check [--base <rev>] [<id>…]` | Check the index repository in the current directory: the format and policy of every file without the network; with `--base`, also what the base merged; and read the releases that the base does not have (without `--base`, every release of the named entries) from their remotes. [Details below](#lunar-index). |
| `lunar index bless [<id>…]` | Add a row to `derived/<id>.toml` for each release of `vendors/<id>.toml` that has none, read from its remote. [Details below](#lunar-index). |
| `lunar index update` | Fetch the main branch of each index that the project reads into the index cache of lunar's user: the official index `lunar`, then the `index` entries of `lunar.toml`; outside a project the official one only. [Details below](#reading-the-indexes). |
| `lunar index list` | List the indexes that the project reads with the commit in the cache and when it was fetched; fetches nothing. [Details below](#reading-the-indexes). |
| `lunar vendor search [<word>…] [--offline]` | Search the indexes for vendors; every word must be part of the vendor's ID, name, description, or the name or a command of one of its plugins. Works outside a project. [Details below](#reading-the-indexes). |
| `lunar vendor info <[index/]id> [--offline]` | Show a vendor of the indexes: URL, owners, releases and what the latest usable release requires and provides. Works outside a project. [Details below](#reading-the-indexes). |
| `lunar vendor add <[index/]id>[@<tag>]… [--local <dir>] [--allow-yanked] [--global]` | Add vendors from the indexes: choose each release, add the vendors without features that their hard `requires` need, fetch and check each release against its index, lock the new vendors only through the trust check, write `lunar.toml` and check out the new clones. [Details below](#adding-vendors). With `--global` it installs the command plugins of a vendor of the official index for lunar's user instead; `--local` conflicts with it ([Global install](#global-install)). |
| `lunar vendor update [<id>…] [--tag <tag>] [--allow-yanked] [--global]` | Move entries with `tag` that an index lists to another release: print the differences of their plugins, add what a new release hard-requires, fetch and check each release, lock the changed vendors only through the trust check and write `lunar.toml`; existing clones are not checked out. [Details below](#updating-and-removing-vendors). With `--global` it moves the global vendors instead ([Global install](#global-install)). |
| `lunar vendor remove <id> [--global]` | Remove a vendor from `lunar.toml` and its rows from `lunar.lock`, unless another listed vendor hard-requires it; its clone and `trust.toml` stay. [Details below](#updating-and-removing-vendors). With `--global` it removes a global vendor instead ([Global install](#global-install)). |
| `lunar plugin search [<word>…] [--offline]` | Search the plugins of the vendors in the indexes. Works outside a project. [Details below](#reading-the-indexes). |
| `lunar vendor list [--tree] [--vendor <id>] [--vendor-dir [<id>=]<dir>]` | List all features in the local clone's work tree (or `--vendor-dir`), including ID, `modes`, `branches`, and aliases. `--vendor <id>` reads another repository with features of `lunar.toml` (an entry without `ref`) instead of lunar's: its local clone, or `--vendor-dir` (`<dir>` or `<id>=<dir>`); `--vendor-dir <id>=<dir>` alone selects `<id>` too ([vendor.md](spec/vendor.md#several-repositories-with-features)). `--tree` groups features by directory and shows the `title` from `subsystem.toml` on each directory row (the file and its `title` are optional; without a `title` the directory name is the title). |
| `lunar vendor check [ID…] [--source <source>] [--vendor <id>] [--vendor-dir [<id>=]<dir>]` | Check feature definitions in the local clone's work tree (or `--vendor-dir`), of lunar's repository or the one `--vendor` selects. Beside other repositories with features, the check always composes its tree with them at their locked commits; a repository that cannot be read there is an `N-UNCHECKED` note on `lunar.lock`, and the check goes on without what needs it. An entry whose kind cannot be read at its locked commit is such a note too beside another repository with features, and nothing with lunar's repository the only one known. With no ID, check the whole repository, including the root `vendor.toml`, and report issues in that file as `E-VENDOR`. IDs can also be aliases; they name features of the selected repository, and a feature of another repository is refused with the `--vendor` that checks it. Print one line per issue as `<code> <level> <file>[:<line>] <message>`; under an issue with a line, the text output quotes that line of the file as rustc does (`  12 | text`, with a `^` line under the column when it is known), indented so that every issue line still starts with its code. When four or more issues have the same code, level and message (digits aside), the text output prints the first and `  + <n> more with the same code and message (-v lists them)`; `-v` prints them all. See [Feature format](reference/features.md) for the check codes. With `--source`, check kernel symbols against the source's commit locked in `lunar.lock` (read the git objects that `lunar fetch` left in `LUNAR_HOME/cache/git/` directly, without a checkout or network access). Report `N-UNCHECKED` if the commit is unavailable. Exit with 4 if there are errors or 0 if there are only warnings and notes. `--json` outputs `{ "schema_version": 1, "features": [{ "id", "problems": [{ "code", "level", "file", "line"?, "message" }] }] }` and puts issues that do not belong to any feature under `"id": ""`. Also checks requires cycles and handwritten requires/optional/corequires feature dependencies (W-DEP), the dependency convention between features (W-DEP-DUP, E-SRC-CFGREF, E-OEM-LEAK, W-HDR-XFEAT, W-RUST-XFEAT), and counts C/Rust restricted hook registrations. |
| `lunar vendor bless [ID…] [--vendor <id>] [--vendor-dir [<id>=]<dir>] [--renew ID…]` | Rewrite the goldens that the sources determine in the local clone's work tree (or `--vendor-dir`), for review in the diff: the `unsafe` budget entries in the owning vendor's `allow/` each feature's `abi/crc-pins.txt` and `abi/surface.txt`. With no ID and no `--renew`, every feature; a named feature of another repository is refused with the `--vendor` that blesses it. `--renew` sets today as the review date of the named features' CRC pins, and blesses them. Writes nothing when a scan is incomplete, an entry needs a hand-written reason, a golden does not parse as the check reads it or a file to write lies below a symbolic link; writes only the files that change; the tree must be the top of a git working tree. See [Inspection commands](spec/commands.md#lunar-vendor-bless). |
| `lunar vendor render <ID\|alias> [--vendor <id>] [--vendor-dir [<id>=]<dir>] [--mode builtin\|module] [--with <ID>]...` | Print the files generated for a feature (`Kconfig` and `Kbuild` for built-in mode, or `Kbuild` with a `<version macros>` placeholder for module mode; when the feature runs bindgen (it has Rust sources and `ffi/bindings.h`), also `ffi_bindings.rs` in the FFI boundary of the bindgen header, which includes the bindgen output). With `[general] generate_modinfo`, also print the modinfo section appended to the source file. Precede each file with `==> <path> <==` and the appended section with `==> <path> (appended) <==`. See [Generating features (`build/manifest/render.rs`)](reference/features.md#generating-features-buildmanifestrenderrs) for `generated` in `build.toml [flags]` (source files the build tool writes to the staging directory) and `kbuild_extra` (Kbuild lines appended verbatim at the end, which cannot add objects). `--with <ID>` (repeatable) renders a host with the contribution lines of a feature that contributes to it and, in built-in mode, also prints that feature's Kconfig at `lunar/<host>/contrib/<ID>/Kconfig`; a contributor rendered alone prints only that Kconfig, and in module mode is an error. Exit with 1 on error, also when a `--with` feature does not contribute to the host; an error in selecting a repository that `--vendor` or `--vendor-dir <id>=<dir>` names, and beside another repository with features an error in reading it with the others, keeps its code, hint and next commands, and exits with 4 when it is a configuration error. Builtin Kconfig automatically merges and deduplicates requires target enable dependencies and optional `TARGET || !TARGET` guards. |
| `lunar device list [--json]` | List all device models with their SoC, OEM, and the status and source of each branch. `--json` is a global option and includes `schema_version = 1` in the output. |
| `lunar device show <device> <branch> [--resolved] [--json]` | Show the raw contents of the SoC, OEM, and device layers (`boards/`, [Board layers](reference/boards.md)), then the OEM OS version and stock layers of each stock file. `--resolved` shows the merged result once per stock file (features in build order with their `config` and `params` values, `defconfig`, `vendor_slots`, the layers' `cmdline`, `module_load`, and `relations`) with the source layer for each item; the JSON has the first merge at the top level with its `stock` (the top-level `module_sets` stay those of every stock file) and the others in `other_stocks`. A warning only some merges give names those stock files; if a merge fails, the others are still shown and the command fails. This command merges names as written without reading the vendor repository or expanding aliases. See `lunar profile show --resolved` or `lunar device gaps` for results merged by ID. `--json` is a global option and includes `schema_version = 1` in the output. |
| `lunar device gaps <device> <branch> [--apply-check] [--strict] [--kernel-dir <dir>] [--vendor-dir [<id>=]<dir>] [--profile <name>] [--json]` | Report gaps for G-* checks covering features and branches, patches (`git apply --check` with `--apply-check`), kernel symbols, vendor hook declarations, module sets, `[stock] replaces`, the rvh callback limit, reserved field conflicts, and other items. Each item reports `ok` / `gap` / `unchecked`. See [Board layers](reference/boards.md) for check codes. Use `--kernel-dir` or the locked commit in `LUNAR_HOME/cache/git/` for the local source tree and read module sets from `LUNAR_HOME/modules/`. Report `unchecked` when an input is missing. If exactly one profile in `profiles/` has `device = "<device>"` and a `source` matching the branch's source, automatically merge it as the profile layer (including `features`, `exclude`, `config`, and the keys of plugins, which the build hooks read as in a build), with the OEM OS version and stock layers its `stock` selects. `--profile <name>` selects a profile and reports an error if it omits this device or its source differs. With no matching profile or multiple matches, merge the board layers once per stock file of the device, each with its own module set (items the merges share are reported once; an item only some give ends its reason with `(stock <id>)`). The `G-PROFILE` item (status `ok`, description starting with `note:`) explains why. Exit with 4 if there are gaps (`unchecked` also counts with `--strict`), 1 on tool errors, or 0 otherwise. `--json` (a global option) outputs `{ "schema_version": 1, "device", "branch", "source", "items": [{ "code", "subject", "status", "reason", "layer"? }] }`. |
| `lunar config show [--resolved] [--json]` | Print `lunar.toml` as written. `--resolved` lists every value the commands use as a dotted key with where it comes from: `default` (lunar's default for a key `lunar.toml` leaves out, [lunar.toml](reference/project.md#lunartoml)), `lunar.toml`, `environment` (`LUNAR_HOME`) or `command line` (`--home`, `--runner`). Arrays of tables (`vendor`, `external`, `devices`) are one value, summarized in the text output. `--json` includes `schema_version = 1`. |
| `lunar lock --tool [--json]` | Pin the running lunar in `lunar.lock [lunar]`: its Cargo `version`, the build repository `commit` it was compiled from, which also pins the defaults and templates compiled into it, and `url`, the build repository (`[tool] url` in `lunar.toml`, else lunar's own). Refuses a lunar compiled outside a git checkout or with modified tool files (`lock.tool_unpinnable`). Every command that loads the project then compares the running lunar with the pin (`lock.tool_mismatch`). No other command writes `[lunar]`. `--json` outputs `version`, `commit`, `previous` and `changed`. |
| `lunar tool install [--commit <sha>]` | Build the lunar that `lunar.lock [lunar]` pins (or the full 40-digit `--commit`) from its build repository into `.lunar/tool/<commit>/bin/lunar` of the project and record it in `$XDG_DATA_HOME/lunar/installed.toml`. A build repository other than lunar's own needs `plugins = "host"` in `trust.toml`. Every run builds from scratch and takes several minutes. Progress goes to stderr; `--json` outputs `url`, `commit`, `binary`, `sha256`, `pinned` and `record`. Errors in what it reads come before anything is fetched (`config.invalid`, `trust.invalid`, `trust.unconfirmed`, exit 4); a failure to fetch, check, build or record is `tool.install_failed` (exit 1). It does not check the tool pin ([spec/commands.md](spec/commands.md), [spec/trust.md](spec/trust.md)). |
| `lunar tool list [--json]` | List the lunars installed in this project: per commit the binary, the build repository of its record, whether `lunar.lock` pins it, whether the record has it, whether the binary passes the check, and the problem when it does not. Text output is the table `COMMIT PINNED RECORDED VERIFIED PROBLEM`. It does not check the tool pin. |
| `lunar fmt [--check] [PATH...]` | Format TOML files as `scripts/fmt.sh` of the build repository does: the lunar style fix, `tombi format --offline`, the lunar style fix again; the exclusions of `tombi.toml` and `.lunar-style.toml` apply. Without PATH it takes the project's TOML files (tracked and untracked, not ignored) and the project root must have a `tombi.toml`; with PATHs it takes those files and directories and needs no project. `--check` writes nothing and prints `Would reformat: <path>` for each file it would change; exit 3 when there is one, 4 without a `tombi.toml` or a project, 127 when `tombi` (or, without PATH, git) is missing. It never loads `lunar.lock` and does not check the tool pin ([spec/commands.md](spec/commands.md)). |
| `lunar trust list [--json]` | List every source that needs trust: the `vendor`, `external` and `devices` entries of `lunar.toml` and of `lunar.lock`, the URLs of the project's own `sources/*.toml` and `toolchains.toml`, the lock's toolchain repositories, a build repository of lunar other than lunar's own (`[tool] url`, `[lunar] url`), `[ak3] repo` and `[qemu] busybox_url` when they are not lunar's defaults, and the lock's plugins of vendors (a vendor without features is listed as a `vendor`).<br>Each source shows its kind, normalized URL, `from`, where it is written, whether `trust.toml` has it, its plugin level (followed by `, features` when the entry has `features = true`) and a plugin's permission ([spec/trust.md](spec/trust.md)). `--json` includes `schema_version = 1` and gives each entry of `trust.toml` with `features` (docs/en/spec/commands.md). |
| `lunar trust add <url> [--plugins none\|sandbox\|network\|host] [--features] [--json]` | Trust one source: store its normalized URL in `trust.toml` (`git@github.com:Org/Repo.git` becomes `github.com/Org/Repo`), or give a trusted one the level of `--plugins` (the most a plugin from that repository may do; default `none`). `--features` also writes `features = true`, which a repository with features (one that puts code into the kernel build) needs, after it checks that each commit `lunar.lock` locks for such a repository at that URL is on the `main` branch of the URL; a commit that is not, or cannot be checked, stops it with `trust.unconfirmed` and nothing is written, and so does a `lunar.lock` whose rows at that URL changed between the check and the write. Running it is the confirmation. `host` is shown as `host (not isolated)`, and granting `network` or `host` prints a `note:` that says what the level reaches ([spec/trust.md](spec/trust.md#repositories-with-features)). |
| `lunar trust init [--json]` | Write `trust.toml` with every source that `lunar trust list` shows: in a terminal it lists them and asks once `[y/N]`; without one (or with `--json`) it writes them and prints the list, the command itself being the confirmation. A repository whose plugins `lunar.lock` locks gets the level they need, and a repository with features at its locked commit gets `features = true` once that commit is checked on the `main` branch of its URL (this needs the network); a commit that is not there or cannot be checked, or a vendor whose kind cannot be read, leaves the flag out with a `note:` naming `lunar trust add '<url>' --features`. Refuses when the file exists (`trust.exists`). |
| `lunar profile list [--json]` | List the profiles of the project (`profiles/*.toml`, subdirectories included) with their source, device and the profile each extends, without resolving them. JSON: `profiles` (`name`, `source`, `device`, `extends`); see `docs/en/spec/commands.md`. |
| `lunar profile show <profile> [--resolved] [--origin] [--vendor-dir [<id>=]<dir>] [--json]` | Show the profile. `--resolved` shows the final feature IDs the build uses in build order (after merging the device layers, resolving aliases, and adding the features that the plan hooks of plugins select) with the `config` and `params` values the layers and the configure hooks give them, the config fragment lines, the modules the build expects not to load (`modules_not_loaded`), the merged kernel command line, and the module groups the board layers select (`module_groups`: where each is, who builds it, its merged config and the modules not to build; [Board layers](reference/boards.md)), with the source layer for each item. `--origin` implies `--resolved` and adds the board file line of each item (`file:line`; in JSON `file_line`, or `line` for a value or command line parameter; docs/en/spec/commands.md). Merge device layers and the profile by feature ID (an ID in one layer and its alias in another identify the same feature, and an alias in `exclude` removes that ID). If the profile also lists a feature selected by a device layer, use the mode specified by the profile. A profile with `device` can also specify `exclude = ["<feature ID>", …]` ([Profiles](reference/profiles.md), §5.8). This command needs no build or kernel source. It reads vendor data the same way as `lunar build` (locked commits or `--vendor-dir`), and marks a feature of a repository other than lunar's with `repository <id>` (`repository` in JSON). Use `--json` (a global option that includes `schema_version = 1` in the output) to compare a profile before and after connecting it to a device description. Resolved plans validate final enable values and builtin/module relations (E-REL), warn on selected-but-off features (W-OFF), note stock stand-ins (N-STOCK), and stably sort requires + optional + after dependencies. Only active optional targets contribute ordering edges. Builtin sources may omit inactive optional providers; an active builtin consumer still requires an active provider to be builtin, with generated Kconfig `TARGET || !TARGET` guards. A module requires/optional source or either corequires source form may use the stock modules an inactive target replaces; builtin requires still needs an active builtin target. Module optional retains requires membership because out-of-tree modules keep stock hard imports, except for a target whose `support.modes` is exactly `["builtin"]` and that replaces no stock module: no stock module provides it and a module source reaches it only while it is built in, so a module source may omit it while it is inactive. OEM and OEM OS version branch relations add requires/conflicts constraints with layer provenance; Xiaomi android16-6.12 requires the four builtin platform providers for builtin WALT. |
| `lunar mcp` | Serve lunar to an AI agent over MCP on stdin and stdout (Linux, `mcp` cargo feature, on by default): the inspection tools `project`, `plan`, `explain`, `profile`, `features`, `feature_check`, `device`, `device_gaps` and `render`; `check`, `build`, `verify_qemu`, `kmi_check` and `package` as jobs; and `plugin_<command>` for the commands that locked sandbox plugins offer in `[mcp.<command>]`; and, only for a client that can ask the user (elicitation), `publish` (an export only after the user agrees), `clean`, `trust_add` (one URL, plugin level `none` or `sandbox`) and `lock`, each after the user agrees to that call. Results are summaries of lunar's JSON documents. The global options are passed to every lunar it runs; the tools that write run it with `--locked`, except `lock`, and `check` with `vendor_dir` leaves out the format section, which would run that working tree's `scripts/fmt.sh` on the host. Without the user's agreement it changes no tracked file of the project and never writes `lunar.lock`; see `docs/en/spec/mcp.md`. |
| `python3 scripts/check-profile-plans.py --vendor-dir <dir> [--project <dir>] [--lunar <binary>] [--report <file>]` | Check all profiles and applicable device layers of the project (`--project`, default the current directory) through resolved planning without building a kernel (Python 3.11+). Profiles in subdirectories are named by their path (`test/<name>`), and `extends` is followed for the source, device and stock firmware. Two pairs are expected negative cases: the popsicle/backport sysfs/SFI conflict, and forceload with aurora (aurora's 6.1 layer swaps modules, which the unsafe `force_module_load` key rules out); other failures are fatal. Build the CLI first with `source scripts/env.sh` and `cargo build --locked -p lunar-cli`. The CI of the configuration repository runs it. |
| `lunar build <profile> [[--channel <name>] [--day-number <N>]\|--version <v>] [--keep-work] [--jobs <N\|auto\|half\|all>] [--vendor-dir [<id>=]<dir>] [--no-qemu\|--require-qemu] [--bless]` | Build a profile. Prepare the toolchain and source according to the lock file (automatically fetch missing source and build a missing baseline first). If the profile has features, get their source from the locked vendor commit (`git archive`) or `--vendor-dir` (the work tree, with `dirty = true` recorded in the repository's row of `vendors` in `build.json`). Each repository with features is staged in its own directory, and `--vendor-dir` can be given once per repository: `--vendor-dir <dir>` for lunar's, `--vendor-dir <id>=<dir>` for another one ([vendor.md](spec/vendor.md#several-repositories-with-features)). Copy the features into the work tree, hook them up, and apply patches. In the runner, configure the kernel, verify the configuration, and build Image (also build, strip, and sign modules if any features use module mode). The objects of the features that use the lunar crates are checked after the first Image and before each module is stripped: the plugin of the Rust runtime reads copies of them in its `inspect` stage and lunar judges what it reports ([The inspect stage](reference/plugins.md#the-inspect-stage)). Save artifacts in `LUNAR_HOME/dist/<build-id>/` (`Image`, `modules/*.ko`, `vmlinux.symvers`, `System.map`, `.config`, `kernel.release`, `logs/`, `build.json`, `kmi.json`, and `cmdline.txt` when the board layers or the features' `params` add parameters to the stock kernel command line: one line, also recorded as `cmdline` in `build.json`, for the command line of the boot image header, since no build writes it into an image; a value with `' " \ $ ; | &`, a backquote or a character that is not printable ASCII fails the build with `E-BOOT-CMDLINE` before anything is built). If the profile has `[package.ak3]` and the KMI check passes, also create an AK3 package, record `package` in `build.json`, and print the package information at the end. `--channel <name>` picks the release channel of `[release] channels` in `lunar.toml` whose template gives `uname -r` (default `nightly`; a channel with `external = true`, like a release or beta `--version`, refuses private features; `--version` keeps the product-version format instead; a channel build's version in `/sys/kernel/lunar/version` and `build.json` is its rendered template, see [Kernel version string (uname -r)](reference/versions.md#kernel-version-string-uname--r)). `--day-number <N>` (from 1) gives `{n}` of the channel's template instead of reading the release tags, for example when the public repository cannot be read; a channel whose template has no `{n}` refuses it (`release.day_number_unused`). The product version, which the build ID `<profile>-<product version>-<UTC time>` and the package name use, defaults to `nightly.<current UTC date>`. Run the KMI check automatically at the end, including module checks. If the profile turns on an unsafe key ([Unsafe keys](reference/plugins.md#unsafe-keys)), print a warning at the start and end of the build and record the keys in `build.json` under `unsafe`, `unsafe_effects` and `unsafe_keys`. Run the build hooks of plugins ([Build hooks](reference/plugins.md#build-hooks)): the plan hooks select features, the configure hooks set their options and report the modules the build expects not to load (our vendor's module blocklist plugin selects `core/blocklist` and keeps the modules of the profile's `[modules] block / block_lists` and of the builtin features' `[stock] replaces` from loading). Record those modules and the source of each name under `expect.modules_not_loaded` and each hook's record under `plugins.<name>.<stage>` in `build.json`, and print the modules at the end. If the profile specifies `device` and the device layers' `module_groups` select groups that lunar builds (`built_by = lunar`; a group that the scripts build, `built_by = scripts`, docs/en/spec/group.md, is never fetched or built by `lunar build`), the build embeds their modules in Image, supported only on android14-6.1 and refused while an unsafe key is on. The allowlisted stock images are those of the module sets of the profile's device and stock (`<device>-<stock>`; there is no flag for them). During initial build planning lunar fetches the groups' external entries according to `lunar.lock`, and requires one selected builtin feature that takes the blobs (`core/module_swap`) and the embed plugin that it names. After the first Image build it builds the msm tree (or gets it from the cache) and the group members, signs and compresses them with this build's key, runs the embed plugin ([The embed stage](reference/plugins.md#the-embed-stage)), which checks the members against the module sets and writes the table, rebuilds Image incrementally, and records the blobs under `embedded` and the groups under `module_groups` in `build.json` and in `logs/module-groups.json` ([Module swap (android14-6.1)](reference/build.md#module-swap-android14-61), [Vendor module groups (`module_groups`)](reference/build.md#vendor-module-groups-module_groups)). Profiles without `device` leave external entries untouched. At the end (after the KMI check and packaging), boot the new Image once in QEMU by default and record the result under `qemu_boot` in `build.json`. `--no-qemu` or `[qemu] boot_after_build = false` in `lunar.toml` disables the boot check. `--require-qemu` fails the build if the check cannot run (for example, if the host runner lacks QEMU). A failed boot check exits with 3 (KMI failure takes precedence with 2). The build still generates artifacts and AK3 packages as usual. After make, the build derives the kernel types of each feature that runs bindgen and fails with `E-BINDGEN` when they differ from its `abi/kernel-types.txt`; `--bless` (which needs `--vendor-dir` at the top of a vendor working tree and excludes `--plan`) writes the derived lines into that working tree instead, once at the end of the build (also after a failure, when the build's error stays), and lists the files under `blessed` in the `--json` document; when a golden of a repository without a working tree would change, it writes none ([Kernel types](reference/features.md#kernel-types-abikernel-typestxt)). |
| `lunar build <profile> --plan [[--channel <name>] [--day-number <N>]\|--version <v>] [--until <step>] [--vendor-dir [<id>=]<dir>]` | Print what the build would use and do without fetching sources or compiling: vendors and their commits, features in build order with their vendor (and, for a repository other than lunar's, `repository`), patches and the kernel files they touch (and files that several patches touch), module groups, the release channel and the uname suffix, and steps. Plan-time errors are the build's own. See `docs/en/spec/commands.md`. |
| `lunar explain <subject> [--kind feature\|symbol\|module\|code] [--profile <name>] [--vendor-dir [<id>=]<dir>]` | Explain where a feature, Kconfig symbol or module comes from (vendor, definition, derived values, relations, features and layer lines that name it; for a feature of a repository other than lunar's, that repository) and, with `--profile`, whether and why a build of that profile has it. `lunar explain <code> --kind code` explains the code of a finding: its class, default level, level now and how to adjust it. See `docs/en/spec/commands.md`. |
| `lunar check --all [--strict] [--offline] [--only <section>]… [--vendor-dir [<id>=]<dir>]…` | Run every check that needs no kernel build (sections `vendor`, `lock`, `profiles`, `devices`, `format`, `allow`, `pins`, `index`) and report all problems in one shape; `--json` for agents. `--vendor-dir` can be given once per repository with features; with several repositories, `vendor` has one item per repository and a `repositories` item composes them. Exit 4 when a section fails. `--strict` makes every lint an error and also fails sections that could not run (except `index`, which reads the index cache of lunar's user). See `docs/en/spec/commands.md`. |
| `lunar allow list [--permanent] [--expiring <days>] [--vendor-dir [<id>=]<dir>]…` | List the exemption, budget, skip and KMI pin entries of the `allow/` directories of the project and the vendors of every repository with features (`--vendor-dir` once per repository), with their expiry and problems (`docs/en/spec/allow.md`). Read-only. |
| `lunar allow diff --base <rev> [--vendor <id>] [--vendor-dir [<id>=]<dir>]` | Compare the entries of `allow/` (the project's, or every vendor's of the selected repository with `--vendor` or `--vendor-dir`) with a git revision, as Markdown tables of the changes that loosen and that tighten a check; CI puts it into the job summary. Read-only; exit code 0 whatever the changes, 1 when `<rev>` is not a revision. |
| `lunar publish <vendor\|lunar\|plugins> (--out <dir>\|--list)` | Scan and export public snapshots. The official plugin reads the selected source's `publish.toml`. `--list` prints the export inventory without writing it. With `--out`, lunar installs the tree only when the export passes. See the [official plugins README](https://github.com/Lunation-Studio/lunarkernel_plugins_oss#readme). |
| `lunar kmi check <build-id> [--baseline <dir>]` | Rerun the KMI check on `dist/<build-id>/` (official CRCs, baseline, symbol table, and module checks for `modules/*.ko`) and write `kmi.json`. It also compares the `[boot] binds` that `build.json` records with the aliases of the built modules (an `E-BIND` error, an alias `binds` does not list, fails the check; an ID without an alias is an `N-BIND` note), and fails again on the error-level `E-STOCK-SYMBOL` findings of the module builds that `build.json` records. The baseline defaults to the one matching the build's tag and toolchain. |
| `lunar modules extract <input…> --name <module-set> [--device <codename>] [--firmware <version>] [--flavor gki\|ogki] [--system-dlkm-release <dir-name>] [--force]` | Extract a stock module set from boot / vendor_boot / vendor_dlkm / system_dlkm images (identified by magic number) or unpacked directories, plus an optional dtbo image. Write `LUNAR_HOME/modules/<module-set>/{vendor_boot,vendor_dlkm,system_dlkm}/` and `meta.toml` (kernel version string, KMI, each source, each file's sha256, the stock build fingerprint, kernel command line, bootconfig and device tree summary, and other metadata). Unpack erofs / ext4 in the runner (use `fsck.erofs` / `debugfs` in the container, or require them in the host PATH for the host runner). Specify unrecognized inputs as `<partition>=<path>`. |
| `lunar modules extract --ota <URL> --name <module-set> [--refresh] [--device <codename>] [--firmware <version>] …` | Fetch boot / vendor_boot / vendor_dlkm / system_dlkm / dtbo from an official full OTA package over the network (use HTTP Range to download only these partitions and cache them in `LUNAR_HOME/cache/ota/`), then extract them as described above. If `--device` or `--firmware` is omitted, use dlkm's `build.prop`, the version in the OTA filename, and OTA metadata in that order (see the design document §16.1 for the order). `meta.toml` records where these values came from and the OTA URL and filename. |
| `lunar ota list <URL>` / `lunar ota fetch <URL> [<partition>…] [--output <dir>] [--refresh]` | List the OTA partitions and the download size for each (without downloading partition data) / download and reconstruct the specified partitions (verify sha256 for each operation and for the whole partition), defaulting to boot, vendor_boot, vendor_dlkm and system_dlkm. |
| `lunar modules list` / `lunar modules show <module-set>` | List local module sets / print a `meta.toml` summary. |
| `lunar modules compare --ours <PATH>… --stock <DIR>… [--replace <NAME,…>] [--symvers <FILE>] [--vendor-base 0x1440]` | Statically compare replacement modules (our `.ko` files or `vmlinux` with the replacements built in) against the stock module set. Check export/import CRCs in both directions, kCFI type hashes at function prefixes and indirect call sites, and vendor data offsets using a heuristic. Exit with 3 if any CRC or kCFI checks find mismatches. Report offset differences only. Supports `--json`. See [Replacement module comparison](reference/validation.md#replacement-module-comparison). |
| `lunar modules pack <module-set> [--output <file>]` | Create a reproducible `<module-set>.tar.gz` (sorted entries with fixed timestamps and permissions) and print its sha256 and size. |
| `lunar modules import <archive> [--sha256 <value>] [--force]` | Verify the archive, reject path traversal and links, check each file against `meta.toml`, and extract to `LUNAR_HOME/modules/<module-set>/`. |
| `lunar modules qemu-skip <module-set> list\|add <module> --reason <text>\|remove <module>` | List the `qemu_skip` entries `lunar verify qemu --modules` uses, with `reviewed` and where they come from / add or remove one in the installed `meta.toml`. A module set that a device data repository provides fails with `moduleset.data_repo` and names the file to edit there ([spec/devices.md](spec/devices.md#qemu_skip)). |
| `lunar devices lock` / `lunar devices show` / `lunar devices fetch [--profile <profile>]...` | Resolve each `devices` entry's `ref` in `lunar.toml` and replace the `devices` table of `lunar.lock` (trust check as for every lock write) / list the device data repositories, their locked commits, whether they are fetched, and their module sets with `matches`, `differs` or `missing` (no network) / fetch the locked commits (metadata only) into `LUNAR_HOME/cache/devices/`, then download, verify and import the module sets of the named profiles (or of every device) that are missing or differ. A failed download is a warning, `failed` in the JSON, and exit 0 ([spec/devices.md](spec/devices.md)). |
| `lunar verify static --modules <module-set> <BUILD>\|--stg <source>@<tag>\|--symvers <file> [--kmi <branch:generation>] [--flavor <line>] [--kernel-blocklist <name,…>] [--ignore-kmi] [--swap [<dir>]]` | Run static checks by simulating loads in `modules.load` order for vendor_boot, system_dlkm, and vendor_dlkm. Check against a build in `dist/` (build id or profile name), the official `abi_gki_aarch64.stg` (downloaded once and cached), or a symvers file. In build mode, write `dist/<id>/verify/static-<module-set>.json` and automatically read the modules that build expects not to load (`expect.modules_not_loaded` of its `build.json`) as the kernel-side blocklist. `--kernel-blocklist` appends names to that list (with `cli` as the source). If a module name matches, the load call succeeds without loading anything. Report `blocked`, skip checks for that module, and provide no exports from it. `--swap` repeats the simulation with `<member>.ko` files from the directory replacing modules of the same name (if no directory is given, use the group members in the build's `dist/<id>/module-groups/`). Report an error if a replacement name is absent from the module set. Exit with 3 if any group member fails or if a module outside the group has a different result ([Vendor module groups (`module_groups`)](reference/build.md#vendor-module-groups-module_groups)). Exit code 3 means a module in `modules.load` failed to load, and 4 means a flavor / KMI mismatch. |
| `lunar verify qemu <BUILD> [--modules <module-set> [--all] [--ignore-kmi]] [--timeout <seconds>] [--jobs <N\|auto\|half\|all>]` | Boot the built Image in QEMU (arm64 `virt`, software emulation). busybox init prints `uname -r`, `/sys/kernel/lunar/*` (including `module_blocklist`), and insmod results for features in module mode, each module loaded after the feature modules that its `depends=` names. Compare them against `build.json`. With `--modules`, also insmod the stock modules from the module set in `verify static` order. Report a result for each module (loaded / blocked / rejected / init-failed / crashed / skipped / not-run) and compare it with the static check. After a crash, reboot and resume with the next module. Skip the modules that the module set's `qemu_skip` names (from its device data repository when one provides it, [spec/devices.md](spec/devices.md#qemu_skip)). Run in the container runner by default (`--network=none`). The host runner requires `qemu-system-aarch64`. Write `dist/<id>/verify/qemu-boot.json` (or `qemu-<module-set>.json`) and the corresponding `.log`. Exit code 3 means the check failed, 4 means invalid arguments or a missing build, and 1 means QEMU could not start. The default timeout is 120 seconds. |
| `lunar plugin list` / `lunar plugin show <name>` | List the project's plugins (`[plugins] paths` in `lunar.toml`, defaults to `plugins/`), and the plugins that each vendor's `vendor.toml` declares at its locked commit (the vendors without features of `lunar.toml` too), in a table of the name, version, whether the entry point was found (`cargo:<package>`: once it is built), the permission (`sandbox`, `network` or `host (not isolated)`), who brings it (`from`: `project` or `vendor:<id>`; with `(not locked)` when `lunar.lock` does not lock it as declared; a vendor plugin with the name of a project plugin is overridden, with a `note:` line) and `description`; `--json` adds the entry point (`bin:<name>` / `exec:<path>` / `cargo:<package>`), the commands, the files it reads and the directory (for a vendor plugin, which is extracted only for the command, its directory in the repository and the locked commit, `<path> at <commit>`) / print `plugin.toml` (with its commands and reads) under its path, the path of the entry point, the permission and `from`. An entry point inside such a plugin directory (an `exec` entry) is shown in the same `<path> at <commit>` form; a `bin` entry found next to lunar or in `PATH`, a built Cargo binary and every path of a project plugin are shown as their real paths. A plugin without `[entry]` only registers profile keys ([Profile keys](reference/plugins.md#profile-keys)): its entry is `-`, FOUND is `-`, its permission is `none (registers keys only)`, and `lunar plugin run` refuses it. `--json` lists each plugin's `keys` and `table`, and `plugin show` prints the `plugin.toml` that holds them. lunar has no plugins of its own ([Build pipeline plugins](reference/plugins.md)). Both also cover the global plugins: `plugin list` has a second section for them (outside a project it has only that), and `plugin show` looks at the project's plugins first and then at the global ones ([Global install](#global-install)). |
| `lunar plugin fetch [--vendor-dir [<id>=]<dir>]… [--global] [--json]` | Fetch the Cargo dependencies of the locked Rust plugins of vendors with `cargo fetch --locked`, each at its locked commit. A Rust plugin of `lunar` is fetched by its own permission. All the Rust plugins of a vendor without features are fetched on the host when that vendor has an effective host plugin with a `cargo` entry (no project plugin overrides it) that `lunar.lock` locks as declared, otherwise in the network sandbox. It fetches no git repository, and no other command uses the network for a plugin. With `--vendor-dir <dir>` (once per repository with features) it fetches instead the Rust plugins with hooks that each vendor working tree declares, by their own `Cargo.lock`, as a build with `--vendor-dir` runs them (`lunar-rust` needs this before `lunar check --all --vendor-dir <dir>`). A plugin that fails (not locked as declared, cannot be extracted, or its dependencies cannot be fetched) is reported with a warning and the others go on; the exit code is then 1. Print PLUGIN, FROM, COMMIT and CARGO; `--json` prints `schema_version` 2 and `vendor_plugins` (`name`, `from`, `path`, `commit`, `cargo`, `error`; [spec/commands.md](spec/commands.md)). `--global` (it conflicts with `--vendor-dir`) fetches instead for the global Rust plugins, always in the network sandbox ([Global install](#global-install)). |
| `lunar plugin new <name> [--rust]` | Write a new plugin of the project from lunar's templates into the first directory of `[plugins] paths` (default `plugins/`): a sandboxed plugin whose entry point, `run.sh`, checks that the build has a kernel Image, or with `--rust` a Cargo package on `lunar-plugin-api` whose binary is the entry point (`cargo build --release` in its directory first). Nothing that exists is replaced (`plugin.exists`). See [Writing your first plugin](guide/plugins.md). |
| `lunar plugin run <name> <BUILD> [--no-sandbox] [--timeout <seconds>] [-- <args>…]` | Run a plugin on a build (protocol v1, [Build pipeline plugins](reference/plugins.md)). Start the entry point with `dist/<id>/plugins/<name>/<time>/` as the run directory: in a bubblewrap sandbox for the permissions `sandbox` (the default) and `network`, on the host for `host`; without a working `bwrap` a sandboxed plugin does not run (`plugin.sandbox_unavailable`, exit code 1), unless `--no-sandbox` runs it on the host: only when the probe finds that this host cannot sandbox, only from the command line, for a plugin of a vendor only with `plugins = "host"` for its repository in `trust.toml` and a locked commit that is on the `main` branch of the vendor's URL, with a warning on every run and `sandbox_skipped` in `run.json` ([Permission and sandbox](reference/plugins.md)); where `bwrap` works it changes nothing. Pass context through stdin and `context.json`, capture output in `run.log`, validate the plugin's `result.json`, and write `run.json`. Exit code 0 means pass or skip, 3 means failure, 4 means the plugin rejected the arguments or the configuration is invalid, and 1 covers other errors (the entry point crashed or ran out of time, the result is missing or invalid, or the exit code disagrees with the result). The entry point may run for `--timeout` seconds, else `timeout` of `plugin.toml`, else 3600; then lunar kills it and every process it started, and `run.json` records `timed_out` ([Timeout](reference/plugins.md)). Build a `bin` entry point first (`cargo build -p <name>`); the command looks for it in the same `target/` directory as `lunar` or on `PATH`. A `cargo` entry of a vendor plugin is built by the run itself, offline, with the plugin's isolation, from the dependencies that `lunar plugin fetch` fetched. Modes are `swap`, `writeback` and `zgroup` (zram memory-cgroup writeback; the host needs clang with an aarch64 target and `ld.lld`; [QEMU](reference/validation.md#qemu)). It refuses a global plugin, which only provides commands (`cli.argument_invalid`). |
| `lunar qemu run <BUILD> --section <file> [--file <source>[=<target>]]… [--cmdline <args>] [--extra-timeout <seconds>] [--defer-module <file>]… [--timeout <seconds>] [--jobs <N\|auto\|half\|all>] --out <dir>` | Run the same boot check as `verify qemu` (boot-only mode) for a plugin. Insert the section file verbatim into init after insmod of the feature modules and before reading `/sys/kernel/lunar/*`. `--file` places a file at `/plugin/<target>` in the initramfs. `--cmdline` appends arguments to the kernel command line. `--defer-module` names a feature module file that the boot check neither loads nor expects a result for; it stays at `/lib/modules/<file>` for the section to load. The section must omit prefixes reserved for core parsing (`LUNAR-BOOT`, `LUNAR-SYSFS`, `LUNAR-RESULT`, `LUNAR-DONE`, `LUNAR-PROBE`, `LUNAR-BEGIN`, `LUNAR-MEM`, `LUNAR-REPLAY`, `LUNAR-INSMOD`). Write the report to `<dir>/qemu.json` and the serial log to `<dir>/qemu.log`. This command never writes `verify/qemu-boot.*`. Exit codes match `verify qemu`. |
| `lunar clean [--work] [--dist] [--cache] [--all] [--dry-run]` | Remove work trees and temporary files / artifacts / caches (source, toolchains, baselines, ccache) / all of these (including container storage). Keep `lunar.lock` and the signing keys in `keys/`. `--dry-run` lists the paths it would remove with their sizes and removes nothing; `--json` prints `dry_run`, `removed` (each `path` and `bytes`), `kept` and `freed_bytes`, which in a dry run name what would go. Older lunars cached plugin repositories in `$LUNAR_HOME/cache/plugin-repos/` and `$LUNAR_HOME/plugin-cache/repo/`; nothing reads them now. `--cache` removes the first with the rest of `cache/`; delete the second by hand. |
| `lunar version next <gki\|ogki> [--channel stable\|beta\|nightly] [--date YYYY-MM-DD]` | Calculate the next version number from `releases/<line>/`. |
| `lunar version uname <profile> [[--channel <name>] [--day-number <N>]\|--version <v>] [--kernel-version x.y.z] [--build-sha sha]` | Calculate the kernel version string, `CONFIG_LOCALVERSION`, and make's `LOCALVERSION` of a build for a release channel (default `nightly`, rendered as `lunar build --plan` renders it, without recording `{x}`; `{commit}` is `--build-sha`, otherwise the HEAD of the project repository) or for a `--version`. JSON `version` is the rendered template of a channel; `channel` holds `name`, `external`, `template` and `uname`, `null` with `--version`. The release gate of external channels does not run; `lunar build --plan` runs it. When the profile writes keys that plugins register, the command reads the vendor index at the locked commit, because the suffix of an unsafe key comes from its plugin; a profile with `uname = { stock = ... }` that turns an unsafe key on is refused. |

**zram-stress settings.** To test a specific compressor, run `lunar plugin run zram-stress <BUILD> -- --algorithm zstd`. The optional `--algorithm <name>` writes to `/sys/block/zram0/comp_algorithm` before `disksize`. Algorithm names use ASCII letters, digits, underscores, and hyphens and do not start with a hyphen.

Repeat `--param <name>=<value>` to write `/sys/module/zram/parameters/<name>` before selecting the algorithm and setting `disksize`. Parameter names use ASCII letters, digits, and underscores. Values contain no whitespace. The last value for a repeated setting wins.

`--algorithm-params <line>` writes one line, such as `priority=0 level=4`, to `/sys/block/zram0/algorithm_params` after the algorithm and before `disksize`. The line can contain spaces but no newline. The `zram.algorithm_params` check records the line in `expected` and has no read-back, because the attribute is write-only. These options apply to the `swap` and `writeback` modes; `zgroup` mode rejects them.

In `result.json`, the `zram.algorithm` and `zram.param:<name>` checks record the requested setting in `expected` and the guest read-back in `actual`. The algorithm read-back is the bracketed entry of `comp_algorithm` after the write. Parameters are read after the run, with `actual` set to `null` when no value is available. A failed write or a missing or different algorithm selection fails the run. The kernel can normalize parameter values, so parameter checks use the write's exit status.

Exit codes are 0 for success, 1 for a runtime error, build failure, or failure to fetch upstream, 2 for a KMI check failure (including module check failures), 3 for a validation failure, and 4 for a configuration or argument error (including incorrect command-line usage) or a mismatch between the configuration and the upstream tree.

## `lunar index`

Commands for index repositories ([Index repositories](spec/index.md)). `check` and `bless` work on an
index repository: run them in its root directory, the one with `index.toml`; they load no project and
need no `lunar.toml`. Without `index.toml` in the current directory they stop with `index.invalid`.
`update` and `list` manage the index cache of lunar's user and are described with the commands that
search the indexes, in [Reading the indexes](#reading-the-indexes).

```sh
lunar index check [--base <rev>] [<id>...]
lunar index bless [<id>...]
```

`check` prints one line per problem, `<code> <level> <file> <message>`, and a summary line. It never
builds or runs anything from a vendor.

- `--base <rev>`: a commit of the index repository that passed the check, usually the base of a pull
  request. What it merged must stay, its `index.toml` decides which URLs are allowed, and only the
  releases it does not have are read from their remotes. A `<rev>` that names no commit is
  `cli.argument_invalid`. In CI, fetch the base commit first.
- `<id>`: entries whose releases are read from their remotes. Without `--base` that is every release
  of these entries and none when no entry is named; with `--base` only the new releases of these
  entries. An `<id>` that is not an entry is `index.not_found`.

The text output is, in this order: one line `read <id> <tag> <commit>` for each release read from a
remote, one problem line each, and the summary line.

```
read tools v1 0123456789abcdef0123456789abcdef01234567
E-INDEX error derived/stray.toml vendors/stray.toml does not exist; a derived file belongs to an entry
1 entries, 1 release(s) read: 1 error(s)
```

`bless` reads from their remotes the releases of the named entries (default: every entry) that have
no row in `derived/<id>.toml`, and adds a row for each. Rows that exist are kept byte for byte. It
writes nothing for an entry with a problem. The text output is one line `added <id> <tag> <commit>`
for each row added, one line `wrote <file>` for each file written, one line per problem, and the
summary line:

```
added tools v2 89abcdef0123456789abcdef0123456789abcdef
wrote derived/tools.toml
1 file(s) written, 1 row(s) added, 0 error(s); review the diff
```

Exit codes: 0 when no problem is an error; 4 when one is, also when a remote could not be reached
and for `index.invalid`, `index.not_found` and `cli.argument_invalid`. The JSON documents are in
[spec/commands.md](spec/commands.md#lunar-index-check-and-lunar-index-bless).

### Reading the indexes

```sh
lunar index update
lunar index list
lunar vendor search [<word>...] [--offline]
lunar vendor info <[index/]id> [--offline]
lunar plugin search [<word>...] [--offline]
```

These commands read indexes from the cache of lunar's user ([Reading indexes](spec/index.md#reading-indexes)).
In a project they read the official index `lunar`, then the `index` entries of `lunar.toml` in their
order; outside a project they read the official index only. In a project, `trust.toml` must list
the URL of each `index` entry, as it lists every other source.

- `index update` fetches the `main` branch of each index into the cache. It prints one line per
  index: its name, its URL, and the commit fetched with the number of entries, or why the index was
  not fetched or not read. Exit codes: 0 when every index was fetched and read; 4 when one was
  fetched but does not load (its `index.toml` is missing or broken); 1 when one could not be fetched.
- `index list` fetches nothing. It prints the table `NAME URL COMMIT FETCHED`, with `not fetched`
  for an index without a cache, and a line `index <name> is not read: <reason>` for each index that
  does not load. Exit code 0.
- `vendor search`, `vendor info` and `plugin search` fetch every index first, unless `--offline` is
  given. An index that cannot be fetched is read from its cache with a warning on stderr, and an
  entry of an index with a bad file is skipped with a warning.

`vendor search` lists the vendors that match every word; without words it lists every vendor. Each
line has the vendor as `<index>/<id>`, followed by `(listed)` when `lunar.toml` has a vendor entry
with its URL (whatever its ID), or `(ID taken)` when `lunar.toml` has a vendor entry with its ID for
another repository; its latest available release; its kind; and its description, or its name when
it has none:

```
lunar/lunar          v0.5.0  features  LunarKernel features
lunar/lunar-plugins  v0.2.0  plugins   Official lunar plugins
```

`vendor info` takes an ID, or `<index>/<id>` when two indexes give the ID to different repositories.
It shows the vendor as its latest available release declares it, every release with what keeps it
from being chosen (`yanked: <reason>`, a conflict between indexes, `needs lunar <version>`), and
what that release requires and which plugins it brings. In a project with a vendor entry of its URL,
a `project:` line names the entry and the commit that `lunar.lock` locks; when an entry of another
repository has its ID, the line says `ID taken` and names that entry's URL. For a repository with
features, the rows `namespace` (its root namespace; `(root)` for lunar's), `members` (the IDs of its
public members, left out when it has none) and `rust` (`yes` when one of its features has Rust
sources) follow `license`.

```
vendor:      lunar/lunar-plugins
url:         https://github.com/lunar-example/plugins
owners:      someone
kind:        plugins
name:        The lunar-plugins vendor
description: Official lunar plugins
license:     Apache-2.0
latest:      v0.2.0
releases:
  v0.1.0  222222222222  yanked: publish fails
  v0.2.0  333333333333
  v0.3.0  444444444444  needs lunar 999.0
requires (release v0.2.0): lunar
plugins (release v0.2.0):
  publish      host     commands publish  Publishes a release
  zram-stress  sandbox  hooks plan        Stresses zram in QEMU
note: hooks act only on vendors that require it
```

`plugin search` lists the plugins that match every word in their name, summary or commands, from
the release of each vendor that `vendor search` shows. Each line has the plugin's name, its
permission, its vendor and its summary; a last line names the vendors that the project does not
list yet:

```
publish      host     lunar/lunar-plugins  Publishes a release
zram-stress  sandbox  lunar/lunar-plugins  Stresses zram in QEMU
add a vendor with: lunar vendor add lunar-plugins
```

When a vendor has no available release, the search commands and `vendor info` describe its newest
release instead. Exit codes of the three: 0 when at least one index was read, also when nothing
matches; 1 with `index.unavailable` when no index could be read, or when `vendor info` names an
index that was not read; 4 with `index.not_found` when `vendor info` finds no such vendor or index,
and with `index.ambiguous` when the ID alone names vendors of two repositories. The JSON documents are in
[spec/commands.md](spec/commands.md#commands-that-read-indexes).

### Adding vendors

```sh
lunar vendor add <[index/]id>[@<tag>]... [--local <dir>] [--allow-yanked]
```

Adds vendors that the indexes list to the project, in a project as `lunar init` writes it too: there
the command must add `lunar`, the repository with features (`lunar vendor add lunar lunar-plugins`).
It takes no `--vendor-dir`.

1. Each vendor gets its latest available release, or the release `@<tag>`; a yanked release needs
   `--allow-yanked`, and a release that needs a newer lunar is refused. A vendor without features
   can be added; of the repositories with features, `lunar` while `lunar.toml` has no entry for it,
   and any other (its root `vendor.toml` sets `namespace`) once `lunar.toml` lists `lunar`. Such a
   repository named in the same command as `lunar` is refused (`cli.argument_invalid`): add lunar
   first with `lunar vendor add lunar`, then `lunar vendor add <id>`. A vendor that `lunar.toml` lists by its URL is refused with `lunar vendor update <id>`
   (with `--tag <tag>` when a release was named; an entry without `tag` or with `ref`, which
   `vendor update` leaves alone, with `lunar vendor show`); an entry of another repository with its
   ID, with `lunar vendor remove <id>` (for `lunar`, which cannot be removed: change its `url` and
   `tag` in `lunar.toml` and the origin of its clone by hand, then run
   `lunar vendor update lunar --tag <tag>`).
2. The hard `requires` of each release (and of the members of `lunar`) must be met by kind: an ID
   without `features = false` names a vendor with features, loaded (a vendor of any repository with
   features that `lunar.lock` locks, `lunar` included, read at its locked commit once the URL that
   `lunar.lock` locked that commit from has `features = true`; a listed vendor whose clone or
   locked commit is missing stops the command first with `vendor.directory_invalid` or
   `vendor.commit_missing`, since nothing of it can be read, and one whose clone and commit are
   there but whose kind cannot be read counts as a repository with features and needs the flag
   too; without the flag the command stops with `trust.unconfirmed` and
   `lunar trust add '<url>' --features`) or added by the command (a member too); an ID with
   `features = false` names a vendor without
   features that `lunar.toml` lists or that an index lists, which is added too. A requirement of the
   wrong kind, or one that nothing meets, stops the command before anything is fetched. When the
   command adds or moves `lunar`, whose index row lists its public members only, an ID without
   `features = false` that nothing else meets may name a private member of the new release: the
   candidate lock checks it at the fetched commit (step 6), where the `vendor.toml` of the vendor
   that the row names must require it too (`vendor.index_mismatch` otherwise), and the notes on
   hooks that act on no vendor read lunar's members too. An optional requirement is only a `note:`. These requirements are read from the index rows; once every
   release is fetched, and before any clone is created, a vendor that an index row added must be a
   hard requirement of a `vendor.toml` of a release at the fetched commit (`vendor.index_mismatch`
   otherwise): an index never adds a repository on its own word.
3. Each vendor's clone is `--local` (only with one vendor named; relative to the project
   directory), else `../<last part of its URL without .git>`, taken from the URL as `trust.toml`
   normalizes it. That part must be a plain name of letters, digits, `.`, `_` and `-`, and not `.`
   or `..`; a URL without one is refused (`cli.argument_invalid`) with `--local <dir>` to give the
   directory instead. A `--local` path with `..` after a directory name (`missing/../vendor`, which
   names another directory once `missing` exists) is refused before anything is created
   (`cli.argument_invalid`); a leading `../` is plain. Two clones in one directory, or one in the
   directory of a listed vendor, are refused. A directory that exists must be a git repository of
   its own whose `origin` is the vendor's URL (the host in any case, the path as written), with one
   `remote.origin.url`; it is checked again right before the import, and its working tree is never
   touched.
4. The change to `lunar.toml` is computed before anything is fetched; an edit that would drop a
   comment is refused with the entries to write by hand.
5. Each release is fetched in full into a temporary repository, isolated as the provenance check of
   `vendor lock` is, and must be on the `main` branch of its URL (otherwise the fetch fails with
   `network.fetch_failed`, whose message says that the commit is not on `main`) with the commit that
   the index pins (`vendor.index_mismatch` otherwise). Once every release is fetched, each vendor
   that the command adds for a hard `requires` of an index row must be required with
   `features = false`, and not `optional`, by a `vendor.toml` of a release at the commit that was
   fetched: an index never adds a repository on its own word (`vendor.index_mismatch` otherwise,
   before any clone is created or imported into). Only then are the objects and the tag of each
   release imported into its clone, which is created empty when missing. The import reads no system or global git
   configuration, runs no hook and no automatic gc, and is refused when the clone's configuration
   rewrites the path that it imports from; a tag of the clone that points elsewhere is never
   replaced (its hint says how to check it and delete it by hand, after which the same command
   imports the release, or how to choose another release).
6. The candidate lock moves the new vendors only: every other vendor stays at its locked commit, and
   when one of their rows would change except in `scope` (a project plugin added since the lock, for
   example) the command stops with `lunar vendor lock` first. The vendor graph, the provenance of
   network and host plugins and the trust check run on it as for `vendor lock`: in a terminal the
   plan and the changes are shown and confirmed once; without one, a new source is refused with the
   `lunar trust add` commands to run. A repository with features that the command adds needs
   `features = true` for its URL: the trust gate asks for it (only for the flag when `trust.toml`
   already trusts the URL for its plugins), and without a terminal the refusal prints
   `lunar trust add '<url>' --features`. The commit of each repository with features is checked on
   the `main` branch of its URL when its row is new or changes, or its URL lacks `features = true`,
   which needs the network; a commit that is not there is refused. The repositories with features
   are composed as `vendor lock` composes them (vendor IDs, root namespaces against each other and
   against the top-level entries of lunar's repository, aliases, Kconfig prefixes, requirements
   across repositories); a composition that fails writes nothing. Like `vendor lock`, it leaves the
   destinations of headers to the manifest checks and the build, and a `lunar-<x>` repository whose
   Kconfig prefix (`LUNAR_<X>_`) nests with lunar's `LUNAR_` is refused by that composition.
7. `trust.toml` (on a yes: the new sources and plugin levels), `lunar.lock`, `features = true` in
   `trust.toml` (on a yes), then `lunar.toml` are written, and only the clones that
   this run created are checked out (`git checkout --detach <commit>`); for a clone that existed,
   `next` names the command. A directory that this run created is checked out only while it is
   still the directory it created (the same device and inode, a directory and not a link);
   otherwise a `note:` says it was replaced, and `next` names the checkout to run once it is
   checked. A step that fails says which files were written and how to finish: `lunar.lock` written
   but `lunar.toml` not prints the entries to write into `lunar.toml`; `next` checks out the clones
   that this run created (a created directory replaced since is named in the hint as one to check,
   not offered as a new clone) and ends with `lunar vendor show`, which checks the result
   (`lunar vendor lock` would also move every vendor without `tag` to the `main` of its clone).
   When `features = true` cannot be written after `lunar.lock`, the rest is still written and the
   command ends with `vendor.incomplete`, whose `next` is `lunar trust add '<url>' --features`.

A refusal or a failed check writes nothing; what was fetched stays in the clones, and running the
command again finds them as existing directories. When an added vendor has a Rust plugin, `next`
ends with `lunar plugin fetch`. Exit codes: 0; 4 for argument, trust, index and lock errors; 1 when
a release cannot be fetched or a step after the trust check fails (`vendor.incomplete`). The JSON
document is in [spec/commands.md](spec/commands.md#lunar-vendor-add).

### Updating and removing vendors

```sh
lunar vendor update [<id>...] [--tag <tag>] [--allow-yanked]
lunar vendor remove <id>
```

`lunar vendor update` moves entries of `lunar.toml` to another release of the indexes. It updates
only entries with `tag` whose URL an index lists; without IDs, every such entry. Each other entry
named or listed is skipped with its reason (no `tag`: `lunar vendor lock` locks it at the `main` of
its clone; no index lists its URL: check a new tag yourself, write it and run `lunar vendor lock`).
`--tag` names the release of exactly one vendor; without it each entry gets its latest available
release. Releases are chosen as `vendor add` chooses them (a yanked one needs `--allow-yanked`, one
that needs a newer lunar is refused). An entry already at the chosen release, whose lock row and
local tag are at its commit, is reported as current, and when nothing else changes nothing is
written. For each entry to update, the differences between the old and the new release as the index
rows give them (plugins added or gone, permission, hooks, profile keys, commands, `requires`) are
shown above the changes of the trust check and listed in `changes`. The vendors without features
that the new release hard-requires are added as `vendor add` adds them, with their entries in
`lunar.toml`. The requirements are read as in step 2 of `vendor add`, but the new release's index
row has what a moving entry declares (lunar's private members are taken from the fetched commit,
as step 2 says), so its old commit is not needed: a moving entry needs no
`features = true` for its old commit when its clone or locked commit is missing (the import
creates the clone again) or its kind cannot be read there, and `lunar` moved after a hand edit of
its `url` needs none for the URL it leaves; none of these old commits is read. Another repository
with features that moves at the URL that `lunar.toml` has still needs the flag before anything is
fetched, because its old commit is read: step 2 reads its vendor IDs, and the candidate lock reads
it to judge the old `scope` of plugin rows ([spec/trust.md](spec/trust.md#scope-of-a-plugin)).
`lunar` moving at that URL needs the flag only when `lunar.lock` has a plugin row with a `scope`,
the only case in which the candidate lock reads its old commit. An old commit that the candidate
lock does not read approves nothing. Then steps 4 to 7 of `vendor add` follow: the
change to `lunar.toml` (the new `tag`, and the added entries) is computed before anything is fetched; each release is fetched, checked and
imported; the candidate lock moves the updated and added vendors only and goes through the trust
check (a raised permission or a new source is confirmed in a terminal and refused without one);
`trust.toml`, `lunar.lock` and `lunar.toml` are written. A clone that exists, the updated vendor's
own included, is never checked out: `next` names `git -C <dir> checkout --detach <commit>`.

`vendor update` is also the way back from `vendor.tag_moved` when an index lists the vendor: it
moves the entry to a release that the index checked. When that release is the moved tag itself, the
tag of the clone points elsewhere and is not replaced (`vendor.index_mismatch`): check it, delete it
by hand with `git -C <dir> tag -d <tag>` as the hint says, and run the command again, which imports
the release that the index pins; or choose another release with `--tag`.

`lunar vendor remove <id>` takes one entry out of `lunar.toml` and its rows (and the rows of its
plugins) out of `lunar.lock`. `lunar` cannot be removed, and neither can a vendor that another
listed vendor (a member of `lunar` included) hard-requires at its locked commit; the error names
who. The other vendors stay at their locked commits, and when one of their rows would change except
in `scope` the command stops with `lunar vendor lock` first. Vendors that were added for its
`requires` stay; a `note:` names each one that nothing requires any more. Its local clone and its
`trust.toml` entry are not touched. An edit of `lunar.toml` that would drop a comment (one inside
the entry) stops the command before anything is written, with the change to make by hand.

Both commands print the change to make by hand when `lunar.lock` was written but `lunar.toml` was
not; check the result with `lunar vendor show`, not with `lunar vendor lock`, which would also move
every vendor without `tag` to the `main` of its clone. Exit codes as for `vendor add`; `vendor
remove` reads no network. It reads the `requires` of each other repository with features at its
locked commit (a vendor whose clone and commit are there but whose kind cannot be read counts as
one) only once the URL that `lunar.lock` locked that commit from has `features = true`, and
otherwise stops with `trust.unconfirmed`, as in step 2 of `vendor add`; another vendor whose clone
or locked commit is missing stops it first with `vendor.directory_invalid` or
`vendor.commit_missing`. The removed vendor's own `requires` are read the same way, but only for
the notes on the vendors that nothing requires any more: when they cannot be read (no flag for the
URL that `lunar.lock` locked its commit from, no clone, no commit), a `note:` says so and the
command goes on. The JSON documents are in
[spec/commands.md](spec/commands.md#lunar-vendor-update).

### Global install

```sh
lunar vendor add --global <[index/]id>[@<tag>]... [--allow-yanked]
lunar vendor update --global [<id>...] [--tag <tag>] [--allow-yanked]
lunar vendor remove --global <id>
lunar vendor show --global
lunar plugin fetch --global
```

A global vendor is a vendor without features of the official index that lunar installs for its user,
outside any project. Its command plugins then run in every project and outside one
([Global plugins](reference/plugins.md#global-plugins)). `--global` conflicts with `--local`.

These commands load no project: they read and write no `lunar.toml`, `trust.toml` or `lunar.lock`,
and they work in any directory. The project that `--project` names or the current directory is
found only to keep lunar's own files out of it, and `--project` that names no project is
`project.not_found`. What lunar writes, and where, is in
[Global plugins](reference/plugins.md#global-plugins). The JSON documents are in
[spec/commands.md](spec/commands.md#global-install).

- `vendor add --global` takes `<id>` or `<official index>/<id>`, each with an optional `@<tag>`; a
  vendor of another index is `cli.argument_invalid`. A release is chosen as `vendor add` chooses it
  (a yanked one needs `--allow-yanked`). Only a vendor without features that requires no other
  vendor is installed; for any other, the error says `install it into a project: lunar vendor add
  <id>`. The release is fetched into an isolated repository and checked against the commit that the
  index pins. lunar then prints the plan: for each vendor its tag, commit and URL, for each plugin
  that can run its commands and the sources it reads, and each plugin that cannot with the reason (a
  plugin whose entry is `bin`, a program found next to lunar or in `PATH` that the approved commit
  does not pin, is one). It asks once on the terminal. Nothing is imported or written before the
  answer: after a yes it locks `global.toml`, reads it again and checks it again, imports each
  release into a bare repository of the user, and then writes `global.toml`. Without a terminal, or
  with `--json`, it stops with `trust.unconfirmed`; an answer that is not yes is `trust.declined`, as
  in `lunar trust add`. Either way nothing is imported or written, and no other command or file
  confirms it; the command that the error names to run again keeps `@<tag>` and `--allow-yanked`.
  If an import fails after the imports of other vendors of the same command, their bare
  repositories keep the new tags and `global.toml` is not changed; the error names those tags. When
  the bare repository took the tag of the failed import itself but lunar could not confirm that it
  is the pinned commit, the error names that tag too, marked `(not confirmed)`, and the hint says
  to check it and, if it is not that commit, to delete it with `git -C <repo> tag -d <tag>`. These
  tags are harmless: a global plugin runs only from a row of `global.toml`. A vendor that is already
  installed (the same ID or URL) is refused with `lunar vendor update --global <id>`, and so is a
  plugin whose name, or a command whose word, another global vendor already has
  (`cli.argument_invalid`).
- `vendor update --global` moves the vendors named, or every global vendor, to their latest
  release that this lunar can use, or to `--tag` (for exactly one vendor). Without `--tag` a vendor
  never moves back to an earlier release than the one installed: when the official index no longer
  lists the installed release, which then has no place among the others, it stops with
  `cli.argument_invalid` and names `lunar vendor update --global <id> --tag <tag>`. It checks
  again, for each vendor, that the names and commands are still free and that the release can be
  global. It asks on the terminal when a plugin is added or gone, or when its name, `from`, path,
  permission, commands or `reads` changed, and shows the differences; without a terminal, and for
  an answer that is not yes, it stops as `add` does. When only the tag and the commit changed, it
  writes them without asking. A vendor whose release and plugins did not change is still checked
  in its bare repository: when the repository or the tag of its release is missing, the release is
  imported again without asking (this is how the step that `lunar plugin list` names for them
  repairs a global vendor), and a tag at another commit is `vendor.index_mismatch`. When nothing
  changed and nothing is missing it writes nothing and says so. Before it checks the bare
  repositories, so also when there is nothing to do, it locks `global.toml` and reads it again:
  when any vendor of the update changed since the first read, it stops with `trust.unconfirmed`
  ("global.toml changed meanwhile") without asking anything, and writes nothing. After the question
  it locks `global.toml`, reads it again and stops the same way. Imports come before `global.toml`,
  as for `add`, and a failed import names the tags written before it and, marked
  `(not confirmed)`, a tag that it wrote but could not confirm, with the `git tag -d` hint. A vendor
  that the official index now lists at another URL is refused: remove it and add it again.
- `vendor remove --global <id>` shows the vendor and its plugins, asks on the terminal (refused
  without one, `trust.unconfirmed`; an answer that is not yes is `trust.declined`), and removes the
  vendor and its plugin rows from `global.toml`. Its bare repository stays, and the command prints
  its path.
- `vendor show --global` lists each global vendor with its tag, commit and the names of its approved
  plugins. A `note:` names a newer release that the index cache lists and that could be installed,
  with the command that moves to it; that command names `--tag <tag>` when an update without
  `--tag` would pick another release (a later one that needs another vendor, say). Only a vendor
  that the index lists under its installed ID at its installed URL gets such a note; when the index
  lists that URL under another ID, a note says so instead, since an update cannot follow it. The
  command reads no network and no project.
- `plugin fetch --global` fetches the Cargo dependencies of the global Rust plugins whose rows
  hold, always in the network sandbox and into the cache of the global plugins, in a project or
  outside one. A plugin that fails is reported with a warning, the others go on, and the exit code is
  then 1.

`lunar plugin list` prints the global plugins in a section after the project's, with the columns
NAME, VERSION, FOUND, FROM (`global:<id>`), STATUS and SUMMARY. STATUS is `available`,
`unavailable` (a `note:` gives the reason and what to run) or `shadowed by <where>` for a plugin that
the project shadows. `plugin list --json` has the section under `global`. `lunar plugin show <name>`
shows the project's plugin of that name, else the global one; outside a project it looks only
among the global plugins, and a name that none has is `cli.argument_invalid`. A `global.toml` that
lunar cannot use does not stop the commands of a project: lunar warns and goes on without the
global plugins.

A global plugin's command runs like that of any command plugin
([Command plugins](reference/plugins.md#command-plugins)). In a project the project's plugins
come first, and a global plugin provides only the words that none of them does. Outside a project
only the global plugins provide commands; a word that none provides is `cli.command_unknown`, and
a plugin that reads a source of a project is `project.not_found`. LUNAR_HOME outside a project is
`--home`, else `$LUNAR_HOME`, else `$XDG_CACHE_HOME/lunar/home`. `lunar plugin run <name>` of a
global plugin is `cli.argument_invalid`: the hint names its commands, because a run is against a
build of a project, and no global plugin takes part in one.
