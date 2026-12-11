# Code structure

Chinese copy: [architecture.md](../../zh-CN/contributing/architecture.md).

How the Rust code of `lunar` is organized.

```
crates/
  core/          Config models and validation, constants parsing, manifest parsing, remote reads, source checks, version numbers, environment checks, reporting and event streams.
                 Later additions include the lockfile, runner, pipeline stages, KMI, ELF module parsing, image unpacking, QEMU orchestration, packaging, and releases.
  cli/           clap front end that builds the lunar binary. main.rs contains only argument definitions and dispatch. Subcommand implementations are in src/commands/<subcommand>.rs.
  plugin-api/    Plugin protocol v1 types (context, results, checks, and metrics). Depends only on serde. Shared by the core and Rust plugins.
  style/         TOML style checks and fixes that tombi cannot do (binary lunar-style). Run by scripts/fmt.sh.
  lunar-tui/     ratatui front end (M7).
```

Directory names under `crates/` have no `lunar-` prefix. Package names keep it (`lunar-core`, `lunar-cli`, `lunar-plugin-api`, `lunar-style`).

Source files in `lunar-core` are grouped by responsibility in `src/` subdirectories (`infra/`, `source/`, `build/`, `kmi/`, `package/`, `image/`, `device/`, `qemu/`, `config/`, `ota/`). `lib.rs` declares only these top-level modules. The first column lists paths relative to `crates/core/src/` (`mod` refers to the directory's `mod.rs`).

| Module | Contents |
| --- | --- |
| `infra/home` | `LUNAR_HOME` and enforcement of writes only within it |
| `config/` | Data models and validation for `lunar.toml`, sources, toolchains, and profiles (unknown fields are errors, and the profile and source must have the same flavor) |
| `config/device` | Models, loading and validation of `boards/` (IDs from paths, the keys of each layer), layer-by-layer merging, `device list / show`, and the merged profile used for builds when the profile specifies `device` ([Board layers](../reference/boards.md)) |
| `source/constants` | Parsing constants files in shell and Starlark formats, including the 5.10 `CLANG_PREBUILT_BIN` path form |
| `source/manifest` | Parsing repo-format manifests (project, path, revision, remote, linkfile) |
| `source/kconfig` | Reads all `Kconfig*` files from a kernel tree directory or git commit for `config`/`menuconfig` names and whether they have dependencies |
| `infra/remote` | Read-only fetching of individual files from gitiles and raw.githubusercontent.com, manifests, and refs via `git ls-remote` |
| `infra/exec` | Starts child processes and writes log files, with optional terminal echo and stdout capture |
| `infra/container` | podman isolation arguments and environment, image references, and `container build / status` |
| `infra/runner` | Runners (container / host), mounts and view paths, normalized environment, and hostbin plan |
| `infra/runner_check` | Scripts and pass/fail logic for `runner check` |
| `build/pipeline` | Build pipeline covering the work tree, signing keys, configure and assertions, make, memory and ccache statistics, OOM retries, and artifact collection |
| `build/mod` | Orchestration of `baseline` / `build` / `kmi check`, including readiness checks, toolchain hashes, version strings, and `build.json` |
| `build/kconfig` | Parsing and assertions for config fragments and `.config` |
| `build/relations` | Active requires/optional/corequires/conflicts checks, transitive dependency chains, mode checks, and stable requires/optional/after ordering shared by patch and module planning |
| `build/show` | `profile show` resolves features with the same `resolve_features` as the build and lists features, config fragment lines, the modules not loaded, and the layers they came from |
| `build/vendor` | `lunar vendor lock / show / list / check`. Locks `lunar` and each vendor without features at the `main` of its local clone, checks the candidate lock, and copies feature directories from the locked commit (`git archive`) or `--vendor-dir` into `work/<build-id>/vendor` |
| `build/vendor_graph` | The project's vendor graph: the vendors with features of the feature index and the vendors without features of `lunar.toml` read at their locked commits, the `features = false` entries between them, cycles, and the data directories of their plugins; attaches the vendors without features to the index of the commands that use the lock |
| `build/provenance` | Whether a locked commit is on the `main` branch of its vendor's URL (`vendor lock` for `network` and `host` plugin rows, `plugin run --no-sandbox`), checked in a new bare repository with a clean git environment |
| `build/manifest` | Parsing the three feature files (`manifest.rs`, `options.rs`, `objects.rs`), checking them (`check.rs`, [Checking features (manifest.toml)](../reference/features.md#checking-features-manifesttoml)), and generation (`render.rs`, [Generating features (`build/manifest/render.rs`)](../reference/features.md#generating-features-buildmanifestrenderrs)) |
| `build/facts` | The source facts of the features of a vendor index: the full scan of the features in the Rust runtime's scope (the staged scan for a build), none for the features outside it, the facade uses resolved against the provider's facade table, and why a kind was not read ([Source facts](../reference/plugins.md#source-facts)) |
| `build/not_loaded` | The modules the build expects not to load, as the configure hooks of plugins report them, and the checks that use them (modules the build produces, `E-BOOT-BLOCKLIST`) |
| `build/embed` | What lunar does with the members of module groups before and after an embed plugin: reading each DDK product once, signing and compressing it, the facts for the plugin, the resolution checks of the groups, and the record of each embedded blob ([Module swap (android14-6.1)](../reference/build.md#module-swap-android14-61)) |
| `build/inspect` | The object checks of a build: the built units that a build hands to the inspect stage (a feature's object directory, a module's staging directory, the image), the object format check, the DWARF text of the copies, and the judgments of what the plugin reports (by-value aggregates, hooks, slot records against `[kmi] slots`, the legacy list) in the envelopes of the gates ([The inspect stage](../reference/plugins.md#the-inspect-stage)) |
| `build/feature` | Feature model and validation, feature planning (presence, mode, branch, requires), version macros, generation of `lunar/Kconfig` and `lunar/Makefile`, top-level integration points (`Kbuild` / `Makefile`), and patch collection and application |
| `kmi/mod` | Parsing symvers, STG, and symbol tables, the three official CRC / baseline / symbol table checks, and `kmi.json` (also calls `modcheck`) |
| `kmi/modcheck` | Uses `object` to parse `.ko` files for undefined symbols, `__versions`, `.modinfo`, signature trailers, and exported symbols and CRCs (supports both absolute `__crc_*` entries and entries that point to the `__kcrctab` section). Compares against symvers and the baseline to classify modules as `gki-compatible` / `requires-lunar` |
| `kmi/markers` | Whether an object or the image is a little-endian arm64 ELF file and which markers of the runtime's ABI (sections and symbol prefixes of `[inspect]`) it carries |
| `kmi/scan` | The judgments of the source checks of the features that use the lunar crates (unsafe budgets and source rules, kernel paths, macro style, item order, `lunar_` prefix), made from the facts and findings of the scan stage; `kmi/unsafe_source` and `kmi/kernel_imports` keep what lunar itself reads (budget entries, FFI boundaries, kernel path rules) |
| `image/lz4`, `image/compress`, `image/cpio` | In-house lz4 legacy block decoding, detection by magic number and decompression as applicable for gzip / lz4 legacy / uncompressed data (flate2), and cpio newc reading |
| `image/bootimg` | boot header v3 / v4 (kernel, version string, KMI) and vendor_boot header v3 / v4 (ramdisk table, decompression, module extraction) |
| `device/gaps` | `device gaps` covers G-* checks, symbols and hook declarations in the local source tree (directory or locked commit), and `git apply --check` |
| `device/hooks` | Modules that will load from a module set (`modules.load`, the modules the build hooks expect not to load, replacements) and the vendor hooks in their symbol tables. Scans for `DECLARE_HOOK`/`DECLARE_RESTRICTED_HOOK` declarations |
| `device/modules` | Parsing `modules.load` / `modules.dep` / `modules.softdep` / `modules.blocklist` and matching dependencies by filename |
| `image/rootfs` | Detects erofs / ext4 / sparse images and unpacks them through the runner with `fsck.erofs` / `debugfs` |
| `device/moduleset` | `modules extract / list / show` covers input detection, system_dlkm version selection, and `meta.toml` |
| `ota/` | `ota list / fetch` and `modules extract --ota` cover HTTP Range reads (reconnection and `Content-Range` validation), zip / ZIP64, a handwritten protobuf implementation, payload manifest, REPLACE / BZ / XZ / ZSTD / ZERO / DISCARD reconstruction and validation at each stage, the `LUNAR_HOME/cache/ota/` cache, and OTA metadata |
| `device/modarchive` | `modules pack / import` covers reproducible ustar + gzip, path and size checks on import, and validation against `meta.toml` |
| `device/verify` | `verify static` supports three comparison sources (build, STG, symvers), match checks, simulated loading, verdicts, static views, and reports |
| `package/ak3` | `lunar ak3 fetch` resolves `[ak3] ref` (`git ls-remote`), shallow-fetches into `cache/ak3/<first 12 characters of commit>/` (without keeping `.git`), writes the content hash to `lunar.lock`, and validates again on reuse |
| `package/mod` | Generates `anykernel.sh` from `dist/<id>/build.json` and the profile, gathers zip contents, creates a deterministic zip (sorted entries, fixed timestamps and permissions, fixed compression level), and handles the zip comment, package name, and `package` record in `build.json` |
| `plugin/` | **Discovery and declarations**<br>`discover` uses `[plugins] paths` and `plugin.toml` and finds entry points.<br>`vendor` reads the plugins that each vendor, a vendor without features included, declares at its locked commit and checks them against `lunar.lock`.<br>`cargo` fetches the dependencies of a vendor's Rust plugins and builds them, and `cargo_inputs` checks that every Cargo input of such a plugin lies inside its directory.<br>`gates` reads the `[gates]` of `plugin.toml`.<br>`keys` reads the profile keys that plugins register in `[keys]`, builds the registry of a build from the project's and the vendor's plugins, checks a profile's values against it, and enforces the contract of the unsafe keys<br>**Execution**<br>`hook` runs the build hooks of every stage in the sandbox and checks their results.<br>`embed` runs the rounds of the embed stage and writes the generated files and blobs ([The embed stage](../reference/plugins.md#the-embed-stage)).<br>`scan`, `scan_input` and `scan_record` run the scan stage in the sandbox, copy its input without following links (reading each unit's `build.toml` and kernel types golden for the context), and write and check its record in `build.json`.<br>`scan_facts` reconciles the source facts of an answer ([The scan stage](../reference/plugins.md#the-scan-stage)).<br>`inspect`, `inspect_input`, `inspect_table` and `inspect_record` run the inspect stage the same way: they copy the objects of the built units and the image without following links, read the `[inspect]` markers of a plugin.toml or lock row, reconcile the answer, and write and check its record in `build.json` ([The inspect stage](../reference/plugins.md#the-inspect-stage)).<br>`run` handles the run directory, `context.json`, `run.log`, `result.json` validation, `run.json`, and exit codes.<br>`sandbox` builds the bubblewrap command line of `sandbox` and `network` plugins and checks its mounts against the protected trees of `LUNAR_HOME`.<br>[Build pipeline plugins](../reference/plugins.md) |
| `qemu/service` | `lunar qemu run` checks section and `--file` and handles `qemu.json` / `qemu.log` paths and reporting |
| `infra/utc` | UTC time format (build identifiers, `KBUILD_BUILD_TIMESTAMP`) |
| `infra/clean` | `lunar clean` |
| `source/mod` | `sources check / sync / tags` |
| `source/version` | Parses and compares product versions and computes the next version. Handles kernel version suffixes (lunar / stock, with a 64-character check) |
| `infra/doctor` | Environment checks |
| `infra/report` | Events and results. Human-readable output and `--json` share the same data |

Start with these three crates and consider splitting them further once their boundaries stabilize.

- The workspace uses resolver 3, edition 2024, and `rust-version = "1.89"`. Use only stable features and check in `Cargo.lock`.
- Dependencies include clap, serde, toml, serde_json, anyhow, thiserror, ureq (rustls), base64, quick-xml, object (ELF parsing), sha2, zip (pinned to `=9.9.0`), and flate2 (for gzip decompression and packaging, with `default-features = false` and feature `zlib-rs`, pure Rust, MIT OR Apache-2.0). lz4 legacy and tar are implemented in-house without additional dependencies. No dependency requires a C library. Future candidates include xz2 / bzip2 / zstd (add each only when firmware with that compression is encountered) and ratatui + crossterm.
- git operations invoke `git` directly because it has more complete shallow fetch and worktree support than libgit2.
- Tests run offline using real constants files, `gki_defconfig`, and manifests for each source in `tests/fixtures/`. Temporary files go in `CARGO_TARGET_TMPDIR`, with no use of `/tmp`.

The development environment leaves global settings untouched.
- `source scripts/env.sh` points `CARGO_HOME` to `.cargo-home/` and `TMPDIR` to `.tmp/` inside the repository. Dependency caches and temporary files stay inside the repository, and both directories are in `.gitignore`.
- Leave out `rust-toolchain.toml` so rustup does not download a toolchain into the user's home directory. Use the existing local toolchain and use stable in CI. If their clippy rules differ, CI takes precedence.
