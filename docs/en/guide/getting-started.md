# Getting started

Chinese copy: [getting-started.md](../../zh-CN/guide/getting-started.md).

Build lunar from `lunarkernel_build_oss` and use it on your own project. Keep the tool checkout,
the `lunarkernel_vendor_oss` feature checkout and your `my-project` directory side by side.

## Requirements

You need the following tools:

- Stable Rust 1.89 or later, with rustfmt and clippy. The code uses only stable features.
- Git 2.31 or later. The check of a vendor commit on the `main` branch of its URL refuses HTTP
  redirects through `GIT_CONFIG_COUNT`, which an older git ignores.
- Python 3.11 or later.
- tombi 1.11.2 (`pipx install tombi==1.11.2`) for the TOML format checks.
- Podman for container builds. The host runner uses local tools.
- QEMU for boot checks.

`lunar doctor` lists what is missing and how to install it.

## Set up the repositories

1. Clone the build repository.

   ```sh
   git clone https://github.com/Lunation-Studio/lunarkernel_build_oss
   ```

2. Set up the environment and build lunar from the build checkout.

   ```sh
   cd lunarkernel_build_oss
   source scripts/env.sh
   cargo build
   ```

   `scripts/env.sh` sets `CARGO_HOME` to `.cargo-home/` and `TMPDIR` to `.tmp/` inside the
   repository, so dependency caches and temporary files stay in the repository directory. Run
   it before any cargo command. The build writes `target/debug/lunar`.
3. Create `my-project` from lunar's templates.

   ```sh
   target/debug/lunar init ../my-project
   cd ../my-project
   ```

4. Add the vendor repository with the features, `lunar`, and the official plugins,
   `lunar-plugins`, from `my-project`.

   ```sh
   ../lunarkernel_build_oss/target/debug/lunar vendor add lunar lunar-plugins
   ../lunarkernel_build_oss/target/debug/lunar doctor
   ```

   This works where an index that lunar reads lists both vendors (`lunar vendor search lunar`
   shows what the indexes list; it needs the network). `lunar vendor add` takes the latest release
   that this lunar can use, fetches its tag, checks it against the commit that the index pins and
   clones each vendor next to the project, as `../<last part of its URL>` (here
   `../lunarkernel_vendor_oss`). In a terminal it shows the repositories and plugins to trust and
   asks once; then it writes `trust.toml`, `lunar.lock` and the `vendor` list of `lunar.toml`.
   Without a terminal it writes nothing and prints the `lunar trust add` commands to run before
   you run it again. `lunar vendor update` later moves the vendors to newer releases.

   Where no index lists them, write the entry by hand instead. Clone the vendor repository next to
   the project, add this top-level `vendor` entry before `[release]` in your `lunar.toml`, trust
   the URL with `--features` (the vendor puts code into the kernel build) and `--plugins sandbox`
   (its plugins read the Rust sources in a sandbox), lock the vendor and fetch the Cargo
   dependencies of its plugins:

   ```sh
   git clone https://github.com/Lunation-Studio/lunarkernel_vendor_oss ../lunarkernel_vendor_oss
   ```

   ```toml
   vendor = [
     {
       id = "lunar",
       local = "../lunarkernel_vendor_oss",
       url = "https://github.com/Lunation-Studio/lunarkernel_vendor_oss",
     },
   ]
   ```

   ```sh
   ../lunarkernel_build_oss/target/debug/lunar trust add https://github.com/Lunation-Studio/lunarkernel_vendor_oss --features --plugins sandbox
   ../lunarkernel_build_oss/target/debug/lunar vendor lock
   ../lunarkernel_build_oss/target/debug/lunar plugin fetch
   ../lunarkernel_build_oss/target/debug/lunar doctor
   ```

   An entry without `tag` is locked at the `main` of its local clone, and `lunar vendor update`
   skips it.

5. Create the directory `profiles/` (`lunar init` does not) and in it `gki-android14-6.1.toml`
   with a first profile.

   ```toml
   name = "gki-android14-6.1"
   features = [
     "core/hooks",
     "core/info",
   ]
   source = "android14-6.1"
   ```

lunar looks for `lunar.toml` from the current directory upward, or takes `--project <dir>`. In
the build repository it stops with `project.not_found`. The project's `lunar.lock` pins the lunar
commit that it is checked with (`[lunar]`); `lunar lock --tool` pins the running lunar.

