// SPDX-License-Identifier: Apache-2.0
mod commands;
mod output;
mod progress;

use std::ffi::{OsStr, OsString};
use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::builder::Resettable;
use clap::error::{ContextKind, ErrorKind};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};

use lunar_core::ConfigError;
use lunar_core::build::ReleaseChoice;
use lunar_core::build::vendor::VendorInput;
use lunar_core::build::vendor_manifest::is_vendor_id;
use lunar_core::config::{self as lunar_config, Flavor, Jobs, LUNAR_VENDOR};
use lunar_core::device::gaps::GapOptions;
use lunar_core::device::moduleset::ExtractRequest;
use lunar_core::infra::clean::CleanOptions;
use lunar_core::infra::error::{ErrorDetails, ErrorExt, error_report};
use lunar_core::infra::report::{EXIT_CONFIG, EXIT_OK};
use lunar_core::ota;
use lunar_core::qemu::modules::SetOptions;
use lunar_core::qemu::{self};
use lunar_core::source::toolchain::Method;
use lunar_core::source::version::{Channel, Date, ProductVersion};

use commands::build::BootFlags;
use commands::common::Context;
use commands::profile::Shown;
use commands::verify::StaticSource;
use output::Output;

#[derive(Parser)]
#[command(
    name = "lunar",
    version,
    about = "LunarKernel build tool for Android GKI kernels",
    allow_external_subcommands = true
)]
struct Cli {
    /// Print a single JSON document instead of human-readable output
    #[arg(long, global = true)]
    json: bool,
    /// LUNAR_HOME directory (default: $LUNAR_HOME, then general.home in lunar.toml)
    #[arg(long, global = true, value_name = "DIR")]
    home: Option<PathBuf>,
    /// Directory to start looking for lunar.toml from (default: current directory)
    #[arg(long, global = true, value_name = "DIR")]
    project: Option<PathBuf>,
    /// Where build commands run (default: general.runner in lunar.toml)
    #[arg(long, global = true, value_enum)]
    runner: Option<RunnerArg>,
    /// Where the compilers come from: lock (the prebuilts lunar.lock pins, default) or system
    /// (clang, rustc and bindgen from PATH with the pinned major versions, for arm64 hosts; host
    /// runner only, refused for external channels and release versions)
    #[arg(long, global = true, value_enum, value_name = "ORIGIN")]
    toolchain: Option<ToolchainArg>,
    /// Go ahead with a warning when lunar.lock [lunar] pins another lunar (build.json records
    /// tool.mismatch); a channel with external = true still refuses
    #[arg(long, global = true)]
    allow_tool_mismatch: bool,
    /// Fail with lock.locked instead of writing lunar.lock (or trust.toml for it), like cargo
    /// --locked: for agents and CI that must not change the lock
    #[arg(long, global = true)]
    locked: bool,
    /// Report a lint as a warning instead of an error: a code, or lints for every lint
    /// (repeatable; also LUNAR_WARN, comma separated). --strict and CI keep lints errors
    #[arg(long, global = true, value_name = "CODE")]
    warn: Vec<String>,
    /// Leave out the findings of a lint or note: a code, lints or notes (repeatable; also
    /// LUNAR_ALLOW, comma separated). --strict and CI keep lints errors
    #[arg(long, global = true, value_name = "CODE")]
    allow: Vec<String>,
    /// When to color the text output: auto (a terminal, unless NO_COLOR is set), always or never;
    /// --json has no color
    #[arg(
        long,
        global = true,
        value_enum,
        value_name = "WHEN",
        default_value = "auto"
    )]
    color: ColorArg,
    /// Print only errors on stderr, and only the result line of a build
    #[arg(short, long, global = true, conflicts_with = "verbose")]
    quiet: bool,
    /// Also print the commands that lunar runs; -vv also prints the whole output of make
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    verbose: u8,
    #[command(subcommand)]
    command: Command,
}

/// `--color`
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ColorArg {
    Auto,
    Always,
    Never,
}

/// The last stage of `lunar build --until`
#[derive(Clone, Copy, ValueEnum)]
enum UntilArg {
    /// Stop after make olddefconfig and the fragment checks; keep only the .config
    Configure,
}

