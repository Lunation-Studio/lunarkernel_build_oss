# Contributing

Chinese copy: [CONTRIBUTING.zh-CN.md](CONTRIBUTING.zh-CN.md).

Thanks for helping with LunarKernel. This repository holds `lunar`, the build tool; kernel-side
features live in the vendor repository, which has its own CONTRIBUTING.md.

## Set up

1. Install stable Rust (1.89 or later) with rustfmt and clippy, Python 3.11 or later, and tombi
   1.11.2 (`pipx install tombi==1.11.2`). Building kernels in the container runner needs podman
   (`--runner host` builds on the host instead); boot checks need QEMU. The plugin sandbox and its
   tests need bubblewrap (`bwrap`).
2. Clone this repository and the vendor repository `lunarkernel_vendor_oss` side by side, next to
   the project that lunar builds (here `../my-project`). The project's `lunar.toml` names the
   vendor tree, for example `../lunarkernel_vendor_oss`; `lunar init` writes a new project
   ([Starting a project](docs/en/reference/project.md#starting-a-project)).
3. In this repository:

   ```sh
   source scripts/env.sh
   cargo build
   ./target/debug/lunar --project ../my-project doctor
   ```

   `lunar doctor` lists what is missing and how to install it.

## Make a change

- Read [STYLE.md](STYLE.md) first and write new code in that style from the start.
- Keep one topic per pull request, and features and cleanups in separate commits.
- When you change behavior, update the documents that describe it in the same pull request:
  [docs/en/spec/](docs/en/spec/) for contracts, [docs/en/cli.md](docs/en/cli.md) for commands, and the Chinese
  copy of every English document you touch (`docs/zh-CN/` for the documents under `docs/en/`,
  `X.zh-CN.md` elsewhere). A README.md holds both languages.
  `scripts/fmt.sh` rewrites the copies of the root README.md under `docs/en/` and `docs/zh-CN/`.
- Commit messages are in English: a subject `<area>: <what changed>` and a body that says why.

Open an issue first, so we can agree on the approach, before you change:

- what a built kernel does;
- command-line flags, JSON output, error codes or file formats;
- signing or other security behavior;
- the KMI;
- dependencies or tool versions;
- CI or the check scripts;
- exemptions that loosen a check: a new or permanent entry in `allow/`, a later expiry date or a
  higher budget (see [docs/en/spec/allow.md](docs/en/spec/allow.md)).

## Check

```sh
scripts/fmt.sh                              # format Rust and TOML
cargo clippy --all-targets -- -D warnings
cargo test                                  # uses the fixture project in tests/fixtures/project/
./target/debug/lunar --project ../my-project check --all   # every check that needs no kernel build
```

`lunar check --all` must end with `check --all: pass`. Sections marked `unavailable` did not run,
usually because a tool is missing (the output says which and how to install it). Some checks need
data that only the maintainers have: the `pins` section reads private source repositories (run with
`--offline` without them), and `verify static --modules` and `verify qemu --modules` need stock
module sets from real devices. If you change how a kernel is built, also run `lunar build <profile>` for an affected profile.

The plugin sandbox tests (`crates/cli/tests/plugins.rs`) need bubblewrap and fail without it.
`LUNAR_TEST_SKIP_SANDBOX=1` skips them; say so in your report when you set it. CI installs
bubblewrap and allows user namespaces for bwrap only, with the AppArmor profile that
[the plugin reference](docs/en/reference/plugins.md) describes.

## Submit

Push a branch and open a pull request. The template asks for what changed and why, the output of
`lunar check --all`, and a "Not run" list: every check you did not run, with the reason. Leaving
something out of that list is worse than not running it.

CI runs once a pull request is ready for review, not while it is a draft, so run the checks above
yourself while it is a draft. After you mark it ready, wait for CI to pass before it is merged. CI
also runs once a night on main when main changed, and by hand from the Actions tab. The project
checks (`lunar check --all` and the profile plans) run in the CI of the configuration repository.