## Install lunar

Instead of building from the checkout, install lunar with cargo:

```sh
cargo install --git https://github.com/Lunation-Studio/lunarkernel_build_oss --locked lunar-cli
```

With an installed lunar, run `lunar init my-project` from the common parent. Use `lunar` in
place of the checkout binary in the remaining commands.

For a specific commit add `--rev <commit>`; cargo needs the full 40-digit commit, not a short one. An installed lunar reads nothing from the build repository it was compiled from, so it can be installed and run from anywhere. It still knows its commit (embedded at build time), so `lunar lock --tool` and the pin check work with it.

All project data stays in the project (`.lunar/`). The files lunar keeps outside a project are `$XDG_DATA_HOME/lunar/installed.toml`, the record of `lunar tool install`, and its lock file `installed.toml.lock` next to it; `lunar vendor add --global` adds `global.toml`, its lock file and the bare repositories of `vendors/` beside them, and a cache of the global plugins below `$XDG_CACHE_HOME/lunar/` ([Global plugins](../reference/plugins.md#global-plugins)). When a project pins another lunar, `lunar tool install` builds that lunar into the project and the project's commands then run it ([Projects](../reference/project.md#principles)).

## Run the checks

The format check needs a Git repository and a `tombi.toml` at the project root, and a build needs
a commit of the project (the release channel templates read it as `{commit}`). For a new
`my-project`, initialize Git, configure the formatter to use TOML 1.1 and commit.

```sh
git init
printf '%s\n' '.lunar/' >> .gitignore
printf '%s\n' 'toml-version = "v1.1.0"' > tombi.toml
../lunarkernel_build_oss/target/debug/lunar fmt
git add -A
git commit -m "Start the project"
```

In `my-project`, run every check that needs no kernel build:

```sh
../lunarkernel_build_oss/target/debug/lunar check --all --offline
```

`--offline` skips the checks that read the pinned upstream repositories. The command exits with
0 when no section fails.

## Build a kernel

To see what a build of a profile would do without compiling anything, add `--plan`:

```sh
../lunarkernel_build_oss/target/debug/lunar build PROFILE --plan
```

Replace *`PROFILE`* with the name of a profile in `profiles/`, such as
`gki-android14-6.1`. Without `--plan`, the command builds the kernel.

`lunar build PROFILE` builds for the `nightly` release channel. `--channel <name>` picks another
channel of `[release] channels` in `lunar.toml`, whose template sets `uname -r`
([Kernel version string (uname -r)](../reference/versions.md#kernel-version-string-uname--r)),
and `--day-number <N>` gives the build of the day `{n}` of such a template without reading the
release tags.

## Inspect a build

`lunar profile show PROFILE` and `lunar explain <feature|symbol|module>` answer most questions
about what a build contains. `lunar profile show PROFILE --origin` also gives the board file line
of every feature, value and kernel command line parameter. The full command reference is
[cli.md](../cli.md).

## Connect an AI agent

`lunar mcp` serves the inspection commands (`project`, `plan`, `explain`, `profile`, `features`,
`device`, `check` and more) to an AI agent over MCP, and builds, boots and packages kernels as
jobs. The tools that export a snapshot, clean, trust a repository and lock ask the user before they
change anything. It runs on Linux. Point it at the configuration repository:

```sh
# Claude Code
claude mcp add lunar -- lunar mcp --project <dir>
```

```toml
# Codex: ~/.codex/config.toml
[mcp_servers.lunar]
command = "lunar"
args = ["mcp", "--project", "<dir>"]
```

Other global options, such as `--home` or `--runner`, go after `mcp` the same way and reach every
command the server runs. The tools, their arguments and the shape of the results are in
[spec/mcp.md](../spec/mcp.md).

## Work on the tool

The tests use the fixture project in `tests/fixtures/project/`, not the configuration repository.
In the build repository, run the following commands:

```sh
cargo build
cargo fmt --all --check
scripts/fmt.sh --check          # Rust, TOML and documentation checks
cargo clippy --all-targets -- -D warnings
cargo test                      # Runs offline with real upstream files in tests/fixtures/
cargo run -q -p lunar-cli -- --project ../my-project sources check --all
```

The runtime directory `LUNAR_HOME` defaults to `.lunar/` under the project. Change it with
`--home` or the `LUNAR_HOME` environment variable. CI runs the checks with stable Rust.