impl From<UntilArg> for lunar_core::build::Until {
    fn from(value: UntilArg) -> Self {
        match value {
            UntilArg::Configure => lunar_core::build::Until::Configure,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum RunnerArg {
    Container,
    Host,
}

#[derive(Clone, Copy, ValueEnum)]
enum ToolchainArg {
    /// The prebuilts lunar.lock pins
    Lock,
    /// clang, rustc and bindgen from PATH, checked against the pinned versions
    System,
}

impl From<ToolchainArg> for lunar_core::source::system_toolchain::Origin {
    fn from(value: ToolchainArg) -> Self {
        match value {
            ToolchainArg::Lock => Self::Lock,
            ToolchainArg::System => Self::System,
        }
    }
}

impl From<RunnerArg> for lunar_config::Runner {
    fn from(value: RunnerArg) -> Self {
        match value {
            RunnerArg::Container => lunar_config::Runner::Container,
            RunnerArg::Host => lunar_config::Runner::Host,
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Check the local environment (no network)
    Doctor,
    /// Write the files of a new project from lunar's templates: lunar.toml, trust.toml,
    /// toolchains.toml and sources/<id>.toml. Only missing files are written, an existing one is
    /// never replaced, so in a project `lunar init --source <id>` adds one source. No network, no
    /// lock
    Init {
        /// The project directory, created when missing (default: --project, else the current
        /// directory)
        dir: Option<PathBuf>,
        /// Write this source template only (repeated; default: every source template)
        #[arg(long = "source", value_name = "ID")]
        sources: Vec<String>,
    },
    /// Inspect and verify kernel sources
    #[command(subcommand)]
    Sources(SourcesCommand),
    /// Product versions and kernel release strings
    #[command(subcommand)]
    Version(VersionCommand),
    /// Download and inspect prebuilt toolchains
    #[command(subcommand)]
    Toolchain(ToolchainCommand),
    /// Build and inspect the container image used by the container runner
    #[command(subcommand)]
    Container(ContainerCommand),
    /// Check the environment that build commands run in
    #[command(subcommand)]
    Runner(RunnerCommand),
    /// Build the stock kernel of a source and store it as the KMI baseline
    Baseline {
        /// Source id
        source: String,
        /// Release tag (default: the latest tag matching repo.tag_glob)
        #[arg(long)]
        tag: Option<String>,
        /// Build again even if a baseline exists
        #[arg(long)]
        force: bool,
        /// make -j: a number, auto (half of the cores, all of them on CI), half or all (default: general.jobs)
        #[arg(long, value_parser = Jobs::parse)]
        jobs: Option<Jobs>,
        /// Keep the work tree and output directory after the build
        #[arg(long)]
        keep_work: bool,
    },
    /// Build a profile into LUNAR_HOME/dist/<build-id> and run the KMI checks
    Build {
        /// Profile name
        profile: String,
        /// Product version, with the uname format of product versions instead of a release channel
        #[arg(long, value_parser = parse_version)]
        version: Option<ProductVersion>,
        /// Release channel of [release] channels in lunar.toml, which gives the uname (default: nightly)
        #[arg(long, value_name = "NAME", conflicts_with = "version")]
        channel: Option<String>,
        /// {n} of the channel's template (the build of the day, from 1) instead of counting the
        /// release tags of the line's public_repo; only for a channel whose template has {n}
        #[arg(long, value_name = "N", conflicts_with = "version", value_parser = clap::value_parser!(u32).range(1..))]
        day_number: Option<u32>,
        /// Keep the work tree and output directory after the build
        #[arg(long)]
        keep_work: bool,
        /// make -j: a number, auto (half of the cores, all of them on CI), half or all (default: general.jobs)
        #[arg(long, value_parser = Jobs::parse)]
        jobs: Option<Jobs>,
        /// Take feature sources from this working tree instead of the commit locked in lunar.lock
        /// (`ID=` names the repository with features, default lunar; repeatable, once per ID)
        #[arg(long, value_name = "[ID=]DIR", value_parser = VendorDir::parse, action = clap::ArgAction::Append)]
        vendor_dir: Vec<VendorDir>,
        /// Do not boot the new Image in QEMU after the build (see [qemu] boot_after_build in lunar.toml)
        #[arg(long, conflicts_with = "require_qemu")]
        no_qemu: bool,
        /// Fail the build (exit code 1) when the QEMU boot check cannot run, e.g. the host runner has no QEMU
        #[arg(long)]
        require_qemu: bool,
        /// Stop after this stage (configure: write dist/<build-id>/config, no image, KMI check, package or QEMU boot)
        #[arg(long, value_enum, value_name = "STAGE")]
        until: Option<UntilArg>,
        /// Print what the build would use and do (vendors and commits, features in build order,
        /// patches and the kernel files they touch, module groups, steps) without fetching sources
        /// or compiling; plan-time errors are reported like the build reports them
        #[arg(long, conflicts_with_all = ["keep_work", "require_qemu"])]
        plan: bool,
        /// Write the kernel types that the build derives for the features with [rust.bindgen]
        /// into abi/kernel-types.txt of the --vendor-dir working tree instead of failing on a
        /// difference
        #[arg(long, conflicts_with_all = ["plan", "until"])]
        bless: bool,
    },
    /// The vendor repository that holds the kernel-side features
    #[command(subcommand)]
    Vendor(VendorCommand),
    /// An index repository (index.toml, vendors/, derived/): its checks and its derived files.
    /// Runs in the root directory of the index repository; loads no project
    #[command(subcommand)]
    Index(IndexCommand),
    /// Device descriptions (boards/: soc/, oem/, device/) and their gaps on a KMI branch
    #[command(subcommand)]
    Device(DeviceCommand),
    /// Profiles and what a build of them uses
    #[command(subcommand)]
    Profile(ProfileCommand),
    /// The project settings of lunar.toml and lunar's defaults for the keys it leaves out
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Pin this lunar (its version and build repository commit) in lunar.lock [lunar]
    Lock {
        /// Pin the running lunar; it must be built from a clean commit of the build repository
        #[arg(long, required = true)]
        tool: bool,
    },
    /// The pinned lunar, built into the project: when lunar.lock [lunar] pins another lunar than
    /// this one and it is installed, the project's commands are handed over to it
    #[command(subcommand)]
    Tool(ToolCommand),
    /// The sources the project trusts (trust.toml): every URL of lunar.lock and the project
    /// files that is not one of lunar's defaults must be in it
    #[command(subcommand)]
    Trust(TrustCommand),
    /// The pinned AnyKernel3 template used for flashable zips
    #[command(subcommand)]
    Ak3(Ak3Command),
    /// External git inputs of vendor module groups (`external` in lunar.toml)
    #[command(subcommand)]
    External(ExternalCommand),
    /// Device data repositories (`devices` in lunar.toml): stock module set metadata, locked by
    /// commit, and the module set archives they name
    #[command(subcommand)]
    Devices(DevicesCommand),
    /// Create the AnyKernel3 zip of a finished build in LUNAR_HOME/dist/<build-id>
    Package {
        /// Build id (a directory in LUNAR_HOME/dist)
        build_id: String,
        /// Replace an existing package of the same name that has different content
        #[arg(long)]
        force: bool,
    },
    /// KMI checks of finished builds
    #[command(subcommand)]
    Kmi(KmiCommand),
    /// Read information out of kernel images
    #[command(subcommand)]
    Kernel(KernelCommand),
    /// Module sets extracted from real device firmware
    #[command(subcommand)]
    Modules(ModulesCommand),
    /// Read official full OTA packages online and rebuild single partitions from them (HTTP Range, no full download)
    #[command(subcommand)]
    Ota(OtaCommand),
    /// Check extracted module sets against a kernel without booting anything
    #[command(subcommand)]
    Verify(VerifyCommand),
    /// Build-chain plugins: list them, show one, run one against a finished build
    #[command(subcommand)]
    Plugin(PluginCommand),
    #[command(external_subcommand)]
    ExternalPlugin(Vec<OsString>),
    /// Serve lunar's read-only inspection commands to an AI agent over MCP (stdio): the project,
    /// build plans, profiles, features, devices and `check --all`, as summaries of lunar's JSON
    /// documents. Runs for the project of --project or the current directory; see
    /// docs/en/spec/mcp.md
    #[cfg(all(feature = "mcp", target_os = "linux"))]
    Mcp {
        #[command(subcommand)]
        command: Option<McpCommand>,
    },
    /// Service commands that plugins call: QEMU boots with a plugin's init section
    #[command(subcommand)]
    Qemu(QemuCommand),
    /// Explain where a feature, a Kconfig symbol or a module comes from (vendor, definition,
    /// relations, the layer files that name it) and, with --profile, why a build of that profile
    /// has it (the layer that selected it, the config lines that set it)
    Explain {
        /// A feature ID or alias, a Kconfig symbol (CONFIG_ prefix optional), a module name
        /// (.ko optional), or with --kind code the code of a finding
        subject: String,
        /// What the subject is, when it could be more than one; code: the class and level of a
        /// finding's code (needs no project)
        #[arg(long, value_parser = ["feature", "symbol", "module", "code"])]
        kind: Option<String>,
        /// Explain the subject in a build of this profile
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
        /// Take feature definitions from this working tree instead of the commit locked in lunar.lock
        /// (`ID=` names the repository with features, default lunar; repeatable, once per ID)
        #[arg(long, value_name = "[ID=]DIR", value_parser = VendorDir::parse, action = clap::ArgAction::Append)]
        vendor_dir: Vec<VendorDir>,
    },
    /// Run the checks that need no kernel build (sections vendor, lock, profiles, devices, format,
    /// allow, pins, index) and report every problem. Exit code 4 when a section fails, 1 when lunar itself
    /// fails
    Check {
        /// Run the check command. By default it runs every section.
        /// Use --only to select sections.
        #[arg(long, required = true)]
        all: bool,
        /// Keep every lint an error whatever --warn, --allow, LUNAR_WARN, LUNAR_ALLOW and [lints]
        /// say, and fail on sections that could not run (as under CI)
        #[arg(long)]
        strict: bool,
        /// Skip the sections that need the network (pins)
        #[arg(long)]
        offline: bool,
        /// Run only this section (repeatable): vendor, lock, profiles, devices, format, allow, pins,
        /// index
        #[arg(long, value_name = "SECTION", value_parser = ["vendor", "lock", "profiles", "devices", "format", "allow", "pins", "index"])]
        only: Vec<String>,
        /// Read this working tree of a repository with features in every section instead of its
        /// local clone and the lock (`ID=` names the repository, default lunar; repeatable, once
        /// per ID)
        #[arg(long, value_name = "[ID=]DIR", value_parser = VendorDir::parse, action = clap::ArgAction::Append)]
        vendor_dir: Vec<VendorDir>,
    },
    /// List the exemption, budget and skip entries of the allow/ directories of the build
    /// repository and the vendors
    #[command(subcommand)]
    Allow(AllowCommand),
    /// Format the TOML files of the project (git-tracked and untracked, not ignored) or the named
    /// files and directories: lunar-style, tombi format, lunar-style, with the exclusions of
    /// tombi.toml and .lunar-style.toml. Reads no lunar.lock. Exit 0 clean, 3 when --check finds a
    /// file to format, 4 without tombi.toml or a project, 127 when tombi or git is missing, 1 on any
    /// other error
    Fmt {
        /// Check without writing; print `Would reformat: <path>` for each file to format
        #[arg(long)]
        check: bool,
        /// Files or directories to format instead of the project's TOML files; no project is needed
        #[arg(value_name = "PATH")]
        paths: Vec<PathBuf>,
    },
    /// Print the JSON Schema of a public file format (vendor: vendor.toml; plugin: plugin.toml;
    /// plugin-context: a plugin's context.json; plugin-result: a plugin's result.json; index: an
    /// index repository's index.toml; index-entry: its vendors/<id>.toml), the same with or
    /// without --json
    Schema {
        /// The format
        #[arg(value_name = "NAME", value_parser = ["vendor", "plugin", "plugin-context", "plugin-result", "index", "index-entry"])]
        name: String,
    },
    /// Remove work trees, build outputs and caches from LUNAR_HOME
    Clean {
        /// Remove work trees and temporary files
        #[arg(long)]
        work: bool,
        /// Remove finished builds (dist/)
        #[arg(long)]
        dist: bool,
        /// Remove downloaded sources, toolchains, baselines and ccache
        #[arg(long)]
        cache: bool,
        /// Remove everything including the container storage (the signing key is kept)
        #[arg(long)]
        all: bool,
        /// List what would be removed and how big it is, and remove nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Edit a profile's kernel patches as Git commits and export them to the working tree
    #[command(subcommand)]
    Dev(commands::dev::DevCommand),
    /// Fetch the kernel source of a git source into the bare repository cache
    Fetch {
        /// Source id
        id: String,
        /// Release tag (default: the latest tag matching repo.tag_glob)
        #[arg(long)]
        tag: Option<String>,
        /// Also create a work tree for this build id (work/<build-id>/src)
        #[arg(long, value_name = "BUILD_ID", conflicts_with = "remove_worktree")]
        worktree: Option<String>,
        /// Remove the work tree of this build id
        #[arg(long, value_name = "BUILD_ID")]
        remove_worktree: Option<String>,
    },
}

#[derive(Subcommand)]
enum KernelCommand {
    /// Read the banner, embedded config, exported symbols with CRCs and kallsyms out of a kernel image
    ///
    /// <IMAGE> is an Android boot image (header version 3 or 4) or a raw arm64 Image (plain, gzip or lz4
    /// legacy). The exported symbols and kallsyms are found through the kallsyms tables, so the kernel has to
    /// be built with kallsyms (GKI always is). Use the global --json for the full lists.
    ///
    /// --compare checks the image against one of our builds: configuration options (vendor additions are a
    /// heuristic: an option that is set in the image and unknown to our .config), extra and missing exported
    /// symbols, CRC differences, and functions that kallsyms has and our System.map does not.
    Inspect {
        /// boot.img or kernel Image
        #[arg(value_name = "IMAGE")]
        image: PathBuf,
        /// Compare with a finished build (a build id or profile name in LUNAR_HOME/dist, or a directory)
        #[arg(long, value_name = "BUILD")]
        compare: Option<String>,
    },
}

#[derive(Subcommand)]
enum QemuSkipAction {
    /// List the entries
    List,
    /// Add an entry (or replace the reason of an existing one)
    Add {
        /// Module name without .ko
        module: String,
        /// Why QEMU cannot load it
        #[arg(long)]
        reason: String,
    },
    /// Remove an entry
    Remove {
        /// Module name without .ko
        module: String,
    },
}

#[derive(Subcommand)]
enum ModulesCommand {
    /// Compare replacement modules/vmlinux with stock modules (CRCs, kCFI and heuristic layout)
    ///
    /// Exit 3 on CRC or kCFI mismatches; layout differences are informational.
    Compare(ModulesCompareArgs),
    /// Compare two arm64 modules function by function (instructions with relocated immediates masked)
    ///
    /// For a rebuilt module and its stock binary built by the same compiler. Informational: exit 0.
    CompareFunctions {
        /// Our .ko
        #[arg(long, value_name = "KO")]
        ours: PathBuf,
        /// Stock .ko
        #[arg(long, value_name = "KO")]
        stock: PathBuf,
        /// Also list identical functions in the text output
        #[arg(long)]
        all: bool,
    },
    /// Extract the stock kernel modules from firmware images or unpacked directories into LUNAR_HOME/modules/<name>
    Extract {
        /// boot.img, vendor_boot.img, vendor_dlkm.img, system_dlkm.img (erofs or ext4), dtbo.img or directories;
        /// use <partition>=<path> (boot, vendor_boot, vendor_dlkm, system_dlkm, dtbo) when the type cannot be
        /// told from the path
        #[arg(
            required_unless_present = "ota",
            conflicts_with = "ota",
            value_name = "INPUT"
        )]
        inputs: Vec<String>,
        /// URL of an official full OTA zip: boot, vendor_boot, vendor_dlkm, system_dlkm and dtbo are read from it online
        /// (partitions it does not have are skipped); --device and --firmware default to its metadata
        #[arg(long, value_name = "URL")]
        ota: Option<String>,
        /// With --ota: ignore the cached description and images of that OTA and read them again
        #[arg(long)]
        refresh: bool,
        /// Name of the module set
        #[arg(long)]
        name: String,
        /// Device code name, recorded in meta.toml
        #[arg(long)]
        device: Option<String>,
        /// Firmware version, recorded in meta.toml
        #[arg(long)]
        firmware: Option<String>,
        /// Release line of the firmware's kernel (not detectable from the kernel version string)
        #[arg(long, value_enum, default_value_t = LineArg::Gki)]
        flavor: LineArg,
        /// system_dlkm version directory to use (default: the one that equals the boot image kernel release)
        #[arg(long, value_name = "RELEASE")]
        system_dlkm_release: Option<String>,
        /// Replace an existing module set of the same name
        #[arg(long)]
        force: bool,
    },
    /// List the extracted module sets
    List,
    /// Show the meta.toml summary of a module set
    Show {
        /// Module set name
        name: String,
    },
    /// Pack a module set into a reproducible <name>.tar.gz (meta.toml, stock.config when there is one, and the three partition directories)
    Pack {
        /// Module set name
        name: String,
        /// Archive to write (default: ./<name>.tar.gz)
        #[arg(long, value_name = "FILE")]
        output: Option<PathBuf>,
    },
    /// Show, add or remove the `qemu_skip` entries of a module set: modules that `verify qemu --modules` does not load
    QemuSkip {
        /// Module set name
        name: String,
        #[command(subcommand)]
        action: QemuSkipAction,
    },
    /// Unpack a module set archive into LUNAR_HOME/modules/<name> and check every file against its meta.toml
    Import {
        /// Archive made by `lunar modules pack`
        archive: PathBuf,
        /// Refuse the archive unless its sha256 is this value
        #[arg(long, value_name = "HEX")]
        sha256: Option<String>,
        /// Replace an existing module set of the same name
        #[arg(long)]
        force: bool,
    },
}

#[derive(Args)]
struct ModulesCompareArgs {
    /// Our .ko files, directories of .ko files (non-recursive), or an ET_EXEC/ET_DYN vmlinux
    #[arg(long, required = true, num_args = 1.., value_name = "PATH")]
    ours: Vec<PathBuf>,
    /// Stock module directories (non-recursive); boot and dlkm copies are separate consumers
    #[arg(long, required = true, num_args = 1.., value_name = "DIR")]
    stock: Vec<PathBuf>,
    /// Replaced stock modinfo names (default: our module names); required with vmlinux
    #[arg(long, value_delimiter = ',', num_args = 1.., value_name = "NAME")]
    replace: Vec<String>,
    /// Module.symvers for vmlinux CRCs and imports that do not resolve to supplied objects
    #[arg(long, value_name = "FILE")]
    symvers: Option<PathBuf>,
    /// task_struct vendor-data offset, as hexadecimal (0x...) or decimal; layout is heuristic
    #[arg(long, default_value = "0x1440", value_parser = commands::modules::parse_vendor_base)]
    vendor_base: u64,
}

#[derive(Subcommand)]
enum OtaCommand {
    /// List the partitions of a full OTA package with their sizes and how many bytes each needs to download
    ///
    /// Reads only the zip directory, the payload header and the manifest (a few hundred kilobytes). No
    /// partition data is downloaded. Partitions that use incremental operations are marked.
    List {
        /// URL of the OTA zip (the server must support HTTP Range requests)
        url: String,
        /// Ignore the cached description of this OTA and read it again
        #[arg(long)]
        refresh: bool,
    },
    /// Download partitions of a full OTA package and rebuild them as sha256-verified images
    ///
    /// The images are kept in LUNAR_HOME/cache/ota/<id>/ and reused on later runs (finished partitions are
    /// not downloaded again). Without PARTITION the four module partitions are fetched: boot, vendor_boot,
    /// vendor_dlkm and system_dlkm.
    Fetch {
        /// URL of the OTA zip
        url: String,
        /// Partitions to fetch (default: boot vendor_boot vendor_dlkm system_dlkm)
        #[arg(value_name = "PARTITION")]
        partitions: Vec<String>,
        /// Also copy the images into this directory as <partition>.img
        #[arg(long, value_name = "DIR")]
        output: Option<PathBuf>,
        /// Ignore the cached description and images of this OTA and read them again
        #[arg(long)]
        refresh: bool,
    },
}

#[derive(Subcommand)]
enum PluginCommand {
    /// List the plugins: the project's ([plugins] paths in lunar.toml, default plugins/) and its
    /// vendors', with where each comes from, then the global plugins (`lunar vendor add --global`);
    /// outside a project only the global plugins
    List,
    /// Show a plugin's plugin.toml and where its entry is: the project's plugin of that name, else
    /// the global one
    Show {
        /// Plugin name
        name: String,
    },
    /// Write a new plugin of the project from lunar's templates into the first directory of
    /// [plugins] paths (default plugins/)
    ///
    /// The plugin is sandboxed: plugin.toml and run.sh, a shell entry that reads the context and
    /// writes result.json with one check, whether the build has a kernel Image. With --rust, a Cargo
    /// package on lunar-plugin-api instead, whose binary (cargo build --release in its directory) is
    /// the entry. Nothing that exists is replaced (plugin.exists). See docs/en/guide/plugins.md.
    New {
        /// Plugin name: lower-case letters, digits and '-', at most 63
        name: String,
        /// Write a Rust plugin (a Cargo package) instead of a shell one
        #[arg(long)]
        rust: bool,
    },
    /// Run a plugin against a finished build
    ///
    /// The entry runs in dist/<build-id>/plugins/<name>/<run-id>/ with the context on stdin and in
    /// context.json: in a bubblewrap sandbox for the permissions sandbox (the default) and network, on the
    /// host for host. Without a working bwrap a sandboxed plugin does not run (plugin.sandbox_unavailable),
    /// unless --no-sandbox is given. A cargo entry of a vendor's plugin is built first, offline,
    /// with the same isolation (`lunar plugin fetch` must have fetched its dependencies).
    /// Its output goes to run.log, its result.json is checked and run.json written. Exit codes: 0 passed or
    /// skipped, 3 failed, 4 the plugin refused its arguments or a configuration error, 1 anything else (an
    /// entry crash, a missing or invalid result.json, an exit code that does not match the result, no
    /// sandbox).
    Run {
        /// Plugin name
        name: String,
        /// Build id or profile name
        build: String,
        /// Where this host cannot sandbox a sandbox or network plugin (no working bwrap), run it on the host,
        /// unisolated, with a warning and sandbox_skipped in run.json; a plugin of a vendor or a plugin
        /// repository also needs plugins = "host" for its repository in trust.toml. Where bwrap works, it
        /// changes nothing
        #[arg(long)]
        no_sandbox: bool,
        /// Seconds the entry may run before lunar kills it and every process it started (outcome 1,
        /// timed_out in run.json); overrides timeout of plugin.toml, whose default is 3600
        #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..=lunar_core::plugin::MAX_TIMEOUT))]
        timeout: Option<u64>,
        /// Arguments for the plugin (after --)
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Fetch the Cargo dependencies of the vendors' Rust plugins (cargo fetch --locked): lunar's
    /// plugins on the host for permission host, else in the network sandbox; all Rust plugins of a
    /// vendor without features on the host when it has a usable host Rust plugin, else in the
    /// network sandbox
    ///
    /// No other command uses the network for a vendor plugin: `plugin run` builds a Rust plugin
    /// offline from what this fetched.
    Fetch {
        /// Fetch instead for the Rust plugins with hooks of this working tree of a repository
        /// with features, by its own Cargo.lock, as a build with --vendor-dir runs them (`ID=`
        /// names the repository, default lunar; repeatable, once per ID)
        #[arg(long, value_name = "[ID=]DIR", value_parser = VendorDir::parse, action = clap::ArgAction::Append)]
        vendor_dir: Vec<VendorDir>,
        /// Fetch instead for the global Rust plugins (`lunar vendor add --global`), always in the
        /// network sandbox, into the cache of the global plugins; in a project or outside one
        #[arg(long, conflicts_with = "vendor_dir")]
        global: bool,
    },
    /// Search the plugins of the vendors in the indexes: every word (any case) must be part of the
    /// plugin's name, summary or one of its commands. One line per plugin: its name, permission,
    /// <index>/<id> of its vendor and summary. Works outside a project with the official index
    Search {
        /// Words to look for (default: list every plugin)
        #[arg(value_name = "WORD")]
        words: Vec<String>,
        /// Read the index cache without fetching the indexes first
        #[arg(long)]
        offline: bool,
    },
}

#[derive(Subcommand)]
enum QemuCommand {
    /// Boot a finished build in QEMU like `verify qemu`, with a plugin's piece of init script
    ///
    /// The section file runs after the feature modules are loaded and before the runtime-check paths recorded
    /// in build.json are read; it must not print the marker prefixes the boot check parses (LUNAR-BOOT,
    /// LUNAR-SYSFS, LUNAR-EXISTS, LUNAR-RESULT, LUNAR-DONE, LUNAR-PROBE, LUNAR-BEGIN, LUNAR-MEM, LUNAR-REPLAY, LUNAR-INSMOD). Each --file
    /// goes to /plugin/<DEST> in the initramfs. The report goes to <DIR>/qemu.json and the serial log to
    /// <DIR>/qemu.log; the build's verify/qemu-boot.* files are never written. Exit codes as `verify qemu`.
    Run(QemuRunArgs),
}

#[derive(Args)]
struct QemuRunArgs {
    /// Build id or profile name
    build: String,
    /// Shell script inserted into the init script
    #[arg(long, value_name = "FILE")]
    section: PathBuf,
    /// A file for the initramfs at /plugin/<DEST> (default DEST: the file name; repeated)
    #[arg(long = "file", value_name = "SRC[=DEST]")]
    files: Vec<String>,
    /// Appended to the kernel command line
    #[arg(long, value_name = "EXTRA")]
    cmdline: Option<String>,
    /// Seconds added to --timeout for the section
    #[arg(long, value_name = "SECONDS", default_value_t = 0)]
    extra_timeout: u64,
    /// A feature module (file name) that the boot check does not load, so the section loads it from /lib/modules (repeated)
    #[arg(long = "defer-module", value_name = "FILE")]
    defer_modules: Vec<String>,
    /// Kill QEMU and fail after this many seconds (plus --extra-timeout)
    #[arg(long, value_name = "SECONDS", default_value_t = qemu::DEFAULT_TIMEOUT_SECS)]
    timeout: u64,
    /// Virtual CPUs: a number, auto (half of the cores, all of them on CI), half or all (default: general.jobs)
    #[arg(long, value_parser = Jobs::parse)]
    jobs: Option<Jobs>,
    /// Directory for qemu.json and qemu.log (created when missing)
    #[arg(long, value_name = "DIR")]
    out: PathBuf,
}

#[derive(Subcommand)]
enum VerifyCommand {
    /// Simulate loading the stock modules of a module set against the exported symbols of a kernel
    ///
    /// The kernel comes from exactly one of: a finished build (<BUILD>: a build id in LUNAR_HOME/dist or a
    /// profile name for its newest build), an official STG (--stg), a stock image (--stock), or a symvers
    /// file (--symvers). Exit code 3 means a module of a modules.load list would fail to load (CRC and vermagic
    /// mismatches count only when the build does not force module loading); 4 means the module set does not
    /// match the kernel's flavor or KMI.
    Static {
        /// Build id or profile name
        #[arg(
            value_name = "BUILD",
            required_unless_present_any = ["stg", "symvers", "stock"],
            conflicts_with_all = ["stg", "symvers", "stock"]
        )]
        build: Option<String>,
        /// Module set name (LUNAR_HOME/modules/<name>)
        #[arg(long, value_name = "NAME")]
        modules: String,
        /// Use the official STG file (kmi.stg of the source) of <source id>@<tag> (downloaded once, cached in LUNAR_HOME/cache/stg)
        #[arg(long, value_name = "SOURCE@TAG", conflicts_with_all = ["symvers", "stock"])]
        stg: Option<String>,
        /// Use the stock kernel of the device: the exported symbols and CRCs read out of this boot.img or Image
        #[arg(long, value_name = "IMAGE", conflicts_with = "symvers")]
        stock: Option<PathBuf>,
        /// Use the vmlinux exports of this vmlinux.symvers / Module.symvers file
        #[arg(long, value_name = "FILE")]
        symvers: Option<PathBuf>,
        /// KMI of the symvers file, e.g. android14-6.1:11 (without it the KMI match check is skipped)
        #[arg(long, value_name = "BRANCH:GENERATION", requires = "symvers")]
        kmi: Option<String>,
        /// Flavor of the symvers file (without it the flavor match check is skipped)
        #[arg(long, value_enum, requires = "symvers")]
        flavor: Option<LineArg>,
        /// Extra module names the kernel loads as a no-op (the lunar module blocklist): the load call succeeds but
        /// nothing is loaded. Added to the names recorded in the build's build.json; comma separated, may be
        /// repeated; '-' and '_' are the same
        #[arg(long, value_name = "NAME[,NAME...]", value_delimiter = ',')]
        kernel_blocklist: Vec<String>,
        /// Check even when the flavor or KMI of the module set and the kernel differ
        #[arg(long)]
        ignore_kmi: bool,
        /// Simulate a second time with the modules of DIR (<name>.ko) in place of the stock modules of the same
        /// name; without DIR, the module group members the build kept (dist/<build>/module-groups/*). Exit code 3
        /// also when a replaced module fails or any other module's result changes
        #[arg(long, value_name = "DIR", num_args = 0..=1)]
        swap: Option<Option<PathBuf>>,
    },
    /// Boot a finished build in QEMU (arm64 virt machine, software emulation) and check what the kernel reports
    ///
    /// <BUILD> is a build id in LUNAR_HOME/dist or a profile name for its newest build. The initramfs holds a
    /// busybox init that prints the kernel release, the runtime-check paths recorded in build.json and the result of loading each
    /// module-form feature of the build; the serial output is saved as verify/qemu-boot.log and the report as
    /// verify/qemu-boot.json next to the build. Exit code 3 means a check failed (the kernel panicked, did not
    /// finish in time, or reported something other than the build record); 4 means a bad argument or a build
    /// that cannot be found; 1 means QEMU could not run.
    ///
    /// With --modules the stock modules of a module set are also loaded with insmod, in the order of `verify
    /// static`, and each gets a conclusion (loaded, blocked, rejected, init-failed, crashed, skipped, not-run)
    /// that is compared with the static check. A module that crashes the kernel is recorded and the run restarts
    /// after it. Exit code 3 also means a module of a modules.load list was rejected by the loader or crashed,
    /// or a module on the kernel blocklist was not blocked; init-failed does not fail the run. Reports go to
    /// verify/qemu-<module set>.json and the serial logs to verify/qemu-<module set>[-bootN].log.
    Qemu {
        /// Build id or profile name
        build: String,
        /// Module set name (LUNAR_HOME/modules/<name>): load its stock modules too
        #[arg(long, value_name = "NAME")]
        modules: Option<String>,
        /// Also load the modules the load model does not load (after the listed ones)
        #[arg(long, requires = "modules")]
        all: bool,
        /// Check even when the flavor or KMI of the module set and the kernel differ
        #[arg(long, requires = "modules")]
        ignore_kmi: bool,
        /// Kill QEMU and fail after this many seconds (with --modules: per boot, plus 2 seconds per module of that boot)
        #[arg(long, value_name = "SECONDS", default_value_t = qemu::DEFAULT_TIMEOUT_SECS)]
        timeout: u64,
        /// Virtual CPUs: a number, auto (half of the cores, all of them on CI), half or all (default: general.jobs)
        #[arg(long, value_parser = Jobs::parse)]
        jobs: Option<Jobs>,
    },
}

#[derive(Subcommand)]
enum AllowCommand {
    /// List every entry with its expiry and the problems of the entries (format, expired,
    /// unused, overdue review); read-only, exit code 0
    List {
        /// Only permanent entries (expires = "never")
        #[arg(long)]
        permanent: bool,
        /// Only entries that expire within this many days, expired ones included
        #[arg(long, value_name = "DAYS")]
        expiring: Option<u32>,
        /// Read this working tree of a repository with features instead of its local clone
        /// (`ID=` names the repository, default lunar; repeatable, once per ID)
        #[arg(long, value_name = "[ID=]DIR", value_parser = VendorDir::parse, action = clap::ArgAction::Append)]
        vendor_dir: Vec<VendorDir>,
    },
    /// Compare the entries of allow/ with a git revision: what loosens a check (new entries,
    /// higher budgets, later or permanent expiry) and what tightens one; Markdown for a CI job
    /// summary, read-only, exit code 0
    Diff {
        /// The git revision to compare with (a commit, branch or tag)
        #[arg(long, value_name = "REV")]
        base: String,
        /// Compare this working tree of a repository with features (every vendor's allow/)
        /// instead of the build repository's allow/ (of the --vendor repository; `ID=` selects
        /// that repository when --vendor is left out)
        #[arg(long, value_name = "[ID=]DIR", value_parser = VendorDir::parse)]
        vendor_dir: Option<VendorDir>,
        /// Compare the allow/ of this repository with features (an entry of lunar.toml without
        /// ref): its local clone, or the tree of --vendor-dir
        #[arg(long, value_name = "ID")]
        vendor: Option<String>,
    },
}

#[derive(Subcommand)]
enum VendorCommand {
    /// Lock the commit of the local vendor clone's main branch in lunar.lock
    Lock,
    /// Show the locked vendor commit and the state of the local clone
    Show {
        /// Show the global vendors instead: ID, tag, commit and plugins of each, and a newer
        /// release that the index cache lists. Works outside a project; reads no project
        #[arg(long)]
        global: bool,
    },
    /// Add vendors from the indexes: choose each release (the latest that this lunar can use, or
    /// @<tag>), add the vendors without features that their hard requires need, fetch each tag in
    /// an isolated repository and check it against the commit the index pins, import it into the
    /// local clone (created when missing), lock the new vendors only through the trust check, then
    /// write lunar.toml and check out the clones it created. Works in a project without the lunar
    /// vendor when it adds lunar
    Add {
        /// [<index>/]<id>[@<tag>], as `lunar vendor search` lists it
        #[arg(value_name = "[INDEX/]ID[@TAG]", required = true)]
        vendors: Vec<String>,
        /// The local clone of the one vendor named, relative to the project directory (default:
        /// ../<last part of its URL>)
        #[arg(long, value_name = "DIR")]
        local: Option<String>,
        /// Add a yanked release named with @<tag>
        #[arg(long)]
        allow_yanked: bool,
        /// Install vendors without features of the official index for lunar's user instead,
        /// whose command plugins run in every project and outside one: shows the plugins and asks
        /// on the terminal before it writes (refused without one, or with --json). Works outside
        /// a project; reads no project
        #[arg(long, conflicts_with = "local")]
        global: bool,
    },
    /// Move vendors of lunar.toml to another release of the indexes: each entry with a tag whose
    /// URL an index lists (the others are skipped with a note) goes to its latest release that this
    /// lunar can use, or to --tag. Prints the differences of the plugins between the releases, adds
    /// the vendors without features that the new release hard-requires, fetches and checks each
    /// tag as `lunar vendor add` does, locks the changed vendors only through the trust check, then
    /// writes lunar.toml. An existing clone is never checked out: the command prints the checkout
    Update {
        /// Vendor IDs of lunar.toml (default: every entry with a tag that an index lists)
        #[arg(value_name = "ID")]
        ids: Vec<String>,
        /// The release of the one vendor named
        #[arg(long, value_name = "TAG")]
        tag: Option<String>,
        /// Use a yanked release named with --tag
        #[arg(long)]
        allow_yanked: bool,
        /// Move global vendors instead (default: every one): a change to their plugins other than
        /// the commit is shown and asked on the terminal (refused without one); the rest is
        /// written without asking, and a missing bare repository or tag of the installed release
        /// is imported again
        #[arg(long)]
        global: bool,
    },
    /// Remove a vendor from lunar.toml and its rows (and its plugins' rows) from lunar.lock; the
    /// other vendors stay at their locked commits. Refused for lunar and for a vendor that another
    /// listed vendor hard-requires. The local clone and trust.toml are left as they are
    Remove {
        /// The vendor ID of lunar.toml
        #[arg(value_name = "ID")]
        id: String,
        /// Remove a global vendor and its plugins instead, once the terminal confirms it; its
        /// bare repository stays
        #[arg(long)]
        global: bool,
    },
    /// Search the indexes for vendors: every word (any case) must be part of the vendor's ID,
    /// name, description, or the name or a command of one of its plugins. One line per vendor:
    /// <index>/<id>, its latest release that this lunar can use, its kind and description;
    /// (listed) marks a vendor that lunar.toml lists. Works outside a project with the official
    /// index
    Search {
        /// Words to look for (default: list every vendor)
        #[arg(value_name = "WORD")]
        words: Vec<String>,
        /// Read the index cache without fetching the indexes first
        #[arg(long)]
        offline: bool,
    },
    /// Show a vendor of the indexes: its URL, owners, releases (yanked ones with the reason,
    /// the ones that need a newer lunar marked), and what its latest usable release requires and
    /// which plugins it has. Works outside a project with the official index
    Info {
        /// <index>/<id>, or <id> when only one repository has that ID
        #[arg(value_name = "[INDEX/]ID")]
        vendor: String,
        /// Read the index cache without fetching the indexes first
        #[arg(long)]
        offline: bool,
    },
    /// List the features of the local vendor clone's working tree: ID, modes, branches and aliases
    List {
        /// Group the features by directory and show the subsystem.toml titles
        #[arg(long)]
        tree: bool,
        /// Read this working tree instead of the local clone (of the --vendor repository; `ID=`
        /// selects that repository when --vendor is left out)
        #[arg(long, value_name = "[ID=]DIR", value_parser = VendorDir::parse)]
        vendor_dir: Option<VendorDir>,
        /// The repository with features to read: an entry of lunar.toml without ref (default
        /// lunar)
        #[arg(long, value_name = "ID")]
        vendor: Option<String>,
    },
    /// Check the feature definitions of the local vendor clone's working tree, one line per problem:
    /// <code> <level> <file>[:<line>] <message>. Exit code 4 when there is an error; warnings and
    /// notes do not fail
    Check {
        /// Feature IDs or aliases to check (default: every feature)
        #[arg(value_name = "ID")]
        ids: Vec<String>,
        /// Check kernel symbols against this source's tree at its commit locked in lunar.lock, read
        /// from the git objects of `lunar fetch` (without them the symbols are reported as N-UNCHECKED)
        #[arg(long, value_name = "SOURCE")]
        source: Option<String>,
        /// Read this working tree instead of the local clone (of the --vendor repository; `ID=`
        /// selects that repository when --vendor is left out)
        #[arg(long, value_name = "[ID=]DIR", value_parser = VendorDir::parse)]
        vendor_dir: Option<VendorDir>,
        /// The repository with features to read: an entry of lunar.toml without ref (default
        /// lunar)
        #[arg(long, value_name = "ID")]
        vendor: Option<String>,
    },
    /// Rewrite the goldens that the sources determine, for review in the diff: the unsafe
    /// budget entries in each owning vendor's allow/ and each feature's abi/crc-pins.txt. Scans
    /// every selected feature first and writes nothing when a scan is incomplete or an entry
    /// needs a hand-written reason; writes only files that change. The vendor tree must be the
    /// top of a git working tree
    Bless {
        /// Feature IDs or aliases to bless (default: every feature, or only the features of
        /// --renew)
        #[arg(value_name = "ID")]
        ids: Vec<String>,
        /// Read and write this working tree instead of the local clone (of the --vendor
        /// repository; `ID=` selects that repository when --vendor is left out)
        #[arg(long, value_name = "[ID=]DIR", value_parser = VendorDir::parse)]
        vendor_dir: Option<VendorDir>,
        /// The repository with features to read: an entry of lunar.toml without ref (default
        /// lunar)
        #[arg(long, value_name = "ID")]
        vendor: Option<String>,
        /// Set today as the review date of every CRC pin of these features (blessed too), after
        /// checking that the pins still hold, for example on a new KMI branch
        #[arg(long, value_name = "ID", num_args = 1..)]
        renew: Vec<String>,
    },
    /// Print the files generated for a v2 feature (Kconfig and Kbuild, or the module form's Kbuild;
    /// with [rust.bindgen] ffi_bindings.rs in the FFI boundary of its header, which includes the
    /// bindgen output; with [general] generate_modinfo the modinfo block appended to a source),
    /// each after a `==> <path> <==` line (`==> <path> (appended) <==` for the block)
    Render {
        /// Feature ID or alias
        #[arg(value_name = "ID")]
        name: String,
        /// Read this working tree instead of the local clone (of the --vendor repository; `ID=`
        /// selects that repository when --vendor is left out)
        #[arg(long, value_name = "[ID=]DIR", value_parser = VendorDir::parse)]
        vendor_dir: Option<VendorDir>,
        /// The repository with features to read: an entry of lunar.toml without ref (default
        /// lunar)
        #[arg(long, value_name = "ID")]
        vendor: Option<String>,
        /// builtin (default) or module
        #[arg(long, value_name = "MODE", default_value = "builtin", value_parser = ["builtin", "module"])]
        mode: String,
        /// Render a host with the contribution of this feature to it (repeatable)
        #[arg(long = "with", value_name = "ID")]
        with: Vec<String>,
    },
}

#[derive(Subcommand)]
enum IndexCommand {
    /// Check the index, one line per problem: <code> <level> <file> <message>. Checks the format
    /// and policy of every file without the network; with --base, also what the base merged and
    /// each release that it does not have; reads the named entries' releases from their remotes.
    /// Exit code 4 when there is an error
    Check {
        /// A commit of the index repository that passed the check, usually the base of a pull
        /// request: what it merged must stay, its index.toml decides which URLs are allowed, and
        /// only the releases it does not have are read from their remotes
        #[arg(long, value_name = "REV")]
        base: Option<String>,
        /// Entries whose releases are read from their remotes (without --base: every release;
        /// with --base: only the new releases of these entries)
        #[arg(value_name = "ID")]
        ids: Vec<String>,
    },
    /// Add a row to derived/<id>.toml for each release of vendors/<id>.toml that it does not
    /// have yet, read from the remote; rows that are there are kept as they are. Exit code 4
    /// when a release could not be read; nothing of that entry is written
    Bless {
        /// Entries to bless (default: every entry)
        #[arg(value_name = "ID")]
        ids: Vec<String>,
    },
    /// Fetch the main branch of each index that the project reads into the cache of lunar's user
    /// ($XDG_CACHE_HOME/lunar/index): the official index lunar, then the index entries of
    /// lunar.toml; outside a project the official one only. One line per index: its name, URL,
    /// commit and entries, or why it was not fetched. Exit code 1 when an index could not be
    /// fetched, 4 when one does not load; the others are fetched all the same
    Update,
    /// List the indexes that the project reads, with the commit in the cache and when it was
    /// fetched; nothing is fetched
    List,
}

#[derive(Subcommand)]
enum DeviceCommand {
    /// List the devices: SoC, OEM and the status and source of every branch
    List,
    /// Show the SoC, OEM and device layers of a device branch and the OEM OS version and stock
    /// layers of each stock file as written, or merged with --resolved, once per stock file
    /// (features in build order, defconfig values, vendor_slots), each item with its layer
    Show {
        /// Device ID (boards/device/<id>/device.toml)
        device: String,
        /// KMI branch ([kernel."<branch>"])
        branch: String,
        /// Show the merged result instead of the layers
        #[arg(long)]
        resolved: bool,
    },
    /// Report what is missing for a device branch, one line per item: <code> <status> <subject>
    /// [<layer>] <reason>, status ok, gap or unchecked. Exit code 4 when there is a gap (with
    /// --strict also when something is unchecked), 1 when the tool fails, otherwise 0
    Gaps {
        /// Device ID (boards/device/<id>/device.toml)
        device: String,
        /// KMI branch ([kernel."<branch>"])
        branch: String,
        /// Run git apply --check of the selected features' patches against the source tree
        #[arg(long)]
        apply_check: bool,
        /// Treat unchecked items as failures
        #[arg(long)]
        strict: bool,
        /// A local kernel tree of the source (default: its commit locked in lunar.lock, read from
        /// the git objects of `lunar fetch`)
        #[arg(long, value_name = "DIR")]
        kernel_dir: Option<PathBuf>,
        /// Take feature definitions from this working tree instead of the commit locked in lunar.lock
        /// (`ID=` names the repository with features, default lunar; repeatable, once per ID)
        #[arg(long, value_name = "[ID=]DIR", value_parser = VendorDir::parse, action = clap::ArgAction::Append)]
        vendor_dir: Vec<VendorDir>,
        /// Merge this profile as the profile layer, with the stock it names; it must name the
        /// device with the branch's source (default: the only profile in profiles/ that does,
        /// else none, and each stock file of the device is checked in turn)
        #[arg(long, value_name = "NAME")]
        profile: Option<String>,
    },
}

/// The hidden helper of `lunar mcp`.
#[cfg(all(feature = "mcp", target_os = "linux"))]
#[derive(Subcommand)]
enum McpCommand {
    /// Run a job that `lunar mcp` started (started by the server, never by hand)
    #[command(hide = true)]
    RunJob {
        /// The job ID
        id: String,
    },
}

#[derive(Subcommand)]
enum ProfileCommand {
    /// List the profiles of the project (profiles/*.toml, subdirectories included) with the
    /// source, device and profile each extends; nothing is resolved
    List,
    /// Show a profile as written, or with --resolved what a build of it uses: the final
    /// feature IDs in build order (device layers merged, aliases resolved, the features that build
    /// hooks select) with their config and params values, the config fragment lines in order, the
    /// modules the build expects not to load and the merged kernel command line, each with its
    /// layer; --origin adds the board file line. Nothing is built; the vendor source is read like
    /// `lunar build` reads it
    Show {
        /// Profile name
        profile: String,
        /// Show the resolved features, config lines and modules not loaded
        #[arg(long)]
        resolved: bool,
        /// Show the board file line of each resolved item (implies --resolved)
        #[arg(long)]
        origin: bool,
        /// Take feature definitions from this working tree instead of the commit locked in lunar.lock
        /// (`ID=` names the repository with features, default lunar; repeatable, once per ID)
        #[arg(long, value_name = "[ID=]DIR", value_parser = VendorDir::parse, action = clap::ArgAction::Append)]
        vendor_dir: Vec<VendorDir>,
    },
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Print lunar.toml as written, or with --resolved every value with where it comes from
    /// (lunar's default, lunar.toml, the environment or the command line)
    Show {
        /// Show the values the commands use and their origin
        #[arg(long)]
        resolved: bool,
    },
}

#[derive(Subcommand)]
enum ToolCommand {
    /// Build the lunar that lunar.lock [lunar] pins (or --commit) from its build repository
    /// (the pin's url, lunar's own when it has none; without a pin lunar.toml [tool] url, else
    /// lunar's own; another one needs trust.toml plugins = "host") into
    /// .lunar/tool/<commit>/bin/lunar and record it in
    /// $XDG_DATA_HOME/lunar/installed.toml. The commit must be on a branch or tag of the
    /// repository. Each run fetches and builds from scratch (cargo build --release --locked)
    Install {
        /// The full commit to install instead of the pinned one
        #[arg(long, value_name = "SHA")]
        commit: Option<String>,
    },
    /// The lunars installed into this project: commit, whether lunar.lock pins it, whether the
    /// record of lunar's user has it and whether the binary still matches the record
    List,
}

#[derive(Subcommand)]
enum TrustCommand {
    /// List every source that needs trust: its kind, URL, declarer, where it is written,
    /// whether trust.toml has it and its plugin level
    List,
    /// Trust a source (stored normalized), or change the plugin level of a trusted one
    Add {
        /// The repository URL
        url: String,
        /// The most a plugin from this repository may do (default: none for a new entry; an
        /// existing entry keeps its level)
        #[arg(long, value_enum, value_name = "LEVEL")]
        plugins: Option<PluginArg>,
        /// Let the repository put code into the kernel build (a repository with features), once
        /// each commit that lunar.lock locks from it is on the main branch of its URL
        #[arg(long)]
        features: bool,
    },
    /// Write trust.toml with every source that needs trust now; refuses when it exists
    Init,
}

#[derive(Clone, Copy, ValueEnum)]
enum PluginArg {
    None,
    Sandbox,
    Network,
    Host,
}

impl From<PluginArg> for lunar_core::config::trust::PluginLevel {
    fn from(value: PluginArg) -> Self {
        match value {
            PluginArg::None => Self::None,
            PluginArg::Sandbox => Self::Sandbox,
            PluginArg::Network => Self::Network,
            PluginArg::Host => Self::Host,
        }
    }
}

#[derive(Subcommand)]
enum Ak3Command {
    /// Resolve the pinned AnyKernel3 commit, fetch it into LUNAR_HOME and record it in lunar.lock
    Fetch {
        /// Resolve [ak3] ref again instead of reusing the commit in lunar.lock
        #[arg(long)]
        update: bool,
    },
}

#[derive(Subcommand)]
enum ExternalCommand {
    /// Resolve the refs of `external` and write the commits into lunar.lock
    Lock {
        /// External ids (default: all)
        ids: Vec<String>,
    },
    /// List the externals, their locked commits and whether they are fetched
    Show,
    /// Fetch the locked commits into LUNAR_HOME/cache/external/<id>
    Fetch {
        /// External ids (default: all)
        ids: Vec<String>,
    },
}

#[derive(Subcommand)]
enum DevicesCommand {
    /// Resolve the ref of each `devices` entry and write the commits into lunar.lock
    Lock,
    /// List the device data repositories, their locked and fetched commits and the module sets
    /// each provides, with whether each is installed and matches
    Show,
    /// Fetch the locked commits into LUNAR_HOME/cache/devices/ (metadata only), then download and
    /// import the module sets of the profiles' devices that are missing or differ
    Fetch {
        /// Profile whose device's module set to install (repeatable; default: every module set of
        /// every device of the project)
        #[arg(long = "profile", value_name = "PROFILE")]
        profiles: Vec<String>,
    },
}

#[derive(Subcommand)]
enum KmiCommand {
    /// Compare a finished build with the official CRCs, the baseline and the symbol lists
    Check {
        /// Build id (a directory in LUNAR_HOME/dist)
        build_id: String,
        /// Baseline directory (default: the baseline of the build's tag and toolchains)
        #[arg(long, value_name = "DIR")]
        baseline: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ContainerCommand {
    /// Build the image from the Containerfile compiled into lunar (network allowed for this step only)
    Build,
    /// Show the engine, storage driver and whether the image is built
    Status,
}

#[derive(Subcommand)]
enum RunnerCommand {
    /// Run a smoke test inside the selected runner
    Check {
        /// Source whose locked toolchains are mounted
        #[arg(long, default_value = "android14-6.1")]
        source: String,
    },
}

#[derive(Subcommand)]
enum ToolchainCommand {
    /// Download the toolchain components of a source and record them in lunar.lock
    Fetch {
        #[command(flatten)]
        selection: Selection,
        /// How to download: gitiles archive, sparse git checkout, or archive with sparse fallback
        #[arg(long, value_enum, default_value_t = MethodArg::Auto)]
        method: MethodArg,
        /// Resolve the prebuilts branches again instead of reusing the commits in lunar.lock
        #[arg(long)]
        update: bool,
    },
    /// List downloaded toolchains
    List,
}

#[derive(Clone, Copy, ValueEnum)]
enum MethodArg {
    Auto,
    Archive,
    Sparse,
}

impl From<MethodArg> for Method {
    fn from(value: MethodArg) -> Self {
        match value {
            MethodArg::Auto => Method::Auto,
            MethodArg::Archive => Method::Archive,
            MethodArg::Sparse => Method::Sparse,
        }
    }
}

#[derive(Subcommand)]
enum SourcesCommand {
    /// List configured sources
    List,
    /// Show the resolved configuration of a source
    Show {
        /// Source id
        id: String,
    },
    /// Compare a source's configuration with the upstream kernel tree
    Check {
        #[command(flatten)]
        selection: Selection,
        /// Check this release tag instead of the branch head (git sources only)
        #[arg(long, conflicts_with = "all")]
        tag: Option<String>,
    },
    /// Print the prebuilts branch suggested by the kernel manifest (no file edits)
    Sync {
        #[command(flatten)]
        selection: Selection,
    },
    /// List the release tags of a git source, oldest first
    Tags {
        /// Source id
        id: String,
    },
    /// Compare the project's sources/<id>.toml and toolchains.toml with the templates of this
    /// lunar, key by key: ~ the template has another value, + only the template has the key, .
    /// the project's own (kept, also a table where the template has another type). Reads the
    /// files without loading the project. With --apply, take the template's values (all, or the
    /// --key ones) into the files, keeping the project's own keys, array items, comments and
    /// layout
    Diff {
        /// Source ids (default: toolchains.toml and every sources/*.toml of the project)
        ids: Vec<String>,
        /// Write the template's values into the project files
        #[arg(long)]
        apply: bool,
        /// With --apply, take only this key, as the comparison prints it (repeated)
        #[arg(long = "key", value_name = "KEY", requires = "apply")]
        keys: Vec<String>,
    },
}

#[derive(Args)]
struct Selection {
    /// Source id
    #[arg(required_unless_present = "all", conflicts_with = "all")]
    id: Option<String>,
    /// Use all sources
    #[arg(long)]
    all: bool,
}

#[derive(Subcommand)]
enum VersionCommand {
    /// Compute the next product version of a release line
    Next {
        #[arg(value_enum)]
        line: LineArg,
        #[arg(long, value_enum, default_value_t = ChannelArg::Stable)]
        channel: ChannelArg,
        /// Release date (default: today, UTC)
        #[arg(long, value_name = "YYYY-MM-DD", value_parser = parse_date)]
        date: Option<Date>,
    },
    /// Compute the kernel release string (uname -r) of a profile, for a release channel (default:
    /// nightly) or a product version; the release gate of external channels is not run (see
    /// `lunar build --plan`)
    Uname {
        /// Profile name
        profile: String,
        /// Release channel of [release] channels in lunar.toml, whose template gives the uname
        /// (default: nightly); {x} is the next build of the week, which nothing records
        #[arg(long, value_name = "NAME", conflicts_with = "version")]
        channel: Option<String>,
        /// Product version, e.g. 2026.10.1, 2026.10.1-beta.1 or nightly.20261023, with the uname
        /// format of product versions instead of a release channel
        #[arg(long, value_parser = parse_version)]
        version: Option<ProductVersion>,
        /// {n} of the channel's template (the build of the day, from 1) instead of counting the
        /// release tags of the line's public_repo; only for a channel whose template has {n}
        #[arg(long, value_name = "N", conflicts_with = "version", value_parser = clap::value_parser!(u32).range(1..))]
        day_number: Option<u32>,
        /// Kernel version, e.g. 6.1.141 (default: cached by `lunar sources check`)
        #[arg(long, value_name = "X.Y.Z")]
        kernel_version: Option<String>,
        /// Build commit: required for nightly versions; {commit} of a channel (default: HEAD of
        /// the build repository)
        #[arg(long, value_name = "SHA")]
        build_sha: Option<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum LineArg {
    Gki,
    Ogki,
}

impl From<LineArg> for Flavor {
    fn from(value: LineArg) -> Self {
        match value {
            LineArg::Gki => Flavor::Gki,
            LineArg::Ogki => Flavor::Ogki,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum ChannelArg {
    Stable,
    Beta,
    Nightly,
}

impl From<ChannelArg> for Channel {
    fn from(value: ChannelArg) -> Self {
        match value {
            ChannelArg::Stable => Channel::Stable,
            ChannelArg::Beta => Channel::Beta,
            ChannelArg::Nightly => Channel::Nightly,
        }
    }
}

fn parse_date(value: &str) -> Result<Date, String> {
    value.parse()
}

fn parse_version(value: &str) -> Result<ProductVersion, String> {
    value.parse()
}

/// `--vendor-dir [<id>=]<dir>`: a vendor working tree, for the vendor `id`
/// (lunar when left out). Text before the first `=` is an ID only when it is
/// a valid vendor ID, so write `./a=b` for a directory named `a=b`.
#[derive(Debug, Clone)]
struct VendorDir {
    id: Option<String>,
    dir: PathBuf,
}

impl VendorDir {
    fn parse(value: &str) -> Result<Self, String> {
        let (id, dir) = match value.split_once('=') {
            Some((id, dir)) if is_vendor_id(id) => (Some(id.to_string()), dir),
            _ => (None, value),
        };
        if dir.is_empty() {
            return Err("the directory must not be empty".to_string());
        }
        Ok(Self {
            id,
            dir: PathBuf::from(dir),
        })
    }
}

/// The repository with features of the `vendor` source of a command
/// plugin (`--vendor`, [`selected_args`]) and the input that gives its
/// working tree, checked as that repository's, when `--vendor-dir` names
/// one; without it the command reads the locked commit.
fn vendor_source(
    ctx: &Context,
    vendor: Option<&str>,
    arg: &Option<VendorDir>,
) -> Result<(String, VendorInput)> {
    let (id, dir) = selected_args(vendor, arg)?;
    let input = VendorInput::locked();
    let entry = lunar_core::build::vendor::selected_entry(&ctx.project, &ctx.home, &input, &id)?;
    Ok(match dir {
        None => (id, input),
        Some(dir) => {
            let dir = lunar_core::build::vendor::checked_tree(
                &ctx.project,
                &ctx.home,
                &input,
                entry,
                &dir,
            )?;
            let input = input.with_tree(&id, dir);
            (id, input)
        }
    })
}

/// `--vendor` and the one `--vendor-dir` of a command that reads one
/// repository with features: the ID of that repository (`--vendor`, else
/// the ID of `--vendor-dir ID=DIR`, else lunar) and its working tree. A
/// `--vendor-dir` that names another ID than `--vendor` is an error.
fn selected_args(
    vendor: Option<&str>,
    arg: &Option<VendorDir>,
) -> Result<(String, Option<PathBuf>)> {
    let named = arg.as_ref().and_then(|arg| arg.id.as_deref());
    if let (Some(vendor), Some(named)) = (vendor, named)
        && vendor != named
    {
        return Err(ConfigError::new(format!(
            "--vendor {vendor} selects repository {vendor}, but --vendor-dir names repository {named}"
        ))
        .with_code("vendor.directory_invalid")
        .with_hint("pass --vendor-dir <dir>, or <id>=<dir> with the ID of --vendor, for the repository that --vendor selects")
        .with_next("lunar vendor show")
        .into());
    }
    let id = vendor.or(named).unwrap_or(LUNAR_VENDOR).to_string();
    Ok((id, arg.as_ref().map(|arg| arg.dir.clone())))
}

/// The repository with features that a command of one repository reads
/// ([`selected_args`], [`lunar_core::build::vendor::select`]).
fn select(
    ctx: &Context,
    vendor: Option<&str>,
    arg: &Option<VendorDir>,
) -> Result<lunar_core::build::vendor::Selected> {
    let (id, dir) = selected_args(vendor, arg)?;
    lunar_core::build::vendor::select(
        &ctx.project,
        &ctx.home,
        &VendorInput::locked(),
        &id,
        dir.as_deref(),
    )
}

/// The vendor input of the repeatable `--vendor-dir` of a command that
/// reads every repository with features: each ID once (lunar when left
/// out), each the ID of a lunar.toml entry locked at one commit, each tree
/// checked ([`lunar_core::build::vendor::working_tree_of`]).
fn vendor_input(ctx: &Context, args: &[VendorDir]) -> Result<VendorInput> {
    let mut input = VendorInput::locked();
    for arg in args {
        let id = arg.id.as_deref().unwrap_or(LUNAR_VENDOR);
        if input.tree(id).is_some() {
            return Err(
                ConfigError::new(format!("--vendor-dir names vendor {id} twice"))
                    .with_code("vendor.directory_invalid")
                    .with_hint("pass one --vendor-dir for each repository with features")
                    .with_next("lunar vendor show")
                    .into(),
            );
        }
        let single = ctx.project.config.single_vendors();
        let Some(entry) = single.iter().find(|entry| entry.id == id) else {
            let known = ctx.project.config.vendor(id).is_some();
            return Err(ConfigError::new(if known {
                format!("--vendor-dir {id}=: vendor {id} is locked per KMI branch (it has a ref); only a vendor locked at one commit is read from a working tree")
            } else {
                format!("--vendor-dir {id}=: lunar.toml lists no vendor {id:?}")
            })
            .with_code("vendor.unknown")
            .with_hint("use the ID of a repository with features of lunar.toml, or leave the ID out for lunar")
            .with_next("lunar vendor show")
            .into());
        };
        let dir = lunar_core::build::vendor::working_tree_in(
            &ctx.project,
            &ctx.home,
            &input,
            entry,
            &arg.dir,
        )?;
        input = input.with_tree(id, dir);
    }
    Ok(input)
}

/// The global options of `cli` that choose the project, home, runner and
/// toolchain a command works on.
fn input_options(cli: &Cli) -> Vec<std::ffi::OsString> {
    let mut options = Vec::new();
    let mut option = |name: &str, value: std::ffi::OsString| {
        options.push(name.into());
        options.push(value);
    };
    if let Some(project) = &cli.project {
        option("--project", project.clone().into_os_string());
    }
    if let Some(home) = &cli.home {
        option("--home", home.clone().into_os_string());
    }
    if let Some(runner) = cli.runner.and_then(|r| r.to_possible_value()) {
        option("--runner", runner.get_name().into());
    }
    if let Some(toolchain) = cli.toolchain.and_then(|t| t.to_possible_value()) {
        option("--toolchain", toolchain.get_name().into());
    }
    if cli.allow_tool_mismatch {
        options.push("--allow-tool-mismatch".into());
    }
    options
}

fn usage_error(err: clap::Error, json: bool) -> ExitCode {
    if json {
        let err = anyhow::Error::new(err).coded(
            ErrorDetails::new("cli.usage")
                .hint("check the command syntax and required arguments")
                .next("lunar --help")
                .exit_code(EXIT_CONFIG),
        );
        Output::new(true).error(&err, &error_report(&err));
    } else {
        let _ = err.print();
    }
    ExitCode::from(EXIT_CONFIG)
}

fn command_argument_error(err: anyhow::Error, json: bool) -> ExitCode {
    Output::new(json).error(&err, &error_report(&err));
    ExitCode::from(EXIT_CONFIG)
}

/// The width that tables, `key: value` lines and help text wrap to: on a
/// terminal without `--json`, `COLUMNS` or the terminal's width (else 80);
/// `None` elsewhere, where every line stays as it is written.
fn wrap_width(json: bool) -> Option<usize> {
    (!json && std::io::stdout().is_terminal()).then(|| {
        let terminal = terminal_size::terminal_size_of(std::io::stdout())
            .map(|(width, _)| usize::from(width.0));
        progress::width(std::env::var("COLUMNS").ok().as_deref(), terminal)
    })
}

/// The command line parser, with help and usage errors wrapped like the
/// rest of the output: never in a pipe or with `--json` (a `0` width), so
/// that they do not depend on `COLUMNS` there.
fn parser(args: &[OsString]) -> clap::Command {
    let json = args.iter().any(|arg| arg == "--json");
    Cli::command().term_width(wrap_width(json).unwrap_or(0))
}

/// `args` parsed by [`parser`].
fn parse<I, T>(args: &[OsString], words: I) -> Result<Cli, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let mut command = parser(args);
    let mut matches = command.try_get_matches_from_mut(words)?;
    Cli::from_arg_matches_mut(&mut matches).map_err(|err| err.format(&mut command))
}

fn plugin_help(args: &[OsString]) -> Option<Cli> {
    let matches = parser(args)
        .disable_help_subcommand(true)
        .try_get_matches_from(args)
        .ok()?;
    let cli = Cli::from_arg_matches(&matches).ok()?;
    match &cli.command {
        Command::ExternalPlugin(words) if words.len() == 2 && words[0] == "help" => Some(cli),
        _ => None,
    }
}

fn invalid_external_name(args: &[OsString]) -> Option<bool> {
    for (index, arg) in args.iter().enumerate().skip(1) {
        if arg.to_str().is_some() {
            continue;
        }
        let name = arg.to_string_lossy();
        let prefix = args[..index]
            .iter()
            .map(OsString::as_os_str)
            .chain([OsStr::new(name.as_ref())]);
        if let Ok(cli) = parse(args, prefix)
            && let Command::ExternalPlugin(words) = cli.command
            && words.len() == 1
            && words[0] == name.as_ref()
        {
            return Some(cli.json || commands::command::tail_json(&args[index + 1..]));
        }
    }
    None
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().collect();
    // Inside the sandbox probe lunar only prints its user namespace.
    if args
        .get(1)
        .is_some_and(|a| a == lunar_core::plugin::sandbox::PROBE_HELPER)
    {
        std::process::exit(lunar_core::plugin::sandbox::probe_helper());
    }
    // Inside a plugin's sandbox lunar only starts the entry.
    if args
        .get(1)
        .is_some_and(|a| a == lunar_core::plugin::run::EXEC_HELPER)
    {
        std::process::exit(lunar_core::plugin::run::exec_entry(&args[2..]));
    }
    let (mut cli, help_error) = match parse(&args, &args) {
        Ok(cli) => (cli, None),
        Err(err) => {
            if !err.use_stderr() {
                err.exit();
            }
            if err.kind() == ErrorKind::InvalidSubcommand
                && let Some(cli) = plugin_help(&args)
            {
                (cli, Some(err))
            } else if err.kind() == ErrorKind::InvalidUtf8
                && let Some(json) = invalid_external_name(&args)
            {
                return command_argument_error(
                    commands::command::invalid(
                        "the command name and its arguments must be valid UTF-8",
                    )
                    .into(),
                    json,
                );
            } else {
                return usage_error(err, args.iter().any(|arg| arg == "--json"));
            }
        }
    };
    let help = help_error.is_some();
    let external = if let Command::ExternalPlugin(words) = &cli.command {
        let words = if help { &words[1..] } else { words };
        cli.json |= commands::command::tail_json(&words[1..]);
        let invocation = match commands::command::Invocation::parse(words, cli.json, help) {
            Ok(invocation) => invocation,
            Err(err) => return command_argument_error(err, cli.json),
        };
        if !help
            && let Err(err) = parser(&args)
                .external_subcommand_value_parser(Resettable::Reset)
                .allow_external_subcommands(false)
                .try_get_matches_from([args[0].as_os_str(), OsStr::new(invocation.name())])
            && err.get(ContextKind::SuggestedSubcommand).is_some()
        {
            return usage_error(err, cli.json);
        }
        Some(invocation)
    } else {
        None
    };
    // An error names this command line as the one that runs the failed
    // work again, and keeps these options in the commands it suggests.
    lunar_core::infra::error::set_invocation(&args, &input_options(&cli));
    lunar_core::tool::set_running(lunar_core::tool::Identity::from_build(
        env!("CARGO_PKG_VERSION"),
        env!("LUNAR_TOOL_COMMIT"),
        env!("LUNAR_TOOL_DIRTY"),
    ));
    lunar_core::config::lock::set_locked(cli.locked);
    // A change to the sources of lunar.lock is confirmed on the terminal;
    // without one (CI, --json) trust.toml decides.
    if commands::trust::interactive(
        cli.json,
        std::io::stdin().is_terminal(),
        std::io::stderr().is_terminal(),
    ) {
        lunar_core::config::trust::set_confirmer(std::sync::Arc::new(
            commands::trust::TerminalConfirmer,
        ));
    }
    let out = Output::new(cli.json)
        .with_color(match cli.color {
            ColorArg::Auto => anstream::ColorChoice::Auto,
            ColorArg::Always => anstream::ColorChoice::Always,
            ColorArg::Never => anstream::ColorChoice::Never,
        })
        .with_quiet(cli.quiet)
        .with_verbose(cli.verbose > 0);
    // Tables and `key: value` lines wrap on a terminal only: a pipe or a
    // file gets one line per row.
    output::set_wrap_width(wrap_width(cli.json));
    let stderr_width =
        terminal_size::terminal_size_of(std::io::stderr()).map(|(width, _)| usize::from(width.0));
    let ci = lunar_core::build::levels::ci_value(std::env::var_os("CI").as_deref());
    progress::Reporter::new(
        progress::Mode::choose(std::io::stderr().is_terminal(), ci, cli.json),
        progress::Verbosity::from_flags(cli.quiet, cli.verbose),
        // A CI log gets no escape sequences, terminal or not, unless
        // `--color=always` asks for them.
        if ci && matches!(cli.color, ColorArg::Auto) {
            output::Paint::plain()
        } else {
            out.paint_stderr()
        },
        progress::Glyphs::from_locale(|name| std::env::var(name).ok()),
        progress::width(std::env::var("COLUMNS").ok().as_deref(), stderr_width),
    )
    .install();
    let result = run(&cli, &out, external);
    lunar_core::infra::progress::finish(matches!(result, Ok(EXIT_OK)));
    match result {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            let report = error_report(&err);
            if let Some(usage) = help_error
                && matches!(report.code, "cli.command_unknown" | "project.not_found")
            {
                return usage_error(usage, cli.json);
            }
            out.error(&err, &report);
            ExitCode::from(report.exit_code)
        }
    }
}

fn run(cli: &Cli, out: &Output, external: Option<commands::command::Invocation>) -> Result<u8> {
    // The levels without a project; loading one adds its [lints].
    commands::common::set_levels(cli, None)?;
    match &cli.command {
        Command::Doctor => commands::doctor::cmd_doctor(cli, out),
        Command::Init { dir, sources } => {
            commands::init::cmd_init(out, dir.as_deref(), cli.project.as_deref(), sources)
        }
        Command::Sources(SourcesCommand::Diff { ids, apply, keys }) => {
            commands::sources::cmd_sources_diff(cli, out, ids, *apply, keys)
        }
        Command::Sources(command) => {
            let ctx = Context::load(cli)?;
            match command {
                SourcesCommand::List => commands::sources::cmd_sources_list(&ctx, out),
                SourcesCommand::Show { id } => commands::sources::cmd_sources_show(&ctx, out, id),
                SourcesCommand::Check { selection, tag } => {
                    commands::sources::cmd_sources_check(&ctx, out, selection, tag.as_deref())
                }
                SourcesCommand::Sync { selection } => {
                    commands::sources::cmd_sources_sync(&ctx, out, selection)
                }
                SourcesCommand::Tags { id } => commands::sources::cmd_sources_tags(&ctx, out, id),
                SourcesCommand::Diff { .. } => unreachable!("handled before the project loads"),
            }
        }
        Command::Toolchain(command) => {
            let ctx = Context::load(cli)?;
            match command {
                ToolchainCommand::Fetch {
                    selection,
                    method,
                    update,
                } => commands::toolchain::cmd_toolchain_fetch(
                    &ctx,
                    out,
                    selection,
                    (*method).into(),
                    *update,
                ),
                ToolchainCommand::List => commands::toolchain::cmd_toolchain_list(&ctx, out),
            }
        }
        Command::Container(command) => {
            let ctx = Context::load(cli)?;
            match command {
                ContainerCommand::Build => commands::container::cmd_container_build(&ctx, out),
                ContainerCommand::Status => commands::container::cmd_container_status(&ctx, out),
            }
        }
        Command::Runner(RunnerCommand::Check { source }) => {
            let ctx = Context::load(cli)?;
            commands::runner::cmd_runner_check(&ctx, out, cli.runner, source)
        }
        Command::Baseline {
            source,
            tag,
            force,
            jobs,
            keep_work,
        } => {
            let ctx = Context::load(cli)?;
            commands::baseline::cmd_baseline(
                &ctx,
                out,
                cli.runner,
                source,
                tag.as_deref(),
                *force,
                *jobs,
                *keep_work,
            )
        }
        Command::Build {
            profile,
            version,
            channel,
            day_number,
            keep_work,
            jobs,
            vendor_dir,
            no_qemu,
            require_qemu,
            until,
            plan,
            bless,
        } => {
            let ctx = Context::load(cli)?;
            let input = vendor_input(&ctx, vendor_dir)?;
            if *plan {
                return commands::build::cmd_build_plan(
                    &ctx,
                    out,
                    profile,
                    &input,
                    &lunar_core::build::plan::PlanOptions {
                        until: until.map(Into::into),
                        version: *version,
                        channel: channel.clone(),
                        day_number: *day_number,
                        qemu: ctx.project.config.qemu.boot_after_build && !*no_qemu,
                        toolchain: ctx.toolchain,
                    },
                );
            }
            commands::build::cmd_build(
                &ctx,
                out,
                cli.runner,
                profile,
                match version {
                    Some(version) => ReleaseChoice::Version(*version),
                    None => ReleaseChoice::Channel {
                        name: channel.as_deref(),
                        day_number: *day_number,
                    },
                },
                *jobs,
                *keep_work,
                &input,
                BootFlags {
                    no_qemu: *no_qemu,
                    require_qemu: *require_qemu,
                },
                until.map(Into::into),
                *bless,
            )
        }
        Command::Vendor(VendorCommand::Search { words, offline }) => {
            commands::index::cmd_vendor_search(cli, out, words, *offline)
        }
        Command::Vendor(VendorCommand::Info { vendor, offline }) => {
            commands::index::cmd_vendor_info(cli, out, vendor, *offline)
        }
        Command::Vendor(VendorCommand::Add {
            vendors,
            allow_yanked,
            global: true,
            ..
        }) => commands::global::cmd_vendor_add(cli, out, vendors, *allow_yanked),
        Command::Vendor(VendorCommand::Update {
            ids,
            tag,
            allow_yanked,
            global: true,
        }) => commands::global::cmd_vendor_update(cli, out, ids, tag.clone(), *allow_yanked),
        Command::Vendor(VendorCommand::Remove { id, global: true }) => {
            commands::global::cmd_vendor_remove(cli, out, id)
        }
        Command::Vendor(VendorCommand::Show { global: true }) => {
            commands::global::cmd_vendor_show(cli, out)
        }
        Command::Vendor(VendorCommand::Add {
            vendors,
            local,
            allow_yanked,
            global: false,
        }) => {
            let ctx = Context::load_without_lunar_vendor(cli)?;
            commands::vendor::cmd_vendor_add(&ctx, out, vendors, local.clone(), *allow_yanked)
        }
        Command::Vendor(command) => {
            let ctx = Context::load(cli)?;
            match command {
                VendorCommand::Lock => commands::vendor::cmd_vendor_lock(&ctx, out),
                VendorCommand::Show { .. } => commands::vendor::cmd_vendor_show(&ctx, out),
                VendorCommand::Update {
                    ids,
                    tag,
                    allow_yanked,
                    ..
                } => {
                    commands::vendor::cmd_vendor_update(&ctx, out, ids, tag.clone(), *allow_yanked)
                }
                VendorCommand::Remove { id, .. } => {
                    commands::vendor::cmd_vendor_remove(&ctx, out, id)
                }
                VendorCommand::List {
                    tree,
                    vendor_dir,
                    vendor,
                } => {
                    let selected = select(&ctx, vendor.as_deref(), vendor_dir)?;
                    commands::vendor::cmd_vendor_list(&ctx, out, *tree, &selected)
                }
                VendorCommand::Check {
                    ids,
                    source,
                    vendor_dir,
                    vendor,
                } => commands::vendor::cmd_vendor_check(
                    &ctx,
                    out,
                    ids,
                    source.as_deref(),
                    &select(&ctx, vendor.as_deref(), vendor_dir)?,
                ),
                VendorCommand::Bless {
                    ids,
                    vendor_dir,
                    vendor,
                    renew,
                } => commands::vendor::cmd_vendor_bless(
                    &ctx,
                    out,
                    ids,
                    renew,
                    &select(&ctx, vendor.as_deref(), vendor_dir)?,
                ),
                VendorCommand::Render {
                    name,
                    vendor_dir,
                    vendor,
                    mode,
                    with,
                } => commands::vendor::cmd_vendor_render(
                    &ctx,
                    out,
                    name,
                    mode == "module",
                    with,
                    vendor.as_deref(),
                    vendor_dir,
                ),
                VendorCommand::Search { .. }
                | VendorCommand::Info { .. }
                | VendorCommand::Add { .. } => {
                    unreachable!("handled before loading the project")
                }
            }
        }
        Command::Device(command) => {
            let ctx = Context::load(cli)?;
            match command {
                DeviceCommand::List => commands::device::cmd_device_list(&ctx, out),
                DeviceCommand::Show {
                    device,
                    branch,
                    resolved,
                } => commands::device::cmd_device_show(&ctx, out, device, branch, *resolved),
                DeviceCommand::Gaps {
                    device,
                    branch,
                    apply_check,
                    strict,
                    kernel_dir,
                    vendor_dir,
                    profile,
                } => commands::device::cmd_device_gaps(
                    &ctx,
                    out,
                    device,
                    branch,
                    *strict,
                    &GapOptions {
                        apply_check: *apply_check,
                        kernel_dir: kernel_dir.clone(),
                        vendor: vendor_input(&ctx, vendor_dir)?,
                        profile: profile.clone(),
                    },
                ),
            }
        }
        Command::Config(ConfigCommand::Show { resolved }) => {
            let ctx = Context::load(cli)?;
            commands::config::cmd_config_show(&ctx, cli, out, *resolved)
        }
        Command::Lock { tool: _ } => {
            let ctx = Context::load_unpinned(cli)?;
            commands::config::cmd_lock_tool(&ctx, out)
        }
        Command::Tool(ToolCommand::Install { commit }) => {
            commands::tool::cmd_tool_install(cli, out, commit.as_deref())
        }
        Command::Tool(ToolCommand::List) => commands::tool::cmd_tool_list(cli, out),
        Command::Trust(command) => match command {
            TrustCommand::List => {
                commands::trust::cmd_trust_list(&Context::load_untrusted(cli)?, out)
            }
            TrustCommand::Add {
                url,
                plugins,
                features,
            } => commands::trust::cmd_trust_add(cli, out, url, plugins.map(Into::into), *features),
            TrustCommand::Init => {
                commands::trust::cmd_trust_init(&Context::load_untrusted(cli)?, out)
            }
        },
        Command::Profile(ProfileCommand::List) => {
            let ctx = Context::load(cli)?;
            commands::profile::cmd_profile_list(&ctx, out)
        }
        Command::Profile(ProfileCommand::Show {
            profile,
            resolved,
            origin,
            vendor_dir,
        }) => {
            let ctx = Context::load(cli)?;
            let input = vendor_input(&ctx, vendor_dir)?;
            commands::profile::cmd_profile_show(
                &ctx,
                out,
                profile,
                Shown::of(*resolved, *origin),
                &input,
            )
        }
        Command::Ak3(Ak3Command::Fetch { update }) => {
            let ctx = Context::load(cli)?;
            commands::ak3::cmd_ak3_fetch(&ctx, out, *update)
        }
        Command::External(command) => {
            let ctx = Context::load(cli)?;
            match command {
                ExternalCommand::Lock { ids } => {
                    commands::external::cmd_external_lock(&ctx, out, ids)
                }
                ExternalCommand::Show => commands::external::cmd_external_show(&ctx, out),
                ExternalCommand::Fetch { ids } => {
                    commands::external::cmd_external_fetch(&ctx, out, ids)
                }
            }
        }
        Command::Devices(command) => {
            let ctx = Context::load(cli)?;
            match command {
                DevicesCommand::Lock => commands::devices::cmd_devices_lock(&ctx, out),
                DevicesCommand::Show => commands::devices::cmd_devices_show(&ctx, out),
                DevicesCommand::Fetch { profiles } => {
                    commands::devices::cmd_devices_fetch(&ctx, out, profiles)
                }
            }
        }
        Command::Package { build_id, force } => {
            let ctx = Context::load(cli)?;
            commands::package::cmd_package(&ctx, out, build_id, *force)
        }
        Command::Kmi(KmiCommand::Check { build_id, baseline }) => {
            let ctx = Context::load(cli)?;
            commands::kmi::cmd_kmi_check(&ctx, out, build_id, baseline.as_deref())
        }
        Command::Kernel(KernelCommand::Inspect { image, compare }) => {
            let ctx = match compare {
                Some(_) => Some(Context::load(cli)?),
                None => None,
            };
            commands::kernel::cmd_kernel_inspect(ctx.as_ref(), out, image, compare.as_deref())
        }
        Command::Modules(command) => {
            if let ModulesCommand::CompareFunctions { ours, stock, all } = command {
                return commands::modules::cmd_modules_compare_functions(out, ours, stock, *all);
            }
            if let ModulesCommand::Compare(args) = command {
                return commands::modules::cmd_modules_compare(
                    out,
                    &lunar_core::kmi::kocompare::CompareOptions {
                        ours: &args.ours,
                        stock: &args.stock,
                        replace: &args.replace,
                        symvers: args.symvers.as_deref(),
                        vendor_base: args.vendor_base,
                    },
                );
            }
            let ctx = Context::load(cli)?;
            match command {
                ModulesCommand::Compare(_) | ModulesCommand::CompareFunctions { .. } => {
                    unreachable!("handled before loading project configuration")
                }
                ModulesCommand::Extract {
                    inputs,
                    ota,
                    refresh,
                    name,
                    device,
                    firmware,
                    flavor,
                    system_dlkm_release,
                    force,
                } => match ota {
                    None if *refresh => Err(ConfigError::new(
                        "--refresh only applies together with --ota",
                    )
                    .with_code("cli.argument_invalid")
                    .with_hint("use --refresh with --ota or omit --refresh for local images")
                    .with_next("lunar modules extract --help")
                    .into()),
                    Some(url) => commands::modules::cmd_modules_extract_ota(
                        &ctx,
                        out,
                        cli.runner,
                        url,
                        *refresh,
                        &ota::ExtractOptions {
                            name,
                            device: device.as_deref(),
                            firmware: firmware.as_deref(),
                            flavor: (*flavor).into(),
                            system_dlkm_release: system_dlkm_release.as_deref(),
                            force: *force,
                        },
                    ),
                    None => commands::modules::cmd_modules_extract(
                        &ctx,
                        out,
                        cli.runner,
                        &ExtractRequest {
                            inputs,
                            name,
                            device: device.as_deref(),
                            firmware: firmware.as_deref(),
                            flavor: (*flavor).into(),
                            system_dlkm_release: system_dlkm_release.as_deref(),
                            force: *force,
                            ota: None,
                            identity: None,
                            absent: &[],
                        },
                    ),
                },
                ModulesCommand::List => commands::modules::cmd_modules_list(&ctx, out),
                ModulesCommand::Show { name } => {
                    commands::modules::cmd_modules_show(&ctx, out, name)
                }
                ModulesCommand::QemuSkip { name, action } => match action {
                    QemuSkipAction::List => commands::modules::cmd_modules_qemu_skip(
                        &ctx,
                        out,
                        name,
                        commands::modules::SkipChange::None,
                    ),
                    QemuSkipAction::Add { module, reason } => {
                        commands::modules::cmd_modules_qemu_skip(
                            &ctx,
                            out,
                            name,
                            commands::modules::SkipChange::Add(module, reason),
                        )
                    }
                    QemuSkipAction::Remove { module } => commands::modules::cmd_modules_qemu_skip(
                        &ctx,
                        out,
                        name,
                        commands::modules::SkipChange::Remove(module),
                    ),
                },
                ModulesCommand::Pack { name, output } => {
                    commands::modules::cmd_modules_pack(&ctx, out, name, output.as_deref())
                }
                ModulesCommand::Import {
                    archive,
                    sha256,
                    force,
                } => commands::modules::cmd_modules_import(
                    &ctx,
                    out,
                    archive,
                    sha256.as_deref(),
                    *force,
                ),
            }
        }
        Command::Ota(command) => {
            let ctx = Context::load(cli)?;
            match command {
                OtaCommand::List { url, refresh } => {
                    commands::ota::cmd_ota_list(&ctx, out, url, *refresh)
                }
                OtaCommand::Fetch {
                    url,
                    partitions,
                    output,
                    refresh,
                } => commands::ota::cmd_ota_fetch(
                    &ctx,
                    out,
                    url,
                    partitions,
                    output.as_deref(),
                    *refresh,
                ),
            }
        }
        Command::Verify(VerifyCommand::Static {
            build,
            modules,
            stg,
            stock,
            symvers,
            kmi,
            flavor,
            kernel_blocklist,
            ignore_kmi,
            swap,
        }) => {
            let ctx = Context::load(cli)?;
            commands::verify::cmd_verify_static(
                &ctx,
                out,
                modules,
                &StaticSource {
                    build: build.as_deref(),
                    stg: stg.as_deref(),
                    stock: stock.as_deref(),
                    symvers: symvers.as_deref(),
                    kmi: kmi.as_deref(),
                    flavor: flavor.map(Into::into),
                    kernel_blocklist,
                },
                *ignore_kmi,
                swap.as_ref().map(Option::as_deref),
            )
        }
        Command::Verify(VerifyCommand::Qemu {
            build,
            modules,
            all,
            ignore_kmi,
            timeout,
            jobs,
        }) => {
            let ctx = Context::load(cli)?;
            match modules {
                None => {
                    commands::verify::cmd_verify_qemu(&ctx, out, cli.runner, build, *timeout, *jobs)
                }
                Some(modules) => commands::verify::cmd_verify_qemu_modules(
                    &ctx,
                    out,
                    cli.runner,
                    build,
                    modules,
                    SetOptions {
                        timeout_secs: *timeout,
                        smp: ctx.jobs(*jobs),
                        all: *all,
                    },
                    *ignore_kmi,
                ),
            }
        }
        Command::Plugin(PluginCommand::Search { words, offline }) => {
            commands::index::cmd_plugin_search(cli, out, words, *offline)
        }
        // Outside a project these see the global plugins only.
        Command::Plugin(PluginCommand::List) => {
            let ctx = Context::load_optional(cli)?;
            commands::plugin::cmd_plugin_list(cli, ctx.as_ref(), out)
        }
        Command::Plugin(PluginCommand::Show { name }) => {
            let ctx = Context::load_optional(cli)?;
            commands::plugin::cmd_plugin_show(cli, ctx.as_ref(), out, name)
        }
        Command::Plugin(PluginCommand::Fetch { global: true, .. }) => {
            commands::plugin::cmd_plugin_fetch_global(cli, out)
        }
        Command::Plugin(command) => {
            let ctx = Context::load(cli)?;
            match command {
                PluginCommand::List | PluginCommand::Show { .. } => {
                    unreachable!("handled before loading the project")
                }
                PluginCommand::New { name, rust } => {
                    commands::plugin::cmd_plugin_new(&ctx, out, name, *rust)
                }
                PluginCommand::Run {
                    name,
                    build,
                    no_sandbox,
                    timeout,
                    args,
                } => commands::plugin::cmd_plugin_run(
                    &ctx,
                    out,
                    cli.runner,
                    &commands::plugin::PluginRun {
                        name,
                        build,
                        args,
                        no_sandbox: *no_sandbox,
                        timeout: *timeout,
                    },
                ),
                PluginCommand::Fetch { vendor_dir, .. } => {
                    let input = vendor_input(&ctx, vendor_dir)?;
                    commands::plugin::cmd_plugin_fetch(&ctx, out, &input)
                }
                PluginCommand::Search { .. } => unreachable!("handled before loading the project"),
            }
        }
        Command::Explain { subject, kind, .. } if kind.as_deref() == Some("code") => {
            commands::explain::cmd_explain_code(cli, out, subject)
        }
        Command::Explain {
            subject,
            kind,
            profile,
            vendor_dir,
        } => {
            let ctx = Context::load(cli)?;
            let input = vendor_input(&ctx, vendor_dir)?;
            commands::explain::cmd_explain(
                &ctx,
                out,
                subject,
                kind.as_deref(),
                profile.as_deref(),
                &input,
            )
        }
        Command::ExternalPlugin(_) => external
            .expect("external command arguments were parsed")
            .run(cli, out),
        #[cfg(all(feature = "mcp", target_os = "linux"))]
        Command::Mcp { command } => commands::mcp::cmd_mcp(cli, command.as_ref()),
        Command::Check {
            all: _,
            strict,
            offline,
            only,
            vendor_dir,
        } => {
            let ctx = Context::load(cli)?;
            let input = vendor_input(&ctx, vendor_dir)?;
            commands::explain::cmd_check_all(&ctx, out, &input, *strict, *offline, only)
        }
        Command::Allow(AllowCommand::List {
            permanent,
            expiring,
            vendor_dir,
        }) => {
            let ctx = Context::load(cli)?;
            let input = vendor_input(&ctx, vendor_dir)?;
            commands::allow::cmd_allow_list(&ctx, out, *permanent, *expiring, &input)
        }
        Command::Allow(AllowCommand::Diff {
            base,
            vendor_dir,
            vendor,
        }) => {
            let ctx = Context::load(cli)?;
            // Without --vendor and --vendor-dir, the build repository's
            // allow/ is compared.
            let selected = if vendor.is_some() || vendor_dir.is_some() {
                Some(select(&ctx, vendor.as_deref(), vendor_dir)?)
            } else {
                None
            };
            commands::allow::cmd_allow_diff(&ctx, out, base, selected.as_ref())
        }
        Command::Fmt { check, paths } => commands::fmt::cmd_fmt(cli, out, *check, paths),
        Command::Index(IndexCommand::Check { base, ids }) => {
            commands::index::cmd_index_check(out, base.as_deref(), ids)
        }
        Command::Index(IndexCommand::Bless { ids }) => commands::index::cmd_index_bless(out, ids),
        Command::Index(IndexCommand::Update) => commands::index::cmd_index_update(cli, out),
        Command::Index(IndexCommand::List) => commands::index::cmd_index_list(cli, out),
        Command::Schema { name } => {
            let schema = match name.as_str() {
                "vendor" => lunar_core::build::vendor_manifest::json_schema(),
                "plugin" => lunar_core::plugin::schema::manifest(),
                "plugin-context" => lunar_core::plugin::schema::context(),
                "plugin-result" => lunar_core::plugin::schema::result(),
                "index" => lunar_core::index::schema::index(),
                "index-entry" => lunar_core::index::schema::entry(),
                other => unreachable!("clap accepts no schema {other}"),
            };
            out.emit_foreign(&schema, || {
                serde_json::to_string_pretty(&schema).unwrap_or_default()
            })?;
            Ok(EXIT_OK)
        }
        Command::Qemu(QemuCommand::Run(args)) => {
            let ctx = Context::load(cli)?;
            commands::qemu::cmd_qemu_run(
                &ctx,
                out,
                cli.runner,
                &commands::qemu::RunArgs {
                    build: &args.build,
                    section: &args.section,
                    files: &args.files,
                    cmdline: args.cmdline.as_deref(),
                    extra_timeout: args.extra_timeout,
                    defer_modules: &args.defer_modules,
                    timeout: args.timeout,
                    jobs: args.jobs,
                    out: &args.out,
                },
            )
        }
        Command::Clean {
            work,
            dist,
            cache,
            all,
            dry_run,
        } => {
            let ctx = Context::load(cli)?;
            commands::clean::cmd_clean(
                &ctx,
                out,
                CleanOptions {
                    work: *work,
                    dist: *dist,
                    cache: *cache,
                    all: *all,
                    dry_run: *dry_run,
                },
            )
        }
        Command::Dev(command) => commands::dev::run(cli, out, command),
        Command::Fetch {
            id,
            tag,
            worktree,
            remove_worktree,
        } => {
            let ctx = Context::load(cli)?;
            commands::fetch::cmd_fetch(
                &ctx,
                out,
                id,
                tag.as_deref(),
                worktree.as_deref(),
                remove_worktree.as_deref(),
            )
        }
        Command::Version(command) => {
            let ctx = Context::load(cli)?;
            match command {
                VersionCommand::Next {
                    line,
                    channel,
                    date,
                } => commands::version::cmd_version_next(
                    &ctx,
                    out,
                    (*line).into(),
                    (*channel).into(),
                    *date,
                ),
                VersionCommand::Uname {
                    profile,
                    channel,
                    version,
                    day_number,
                    kernel_version,
                    build_sha,
                } => commands::version::cmd_version_uname(
                    &ctx,
                    out,
                    profile,
                    match version {
                        Some(version) => ReleaseChoice::Version(*version),
                        None => ReleaseChoice::Channel {
                            name: channel.as_deref(),
                            day_number: *day_number,
                        },
                    },
                    kernel_version.as_deref(),
                    build_sha.as_deref(),
                ),
            }
        }
    }
}

#[cfg(test)]
mod command_tests {
    use super::*;

    #[test]
    fn builtin_names_are_the_top_level_clap_commands() {
        let mut cli = Cli::command();
        cli.build();
        let mut found: Vec<_> = cli
            .get_subcommands()
            .map(|child| child.get_name())
            .collect();
        // `mcp` stays reserved in builds without the server.
        #[cfg(not(all(feature = "mcp", target_os = "linux")))]
        found.push("mcp");
        found.sort_unstable();
        assert_eq!(found, lunar_core::plugin::command::BUILTIN_COMMANDS);
    }

    /// Every command line the MCP server can build parses with this CLI.
    #[cfg(all(feature = "mcp", target_os = "linux"))]
    #[test]
    fn mcp_command_lines_parse() {
        let dir = std::env::temp_dir();
        let mut lines = lunar_mcp::tools::sample_command_lines(&dir);
        assert!(!lines.is_empty());
        lines.push(
            ["mcp", "run-job", "20261207T000000Z-0a1b"]
                .map(String::from)
                .to_vec(),
        );
        for line in lines {
            let argv = ["lunar", "--json"]
                .into_iter()
                .map(String::from)
                .chain(line.iter().cloned());
            if let Err(error) = Cli::try_parse_from(argv) {
                panic!("{line:?} does not parse: {error}");
            }
        }
    }
}
