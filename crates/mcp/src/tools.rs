// SPDX-License-Identifier: Apache-2.0
//! The closed list of tools: each one a lunar command line built from
//! checked arguments. There is no tool that runs an arbitrary lunar
//! command; a new tool is a change to this table.

use std::path::{Path, PathBuf};

use lunar_core::build::check_all::Section;
use serde_json::{Map, Value, json};

use crate::args::{ArgError, Args};
use crate::summary::{FeatureFilter, Page, Rule, Shape};

/// A tool of the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    Project,
    Plan,
    Explain,
    Profile,
    Features,
    FeatureCheck,
    Device,
    DeviceGaps,
    Render,
    Check,
    Build,
    VerifyQemu,
    KmiCheck,
    Package,
    Publish,
    Clean,
    TrustAdd,
    Lock,
    JobStatus,
    JobResult,
    JobCancel,
}

/// Every tool, in the order of the tool list.
pub const TOOLS: [Tool; 21] = [
    Tool::Project,
    Tool::Plan,
    Tool::Explain,
    Tool::Profile,
    Tool::Features,
    Tool::FeatureCheck,
    Tool::Device,
    Tool::DeviceGaps,
    Tool::Render,
    Tool::Check,
    Tool::Build,
    Tool::VerifyQemu,
    Tool::KmiCheck,
    Tool::Package,
    Tool::Publish,
    Tool::Clean,
    Tool::TrustAdd,
    Tool::Lock,
    Tool::JobStatus,
    Tool::JobResult,
    Tool::JobCancel,
];

/// The commands of the `project` tool, each a part of its document.
pub const PROJECT_PARTS: [(&str, &[&str]); 6] = [
    ("config", &["config", "show", "--resolved"]),
    ("vendor", &["vendor", "show"]),
    ("devices", &["device", "list"]),
    ("sources", &["sources", "list"]),
    ("profiles", &["profile", "list"]),
    ("doctor", &["doctor"]),
];

/// The default page of the paged tools.
const FEATURES_PAGE: usize = 50;
const GAPS_PAGE: usize = 100;
/// How long a job tool waits for its job before it returns the job ID.
pub const JOB_WAIT: u64 = 25;
const JOB_WAIT_MAX: u64 = 50;
/// The longest time limit a call may give a job, in minutes.
const JOB_MINUTES_MAX: u64 = 360;
/// The global option of the tools that may write: lunar.lock stays as
/// it is, or the command fails with `lock.locked`. Every tool that writes
/// passes it, except `lock`.
const LOCKED: &str = "--locked";
/// The directory below the project root that `publish` exports into, one
/// directory per export.
pub const PUBLISH_DIR: &str = ".lunar/mcp/publish";

/// Whether a section of `check --all` runs nothing of a vendor working
/// tree on the host, and so may check a tree that a call names: `format`
/// runs its scripts/fmt.sh, outside any sandbox. A new section is decided
/// here.
fn reads_only(section: Section) -> bool {
    match section {
        Section::Format => false,
        Section::Vendor
        | Section::Repositories
        | Section::Lock
        | Section::Profiles
        | Section::Devices
        | Section::Allow
        | Section::Pins
        | Section::Index => true,
    }
}

/// A checked call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub tool: Tool,
    /// The lunar arguments after the global options and `--json`; empty
    /// for `project` and the job tools.
    pub argv: Vec<String>,
    pub rule: Rule,
    pub shape: Shape,
    /// A job tool: how long to wait for the job.
    pub wait: u64,
    /// A job tool: how long the job may run, in minutes.
    pub minutes: u64,
    /// The job tools: the job.
    pub job: Option<String>,
    /// The arguments that make the command line, for job.json.
    pub arguments: Map<String, Value>,
    /// `publish` that exports: the command line has no `--out` until the
    /// server names the directory ([`Tool::parse_stored`] with `out_id`).
    pub export: bool,
}

impl Tool {
    pub fn name(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Plan => "plan",
            Self::Explain => "explain",
            Self::Profile => "profile",
            Self::Features => "features",
            Self::FeatureCheck => "feature_check",
            Self::Device => "device",
            Self::DeviceGaps => "device_gaps",
            Self::Render => "render",
            Self::Check => "check",
            Self::Build => "build",
            Self::VerifyQemu => "verify_qemu",
            Self::KmiCheck => "kmi_check",
            Self::Package => "package",
            Self::Publish => "publish",
            Self::Clean => "clean",
            Self::TrustAdd => "trust_add",
            Self::Lock => "lock",
            Self::JobStatus => "job_status",
            Self::JobResult => "job_result",
            Self::JobCancel => "job_cancel",
        }
    }

    pub fn by_name(name: &str) -> Option<Self> {
        TOOLS.into_iter().find(|t| t.name() == name)
    }

    /// The job tools exist only for clients without the tasks extension.
    pub fn is_job_tool(self) -> bool {
        matches!(self, Self::JobStatus | Self::JobResult | Self::JobCancel)
    }

    /// The tools that run as a job: they take longer than a call may, or
    /// must not run beside a build.
    pub fn is_job(self) -> bool {
        matches!(
            self,
            Self::Check
                | Self::Build
                | Self::VerifyQemu
                | Self::KmiCheck
                | Self::Package
                | Self::Publish
                | Self::Clean
                | Self::Lock
        )
    }

    /// The tools that ask the user before they run (elicitation): they
    /// are listed only for a client that can ask.
    pub fn confirms(self) -> bool {
        matches!(
            self,
            Self::Publish | Self::Clean | Self::TrustAdd | Self::Lock
        )
    }

    /// Tools that need a project root of the server: the tools that run
    /// as a job, those that read jobs, which live in the project, and
    /// `trust_add`, which writes the project's trust.toml.
    pub fn needs_project(self) -> bool {
        self.is_job_tool() || self.is_job() || self == Self::TrustAdd
    }

    /// Whether the tool may use the network (each has an argument that
    /// turns it off, or none: see the description).
    pub fn open_world(self) -> bool {
        matches!(
            self,
            Self::Plan | Self::Check | Self::Build | Self::Package | Self::Lock
        )
    }

    /// Whether the tool leaves LUNAR_HOME's builds and the project as they
    /// are. build, verify_qemu, kmi_check and package add builds, reports
    /// and packages to LUNAR_HOME and write no tracked file of the project
    /// or lunar.lock (they run with `--locked`); the tools that confirm
    /// write what their description says.
    pub fn read_only(self) -> bool {
        !matches!(
            self,
            Self::Build | Self::VerifyQemu | Self::KmiCheck | Self::Package
        ) && !self.confirms()
    }

    /// Whether the tool removes or replaces what others made: `clean`
    /// removes LUNAR_HOME's trees, `trust_add` may change the level of an
    /// entry, `lock` replaces and removes entries of lunar.lock.
    pub fn destructive(self) -> bool {
        matches!(self, Self::Clean | Self::TrustAdd | Self::Lock)
    }

    /// The time limit of the tool's job when the call gives none, in
    /// minutes.
    pub fn job_minutes(self) -> u64 {
        match self {
            Self::Build => 90,
            Self::VerifyQemu => 60,
            _ => 30,
        }
    }

    /// The summary rule of the result of the tool's job.
    pub fn job_rule(self) -> Rule {
        match self {
            Self::Check => Rule::Check,
            Self::Build => Rule::Build,
            _ => Rule::Generic,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Project => "Project overview",
            Self::Plan => "Build plan",
            Self::Explain => "Explain a feature, symbol, module or code",
            Self::Profile => "Resolved profile",
            Self::Features => "Find features",
            Self::FeatureCheck => "Check feature definitions",
            Self::Device => "Device description",
            Self::DeviceGaps => "Device gaps on a KMI branch",
            Self::Render => "Render a feature",
            Self::Check => "Check everything",
            Self::Build => "Build a kernel",
            Self::VerifyQemu => "Boot a build in QEMU",
            Self::KmiCheck => "KMI check of a build",
            Self::Package => "Package a build",
            Self::Publish => "Public snapshot of the vendor",
            Self::Clean => "Remove LUNAR_HOME trees",
            Self::TrustAdd => "Trust a repository",
            Self::Lock => "Write lunar.lock",
            Self::JobStatus => "Job status",
            Self::JobResult => "Job result",
            Self::JobCancel => "Cancel a job",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Project => {
                "Start here. The project in one call: lunar.toml values, the vendors and their locked commits, devices, sources, profile names and the host checks that are not ok. Read-only, offline."
            }
            Self::Plan => {
                "What `lunar build <profile>` would use and do, without fetching or compiling: vendors, features in build order (summarized as counts by layer and IDs), patches, preflight findings (errors first) and steps. Reads the release tags of the public repository for a channel template with {n} unless day_number is given."
            }
            Self::Explain => {
                "Where a feature, Kconfig symbol or module comes from (definition, derived values, relations, the layers that name it) and, with profile, whether and why a build of that profile has it. With kind=code: the class and level of a finding code such as E-REL. Read-only, offline."
            }
            Self::Profile => {
                "A profile resolved like a build resolves it: features in build order with mode and layer; config, values and command line as counts (use sections for them). Read-only, offline."
            }
            Self::Features => {
                "Find features of the vendor working tree by ID or alias substring (query), directory (prefix), branch, mode or vendor. Paged: offset and limit (default 50); next_offset says where the next page starts. Read-only, offline."
            }
            Self::FeatureCheck => {
                "Check feature definitions (all, or ids): problems counted by code and level, and the features with problems at min_level or above (default warning), paged. source checks kernel symbols against the locked source tree from the local git cache. Read-only, offline."
            }
            Self::Device => {
                "A device description on a KMI branch: the SoC, OEM and device layers, merged (resolved, default) or as written. Read-only, offline."
            }
            Self::DeviceGaps => {
                "What a device still lacks on a KMI branch (G-* checks): the gap and unchecked items, paged; ok items are counted unless include_ok. Read-only, offline."
            }
            Self::Render => {
                "The files a feature gives the kernel tree (rendered for a mode, with other features), as paths and sizes; the files named in paths come whole. Read-only, offline."
            }
            Self::Check => {
                "Every check that needs no kernel build (`lunar check --all`): status, sections, errors and warnings first, exemption counts. Takes about two minutes: waits wait_seconds (default 25), then returns a job ID to poll. offline (default true) skips the pins section, the only one that uses the network."
            }
            Self::Build => {
                "Build a profile into LUNAR_HOME/dist/<build ID> (`lunar build`): kernel, modules, KMI checks and, unless qemu is skip, a QEMU boot. A cold build takes 20 to 60 minutes: runs as a job (waits wait_seconds, default 25, then returns a job ID to poll; one job per project). The first build of a source fetches it and its toolchains. Writes only below LUNAR_HOME: a build that would change lunar.lock fails with lock.locked (run the lock command in a terminal first)."
            }
            Self::VerifyQemu => {
                "Boot a finished build in QEMU (`lunar verify qemu`) and compare what the kernel reports with the build record; with modules, also load the stock modules of a module set. Writes the reports next to the build. Runs as a job. Offline."
            }
            Self::KmiCheck => {
                "Compare a finished build with the official CRCs, the baseline and the symbol lists (`lunar kmi check`). Runs as a job. Offline."
            }
            Self::Package => {
                "Make the AnyKernel3 zip of a finished build (`lunar package`); fetches the pinned AnyKernel3 the first time. Never replaces a package of the same name with other content. Runs as a job."
            }
            Self::Publish => {
                "The public snapshot of the vendor repository at its locked commit (`lunar publish vendor`, the project's publish command plugin): by default (list true) the inventory of what would be exported, without writing. With list false, asks the user, then exports into a new directory .lunar/mcp/publish/<id>/ of the project and nothing else. Runs as a job."
            }
            Self::Clean => {
                "Remove LUNAR_HOME trees (`lunar clean`): work (work trees, temporary files), dist (finished builds), cache (sources, toolchains, baselines, ccache) or all (also logs and the container storage; the signing keys stay). Lists the paths and their sizes (`--dry-run`), asks the user, then removes them as a job; refused while another job runs."
            }
            Self::TrustAdd => {
                "Add one repository to the project's trust.toml (`lunar trust add`): the URL is stored normalized (git@github.com:Org/Repo.git becomes github.com/Org/Repo), plugins sets the most its plugins may do (none or sandbox; left out, an entry trust.toml has keeps its level and a new one gets none). Asks the user first, one URL per call. The network and host levels and features = true are granted only in a terminal."
            }
            Self::Lock => {
                "Write lunar.lock (the one tool without --locked): kind tool (`lunar lock --tool`, pin the lunar that serves these tools), vendor (`lunar vendor lock`: vendor commits, module groups and the vendors' plugins), devices (`lunar devices lock`) or external (`lunar external lock`, ids or all). Asks the user, then runs as a job. A source that trust.toml does not list, or a plugin above its repository's level, fails with trust.unconfirmed: trust_add it first."
            }
            Self::JobStatus => {
                "The state of a job that check, build, verify_qemu, kmi_check, package, publish, clean or lock started: running, succeeded, failed, cancelled or lost."
            }
            Self::JobResult => {
                "The result of a finished job, summarized like the tool that started it."
            }
            Self::JobCancel => "Cancel a running job.",
        }
    }

    /// The JSON Schema of the arguments.
    pub fn input_schema(self) -> Value {
        let id = |what: &str| json!({ "type": "string", "description": what });
        let flag = |what: &str| json!({ "type": "boolean", "description": what });
        let ids = |what: &str| json!({ "type": "array", "items": { "type": "string" }, "description": what });
        let vendor_dir = || {
            json!({
                "type": ["string", "array"],
                "items": { "type": "string" },
                "description": "Vendor working trees to read instead of their locked commits: a directory or an array, each [ID=]DIR (ID names the repository with features, default lunar; relative paths start at the project root)",
            })
        };
        let vendor_dir_one = || {
            id(
                "A vendor working tree to read instead of its locked commit: [ID=]DIR (ID names the repository with features, default lunar; a relative path starts at the project root)",
            )
        };
        let job = |props: &mut Map<String, Value>, tool: Tool| {
            props.insert(
                "wait_seconds".into(),
                json!({ "type": "integer", "minimum": 0, "maximum": JOB_WAIT_MAX, "description": "How long to wait before returning the job ID (default 25)" }),
            );
            props.insert(
                "timeout_minutes".into(),
                json!({ "type": "integer", "minimum": 1, "maximum": JOB_MINUTES_MAX, "description": format!("End the job after this many minutes (default {})", tool.job_minutes()) }),
            );
        };
        let jobs = || {
            id(
                "make -j or vCPUs: a number, auto (half of the cores, all of them on CI), half or all (default: general.jobs of lunar.toml)",
            )
        };
        let mut props = Map::new();
        let mut required: Vec<&str> = Vec::new();
        match self {
            Self::Project => {}
            Self::Plan => {
                props.insert(
                    "profile".into(),
                    id("Profile name, as `project` lists them"),
                );
                props.insert(
                    "channel".into(),
                    id("Release channel of lunar.toml (default nightly)"),
                );
                props.insert("version".into(), id("Product version instead of a channel"));
                props.insert(
                    "day_number".into(),
                    json!({ "type": "integer", "minimum": 1, "description": "{n} of the channel template, so that no release tag is read; only for a channel whose template has {n} (others refuse it), so leave it out at first" }),
                );
                props.insert(
                    "until".into(),
                    json!({ "type": "string", "enum": ["configure"], "description": "Plan only up to this stage" }),
                );
                props.insert("vendor_dir".into(), vendor_dir());
                required.push("profile");
            }
            Self::Explain => {
                props.insert(
                    "subject".into(),
                    id("Feature ID or alias, Kconfig symbol, module name, or a finding code with kind=code"),
                );
                props.insert(
                    "kind".into(),
                    json!({ "type": "string", "enum": ["feature", "symbol", "module", "code"], "description": "What the subject is, when it could be more than one" }),
                );
                props.insert(
                    "profile".into(),
                    id("Explain the subject in a build of this profile"),
                );
                props.insert("vendor_dir".into(), vendor_dir());
                required.push("subject");
            }
            Self::Profile => {
                props.insert("profile".into(), id("Profile name"));
                props.insert(
                    "origin".into(),
                    flag("Add the board file line of each item"),
                );
                props.insert("vendor_dir".into(), vendor_dir());
                required.push("profile");
            }
            Self::Features => {
                props.insert(
                    "query".into(),
                    id("Substring of the feature ID or an alias, any case"),
                );
                props.insert(
                    "prefix".into(),
                    id("Directory of the features, such as sched"),
                );
                props.insert(
                    "branch".into(),
                    id("KMI branch the feature supports, such as android16-6.12"),
                );
                props.insert(
                    "mode".into(),
                    id("Mode the feature supports: builtin or module"),
                );
                props.insert("vendor".into(), id("Vendor ID"));
            }
            Self::FeatureCheck => {
                props.insert(
                    "ids".into(),
                    ids("Feature IDs or aliases (default: every feature)"),
                );
                props.insert(
                    "source".into(),
                    id("Check kernel symbols against this source at its locked commit (local git cache)"),
                );
                props.insert("vendor_dir".into(), vendor_dir_one());
                props.insert(
                    "min_level".into(),
                    json!({ "type": "string", "enum": ["error", "warning", "note"], "description": "List problems at this level or above (default warning)" }),
                );
            }
            Self::Device => {
                props.insert("device".into(), id("Device ID, as `project` lists them"));
                props.insert("branch".into(), id("KMI branch, such as android16-6.12"));
                props.insert("resolved".into(), flag("Merge the layers (default true)"));
                required.extend(["device", "branch"]);
            }
            Self::DeviceGaps => {
                props.insert("device".into(), id("Device ID"));
                props.insert("branch".into(), id("KMI branch"));
                props.insert(
                    "profile".into(),
                    id("Merge this profile as the profile layer"),
                );
                props.insert("strict".into(), flag("Count unchecked items as gaps"));
                props.insert("vendor_dir".into(), vendor_dir());
                props.insert("include_ok".into(), flag("List the ok items too"));
                required.extend(["device", "branch"]);
            }
            Self::Render => {
                props.insert("id".into(), id("Feature ID or alias"));
                props.insert(
                    "mode".into(),
                    json!({ "type": "string", "enum": ["builtin", "module"], "description": "Render for this mode (default builtin)" }),
                );
                props.insert(
                    "with".into(),
                    ids("Other features rendered together with it"),
                );
                props.insert(
                    "paths".into(),
                    ids("Files of the result to give whole (paths as listed)"),
                );
                required.push("id");
            }
            Self::Check => {
                props.insert(
                    "offline".into(),
                    flag(
                        "Skip the pins section, the only one that uses the network (default true)",
                    ),
                );
                props.insert(
                    "only".into(),
                    ids("Run only these sections: vendor, lock, profiles, devices, format, allow, pins, index (with vendor_dir, every section but format, which would run the working tree's scripts/fmt.sh on the host)"),
                );
                props.insert(
                    "strict".into(),
                    flag("Keep every lint an error and fail sections that could not run"),
                );
                props.insert("vendor_dir".into(), vendor_dir());
                job(&mut props, self);
            }
            Self::Build => {
                props.insert(
                    "profile".into(),
                    id("Profile name, as `project` lists them"),
                );
                props.insert(
                    "channel".into(),
                    id("Release channel of lunar.toml (default nightly)"),
                );
                props.insert("version".into(), id("Product version instead of a channel"));
                props.insert(
                    "day_number".into(),
                    json!({ "type": "integer", "minimum": 1, "description": "{n} of the channel template, so that no release tag is read; only for a channel whose template has {n}" }),
                );
                props.insert("jobs".into(), jobs());
                props.insert("vendor_dir".into(), vendor_dir());
                props.insert(
                    "qemu".into(),
                    json!({ "type": "string", "enum": ["auto", "skip", "require"], "description": "The QEMU boot after the build: auto (default, as [qemu] boot_after_build of lunar.toml says), skip, or require (fail when it cannot run)" }),
                );
                props.insert(
                    "until".into(),
                    json!({ "type": "string", "enum": ["configure"], "description": "Stop after this stage (configure: only the .config, no image)" }),
                );
                job(&mut props, self);
                required.push("profile");
            }
            Self::VerifyQemu => {
                props.insert(
                    "build".into(),
                    id("Build ID (a directory of LUNAR_HOME/dist), or a profile name for its newest build"),
                );
                props.insert(
                    "modules".into(),
                    id("Module set name (LUNAR_HOME/modules/<name>): load its stock modules too"),
                );
                props.insert(
                    "all".into(),
                    flag("With modules: also load the modules the load model does not load"),
                );
                props.insert(
                    "ignore_kmi".into(),
                    flag("With modules: check even when the flavor or KMI of the module set and the kernel differ"),
                );
                props.insert(
                    "qemu_timeout".into(),
                    json!({ "type": "integer", "minimum": 1, "maximum": 86_400, "description": "Kill QEMU and fail after this many seconds (per boot with modules)" }),
                );
                props.insert("jobs".into(), jobs());
                job(&mut props, self);
                required.push("build");
            }
            Self::KmiCheck => {
                props.insert(
                    "build_id".into(),
                    id("Build ID (a directory of LUNAR_HOME/dist)"),
                );
                props.insert(
                    "baseline".into(),
                    id("Baseline directory (default: the baseline of the build's tag and toolchains)"),
                );
                job(&mut props, self);
                required.push("build_id");
            }
            Self::Package => {
                props.insert(
                    "build_id".into(),
                    id("Build ID (a directory of LUNAR_HOME/dist)"),
                );
                job(&mut props, self);
                required.push("build_id");
            }
            Self::Publish => {
                props.insert(
                    "list".into(),
                    flag("List what would be exported, write nothing (default true); false asks the user and exports"),
                );
                job(&mut props, self);
            }
            Self::Clean => {
                props.insert("work".into(), flag("Work trees and temporary files"));
                props.insert("dist".into(), flag("Finished builds (dist/)"));
                props.insert(
                    "cache".into(),
                    flag("Downloaded sources, toolchains, baselines and ccache"),
                );
                props.insert(
                    "all".into(),
                    flag("Everything above, the logs and the container storage (the signing keys stay)"),
                );
                job(&mut props, self);
            }
            Self::TrustAdd => {
                props.insert(
                    "url".into(),
                    id("Repository URL: https://host/path, ssh://host/path, user@host:path or host/path"),
                );
                props.insert(
                    "plugins".into(),
                    json!({ "type": "string", "enum": ["none", "sandbox"], "description": "The most a plugin from the repository may do (left out: kept for an existing entry, none for a new one)" }),
                );
                required.push("url");
            }
            Self::Lock => {
                props.insert(
                    "kind".into(),
                    json!({ "type": "string", "enum": ["tool", "vendor", "devices", "external"], "description": "What to lock" }),
                );
                props.insert(
                    "ids".into(),
                    ids("With kind external: the externals to lock (default: all, and entries lunar.toml no longer declares are removed)"),
                );
                job(&mut props, self);
                required.push("kind");
            }
            Self::JobStatus | Self::JobResult | Self::JobCancel => {
                props.insert(
                    "job_id".into(),
                    id("The job ID that a tool that runs as a job returned"),
                );
                required.push("job_id");
            }
        }
        if !matches!(self, Self::JobStatus | Self::JobCancel) {
            props.insert(
                "view".into(),
                json!({ "type": "string", "enum": ["summary", "full"], "description": "summary (default, at most 16 KB) or the whole document (at most 64 KB; the whole document is always stored, see mcp.full_document)" }),
            );
            props.insert(
                "sections".into(),
                ids("Key paths of the document to give verbatim instead of the summary, dotted (preflight.findings) with array indexes (sections.0.problems)"),
            );
            let paged = matches!(self, Self::Features | Self::FeatureCheck | Self::DeviceGaps);
            props.insert(
                "offset".into(),
                json!({ "type": "integer", "minimum": 0, "description": if paged { "First item of the page (also of arrays named in sections)" } else { "First item of the arrays named in sections" } }),
            );
            props.insert(
                "limit".into(),
                json!({ "type": "integer", "minimum": 1, "description": if paged { "Items of the page (also of arrays named in sections)" } else { "Items of the arrays named in sections" } }),
            );
        }
        json!({
            "type": "object",
            "properties": props,
            "required": required,
            "additionalProperties": false,
        })
    }

    /// Checks `arguments` and builds the call. `root` is the project root
    /// of the server, for relative `vendor_dir`s.
    pub fn parse(
        self,
        arguments: Option<Map<String, Value>>,
        root: Option<&Path>,
    ) -> Result<Request, ArgError> {
        self.parse_with(arguments, root, false)
    }

    /// [`Tool::parse`] of the arguments a job keeps, which may also hold
    /// what the server added: `out_id`, the directory of an export below
    /// [`PUBLISH_DIR`]. A client cannot pass it.
    pub fn parse_stored(
        self,
        arguments: Option<Map<String, Value>>,
        root: Option<&Path>,
    ) -> Result<Request, ArgError> {
        self.parse_with(arguments, root, true)
    }

    fn parse_with(
        self,
        arguments: Option<Map<String, Value>>,
        root: Option<&Path>,
        stored: bool,
    ) -> Result<Request, ArgError> {
        let original = arguments.clone().unwrap_or_default();
        let mut a = Args::new(arguments);
        let mut argv: Vec<String> = Vec::new();
        let mut rule = Rule::Generic;
        let mut wait = 0;
        let mut minutes = 0;
        let mut job = None;
        let mut export = false;
        let paged = |a: &mut Args, default: usize| -> Result<Page, ArgError> {
            Ok(Page {
                offset: a.number("offset", 0, 1_000_000)?.unwrap_or(0) as usize,
                limit: a
                    .number("limit", 1, 10_000)?
                    .map_or(default, |l| l as usize),
            })
        };
        let vendor_dir = |a: &mut Args, argv: &mut Vec<String>| -> Result<(), ArgError> {
            for dir in a.vendor_dirs("vendor_dir", root, true)? {
                argv.push(format!("--vendor-dir={dir}"));
            }
            Ok(())
        };
        let jobs = |a: &mut Args, argv: &mut Vec<String>| -> Result<(), ArgError> {
            if let Some(jobs) = a.id("jobs", false)? {
                let number = jobs.parse::<u32>().is_ok_and(|n| n >= 1);
                if !number && !matches!(jobs.as_str(), "auto" | "half" | "all") {
                    return Err(ArgError(
                        "jobs: must be a number from 1, auto, half or all".into(),
                    ));
                }
                argv.push(format!("--jobs={jobs}"));
            }
            Ok(())
        };
        let release = |a: &mut Args, argv: &mut Vec<String>| -> Result<(), ArgError> {
            let channel = a.id("channel", false)?;
            let version = a.id("version", false)?;
            match (channel, version) {
                (Some(_), Some(_)) => {
                    return Err(ArgError("channel and version: give one of them".into()));
                }
                (Some(c), None) => argv.push(format!("--channel={c}")),
                (None, Some(v)) => argv.push(format!("--version={v}")),
                (None, None) => {}
            }
            if let Some(n) = a.number("day_number", 1, 100_000)? {
                argv.push(format!("--day-number={n}"));
            }
            Ok(())
        };
        let job_limits = |a: &mut Args, tool: Tool| -> Result<(u64, u64), ArgError> {
            Ok((
                a.number("wait_seconds", 0, JOB_WAIT_MAX)?
                    .unwrap_or(JOB_WAIT),
                a.number("timeout_minutes", 1, JOB_MINUTES_MAX)?
                    .unwrap_or_else(|| tool.job_minutes()),
            ))
        };
        let mut page = None;
        match self {
            Self::Project => {}
            Self::Plan => {
                let profile = a.required_id("profile")?;
                argv.extend(["build".into(), profile, "--plan".into()]);
                release(&mut a, &mut argv)?;
                if let Some(until) = a.choice("until", &["configure"])? {
                    argv.push(format!("--until={until}"));
                }
                vendor_dir(&mut a, &mut argv)?;
                rule = Rule::Plan;
            }
            Self::Explain => {
                argv.extend(["explain".into(), a.required_id("subject")?]);
                if let Some(kind) = a.choice("kind", &["feature", "symbol", "module", "code"])? {
                    argv.push(format!("--kind={kind}"));
                }
                if let Some(profile) = a.id("profile", false)? {
                    argv.push(format!("--profile={profile}"));
                }
                vendor_dir(&mut a, &mut argv)?;
            }
            Self::Profile => {
                argv.extend([
                    "profile".into(),
                    "show".into(),
                    a.required_id("profile")?,
                    "--resolved".into(),
                ]);
                if a.flag("origin")? == Some(true) {
                    argv.push("--origin".into());
                }
                vendor_dir(&mut a, &mut argv)?;
                rule = Rule::Profile;
            }
            Self::Features => {
                argv.extend(["vendor".into(), "list".into()]);
                let filter = FeatureFilter {
                    query: a.text("query", 200)?,
                    prefix: a.id("prefix", false)?,
                    branch: a.id("branch", false)?,
                    mode: a.id("mode", false)?,
                    vendor: a.id("vendor", false)?,
                };
                let p = paged(&mut a, FEATURES_PAGE)?;
                page = Some(p);
                rule = Rule::Features(filter, p);
            }
            Self::FeatureCheck => {
                argv.extend(["vendor".into(), "check".into()]);
                argv.extend(a.ids("ids")?);
                if let Some(source) = a.id("source", false)? {
                    argv.push(format!("--source={source}"));
                }
                if let Some(dir) = a.vendor_dirs("vendor_dir", root, false)?.pop() {
                    argv.push(format!("--vendor-dir={dir}"));
                }
                let min_level = a
                    .choice("min_level", &["error", "warning", "note"])?
                    .unwrap_or_else(|| "warning".into());
                let p = paged(&mut a, FEATURES_PAGE)?;
                page = Some(p);
                rule = Rule::FeatureCheck { min_level, page: p };
            }
            Self::Device => {
                argv.extend([
                    "device".into(),
                    "show".into(),
                    a.required_id("device")?,
                    a.required_id("branch")?,
                ]);
                if a.flag("resolved")?.unwrap_or(true) {
                    argv.push("--resolved".into());
                }
            }
            Self::DeviceGaps => {
                argv.extend([
                    "device".into(),
                    "gaps".into(),
                    a.required_id("device")?,
                    a.required_id("branch")?,
                ]);
                if let Some(profile) = a.id("profile", false)? {
                    argv.push(format!("--profile={profile}"));
                }
                if a.flag("strict")? == Some(true) {
                    argv.push("--strict".into());
                }
                vendor_dir(&mut a, &mut argv)?;
                let include_ok = a.flag("include_ok")?.unwrap_or(false);
                let p = paged(&mut a, GAPS_PAGE)?;
                page = Some(p);
                rule = Rule::DeviceGaps {
                    include_ok,
                    page: p,
                };
            }
            Self::Render => {
                argv.extend(["vendor".into(), "render".into(), a.required_id("id")?]);
                if let Some(mode) = a.choice("mode", &["builtin", "module"])? {
                    argv.push(format!("--mode={mode}"));
                }
                for with in a.ids("with")? {
                    argv.push(format!("--with={with}"));
                }
                rule = Rule::Render {
                    paths: a.relative_paths("paths")?,
                };
            }
            Self::Check => {
                argv.extend(["check".into(), "--all".into()]);
                if a.flag("offline")?.unwrap_or(true) {
                    argv.push("--offline".into());
                }
                let mut only = a.ids("only")?;
                let dirs = a.vendor_dirs("vendor_dir", root, true)?;
                // Only the sections that run nothing of the working tree
                // on the host, for a tree that a call names.
                if !dirs.is_empty() {
                    if let Some(section) = only
                        .iter()
                        .find(|name| !Section::parse(name).is_some_and(reads_only))
                    {
                        return Err(ArgError(format!(
                            "only: {section} runs a script of the vendor_dir working tree on the host, or is no section; run that check in a terminal"
                        )));
                    }
                    if only.is_empty() {
                        only = Section::ALL
                            .into_iter()
                            .filter(|section| reads_only(*section))
                            .map(|section| section.as_str().to_string())
                            .collect();
                    }
                }
                for only in only {
                    argv.push(format!("--only={only}"));
                }
                if a.flag("strict")? == Some(true) {
                    argv.push("--strict".into());
                }
                for dir in dirs {
                    argv.push(format!("--vendor-dir={dir}"));
                }
                (wait, minutes) = job_limits(&mut a, self)?;
                rule = self.job_rule();
            }
            Self::Build => {
                argv.extend([LOCKED.into(), "build".into(), a.required_id("profile")?]);
                release(&mut a, &mut argv)?;
                jobs(&mut a, &mut argv)?;
                vendor_dir(&mut a, &mut argv)?;
                match a.choice("qemu", &["auto", "skip", "require"])?.as_deref() {
                    Some("skip") => argv.push("--no-qemu".into()),
                    Some("require") => argv.push("--require-qemu".into()),
                    _ => {}
                }
                if let Some(until) = a.choice("until", &["configure"])? {
                    argv.push(format!("--until={until}"));
                }
                (wait, minutes) = job_limits(&mut a, self)?;
                rule = self.job_rule();
            }
            Self::VerifyQemu => {
                argv.extend([
                    LOCKED.into(),
                    "verify".into(),
                    "qemu".into(),
                    a.required_id("build")?,
                ]);
                let modules = a.id("modules", false)?;
                let all = a.flag("all")? == Some(true);
                let ignore_kmi = a.flag("ignore_kmi")? == Some(true);
                if let Some(modules) = modules {
                    argv.push(format!("--modules={modules}"));
                } else if all || ignore_kmi {
                    return Err(ArgError("all and ignore_kmi need modules".into()));
                }
                if all {
                    argv.push("--all".into());
                }
                if ignore_kmi {
                    argv.push("--ignore-kmi".into());
                }
                if let Some(seconds) = a.number("qemu_timeout", 1, 86_400)? {
                    argv.push(format!("--timeout={seconds}"));
                }
                jobs(&mut a, &mut argv)?;
                (wait, minutes) = job_limits(&mut a, self)?;
                rule = self.job_rule();
            }
            Self::KmiCheck => {
                argv.extend([
                    LOCKED.into(),
                    "kmi".into(),
                    "check".into(),
                    a.required_id("build_id")?,
                ]);
                if let Some(dir) = a.dir("baseline", root)? {
                    argv.push(format!("--baseline={}", dir.display()));
                }
                (wait, minutes) = job_limits(&mut a, self)?;
                rule = self.job_rule();
            }
            Self::Package => {
                argv.extend([LOCKED.into(), "package".into(), a.required_id("build_id")?]);
                (wait, minutes) = job_limits(&mut a, self)?;
                rule = self.job_rule();
            }
            Self::Publish => {
                argv.extend([LOCKED.into(), "publish".into(), "vendor".into()]);
                if a.flag("list")?.unwrap_or(true) {
                    argv.push("--list".into());
                } else if stored {
                    let id = a.required_id("out_id")?;
                    let root = root.ok_or_else(|| ArgError("publish: no project".into()))?;
                    if !crate::job::is_job_id(&id) {
                        return Err(ArgError(format!("out_id: {id:?} is not an export ID")));
                    }
                    // A lossy path would name another directory.
                    let out = publish_dir(root, &id);
                    let out = out.to_str().ok_or_else(|| {
                        ArgError(
                            "publish: the project path is not UTF-8, so it cannot export".into(),
                        )
                    })?;
                    argv.push(format!("--out={out}"));
                } else {
                    export = true;
                }
                (wait, minutes) = job_limits(&mut a, self)?;
            }
            Self::Clean => {
                argv.extend([LOCKED.into(), "clean".into()]);
                for key in ["work", "dist", "cache", "all"] {
                    if a.flag(key)? == Some(true) {
                        argv.push(format!("--{key}"));
                    }
                }
                if argv.len() == 2 {
                    return Err(ArgError(
                        "give at least one of work, dist, cache and all".into(),
                    ));
                }
                (wait, minutes) = job_limits(&mut a, self)?;
            }
            Self::TrustAdd => {
                let url = a.url("url")?;
                argv.extend([LOCKED.into(), "trust".into(), "add".into(), url]);
                if let Some(level) = a.choice("plugins", &["none", "sandbox"])? {
                    argv.push(format!("--plugins={level}"));
                }
            }
            Self::Lock => {
                let kind = a
                    .choice("kind", &["tool", "vendor", "devices", "external"])?
                    .ok_or_else(|| ArgError("kind: required".into()))?;
                let ids = a.ids("ids")?;
                if !ids.is_empty() && kind != "external" {
                    return Err(ArgError("ids: only with kind external".into()));
                }
                match kind.as_str() {
                    "tool" => argv.extend(["lock".into(), "--tool".into()]),
                    "external" => {
                        argv.extend(["external".into(), "lock".into()]);
                        argv.extend(ids);
                    }
                    other => argv.extend([other.to_string(), "lock".into()]),
                }
                (wait, minutes) = job_limits(&mut a, self)?;
            }
            Self::JobStatus | Self::JobResult | Self::JobCancel => {
                job = Some(a.required_id("job_id")?);
            }
        }
        let shape = if matches!(self, Self::JobStatus | Self::JobCancel) {
            Shape::default()
        } else {
            let full = a.choice("view", &["summary", "full"])?.as_deref() == Some("full");
            let sections = a.ids("sections")?;
            let (offset, limit) = match page {
                Some(p) => (p.offset, Some(p.limit)),
                None => (
                    a.number("offset", 0, 1_000_000)?.unwrap_or(0) as usize,
                    a.number("limit", 1, 10_000)?.map(|l| l as usize),
                ),
            };
            Shape {
                full,
                sections,
                offset,
                limit: if page.is_some() && !self.is_paged_section_limit(&original) {
                    None
                } else {
                    limit
                },
            }
        };
        a.finish()?;
        let mut arguments = original;
        // What a job keeps decides its command line and its limit;
        // waiting and the shape of the result do not.
        for key in [
            "view",
            "sections",
            "offset",
            "limit",
            "wait_seconds",
            "paths",
        ] {
            arguments.remove(key);
        }
        Ok(Request {
            tool: self,
            argv,
            rule,
            shape,
            wait,
            minutes,
            job,
            arguments,
            export,
        })
    }

    /// A paged tool slices the arrays of `sections` only when the caller
    /// gave `limit` itself.
    fn is_paged_section_limit(self, original: &Map<String, Value>) -> bool {
        original.get("limit").is_some_and(|v| !v.is_null())
    }
}

/// The directory of the export `id` of `publish`.
pub fn publish_dir(root: &Path, id: &str) -> PathBuf {
    root.join(PUBLISH_DIR).join(id)
}

/// One command line per tool, with every argument the tool takes, for the
/// test that parses them with the lunar command line of this build.
pub fn sample_command_lines(vendor_dir: &Path) -> Vec<Vec<String>> {
    let dir = vendor_dir.display().to_string();
    let samples: Vec<(Tool, Value)> = vec![
        (
            Tool::Plan,
            json!({ "profile": "gki-android16-6.12+walt", "channel": "nightly", "day_number": 2, "until": "configure", "vendor_dir": dir }),
        ),
        (
            Tool::Plan,
            json!({ "profile": "test/x", "version": "2026.12.1" }),
        ),
        (
            Tool::Explain,
            json!({ "subject": "E-REL", "kind": "code", "profile": "p", "vendor_dir": dir }),
        ),
        (
            Tool::Profile,
            json!({ "profile": "p", "origin": true, "vendor_dir": dir }),
        ),
        (Tool::Features, json!({ "query": "walt" })),
        (
            Tool::FeatureCheck,
            json!({ "ids": ["sched/walt", "tool.missing"], "source": "android16-6.12", "vendor_dir": dir }),
        ),
        (
            Tool::Device,
            json!({ "device": "popsicle", "branch": "android16-6.12", "resolved": true }),
        ),
        (
            Tool::DeviceGaps,
            json!({ "device": "popsicle", "branch": "android16-6.12", "profile": "p", "strict": true, "vendor_dir": dir }),
        ),
        (
            Tool::Render,
            json!({ "id": "sched/walt", "mode": "module", "with": ["a/b", "c"] }),
        ),
        (
            Tool::Check,
            json!({ "offline": true, "only": ["vendor", "pins"], "strict": true, "vendor_dir": [dir, format!("lunar-plugins={dir}")] }),
        ),
        (
            Tool::Build,
            json!({ "profile": "gki-android16-6.12+walt", "channel": "nightly", "day_number": 2, "jobs": "half", "vendor_dir": dir, "qemu": "require", "until": "configure", "timeout_minutes": 120 }),
        ),
        (
            Tool::Build,
            json!({ "profile": "p", "version": "2026.12.1", "jobs": "8", "qemu": "skip" }),
        ),
        (
            Tool::VerifyQemu,
            json!({ "build": "p", "modules": "popsicle-os3", "all": true, "ignore_kmi": true, "qemu_timeout": 300, "jobs": "auto" }),
        ),
        (
            Tool::KmiCheck,
            json!({ "build_id": "20261210-p-abc", "baseline": dir }),
        ),
        (Tool::Package, json!({ "build_id": "20261210-p-abc" })),
        (Tool::Publish, json!({ "list": true, "timeout_minutes": 5 })),
        (
            Tool::Clean,
            json!({ "work": true, "dist": true, "cache": true, "all": true }),
        ),
        (
            Tool::TrustAdd,
            json!({ "url": "git@github.com:Org/Repo.git", "plugins": "sandbox" }),
        ),
        (Tool::TrustAdd, json!({ "url": "github.com/Org/Repo" })),
        (Tool::Lock, json!({ "kind": "tool" })),
        (Tool::Lock, json!({ "kind": "vendor" })),
        (Tool::Lock, json!({ "kind": "devices" })),
        (Tool::Lock, json!({ "kind": "external", "ids": ["a", "b"] })),
    ];
    let mut lines: Vec<Vec<String>> = samples
        .into_iter()
        .map(|(tool, args)| {
            tool.parse(args.as_object().cloned(), None)
                .unwrap_or_else(|err| panic!("{}: {err}", tool.name()))
                .argv
        })
        .collect();
    lines.push(
        Tool::Publish
            .parse_stored(
                json!({ "list": false, "out_id": "20261210T000000Z-0a1b" })
                    .as_object()
                    .cloned(),
                Some(vendor_dir),
            )
            .unwrap_or_else(|err| panic!("publish: {err}"))
            .argv,
    );
    lines.push(
        Tool::Clean
            .parse(json!({ "all": true }).as_object().cloned(), None)
            .unwrap_or_else(|err| panic!("clean: {err}"))
            .argv
            .into_iter()
            .chain(["--dry-run".to_string()])
            .collect(),
    );
    lines.extend(
        PROJECT_PARTS
            .iter()
            .map(|(_, argv)| argv.iter().map(|s| (*s).to_string()).collect()),
    );
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(tool: Tool, args: Value) -> Result<Request, ArgError> {
        tool.parse(args.as_object().cloned(), None)
    }

    #[test]
    fn options_are_written_joined() {
        let r = parse(
            Tool::Plan,
            json!({ "profile": "p", "channel": "beta", "day_number": 3 }),
        )
        .unwrap();
        assert_eq!(
            r.argv,
            ["build", "p", "--plan", "--channel=beta", "--day-number=3"]
        );
        let r = parse(Tool::Check, json!({})).unwrap();
        assert_eq!(r.argv, ["check", "--all", "--offline"]);
        assert_eq!((r.wait, r.minutes), (JOB_WAIT, 30));
    }

    #[test]
    fn tools_that_write_keep_the_lock() {
        for tool in TOOLS.into_iter().filter(|tool| !tool.read_only()) {
            assert!(tool.is_job() || tool.confirms(), "{}", tool.name());
        }
        let r = parse(Tool::Build, json!({ "profile": "p", "qemu": "skip" })).unwrap();
        assert_eq!(r.argv, ["--locked", "build", "p", "--no-qemu"]);
        assert_eq!((r.wait, r.minutes), (JOB_WAIT, 90));
        let r = parse(
            Tool::Package,
            json!({ "build_id": "b", "timeout_minutes": 5 }),
        )
        .unwrap();
        assert_eq!(r.argv, ["--locked", "package", "b"]);
        assert_eq!(r.minutes, 5);
        assert_eq!(r.arguments["timeout_minutes"], 5);
        let r = parse(Tool::VerifyQemu, json!({ "build": "b" })).unwrap();
        assert_eq!(r.argv, ["--locked", "verify", "qemu", "b"]);
        assert_eq!(r.minutes, 60);
        assert!(parse(Tool::VerifyQemu, json!({ "build": "b", "all": true })).is_err());
        assert!(parse(Tool::Build, json!({ "profile": "p", "jobs": "0" })).is_err());
        assert!(parse(Tool::Build, json!({ "profile": "p", "jobs": "many" })).is_err());
        assert!(
            parse(
                Tool::Build,
                json!({ "profile": "p", "timeout_minutes": 361 })
            )
            .is_err()
        );
        assert!(parse(Tool::Build, json!({ "profile": "p", "bless": true })).is_err());
    }

    #[test]
    fn tools_that_ask_build_their_command_lines() {
        for tool in TOOLS.into_iter().filter(|tool| tool.confirms()) {
            assert!(!tool.read_only(), "{}", tool.name());
            assert!(tool.needs_project(), "{}", tool.name());
        }
        let r = parse(Tool::Publish, json!({})).unwrap();
        assert_eq!(r.argv, ["--locked", "publish", "vendor", "--list"]);
        assert!(!r.export);
        let r = parse(Tool::Publish, json!({ "list": false })).unwrap();
        assert_eq!(r.argv, ["--locked", "publish", "vendor"]);
        assert!(r.export);
        // Only the server names the export directory.
        assert!(
            parse(
                Tool::Publish,
                json!({ "list": false, "out_id": "20261210T000000Z-0a1b" })
            )
            .is_err()
        );
        let root = Path::new("/p");
        let stored =
            |args: Value| Tool::Publish.parse_stored(args.as_object().cloned(), Some(root));
        let r = stored(json!({ "list": false, "out_id": "20261210T000000Z-0a1b" })).unwrap();
        assert_eq!(
            r.argv,
            [
                "--locked",
                "publish",
                "vendor",
                "--out=/p/.lunar/mcp/publish/20261210T000000Z-0a1b"
            ]
        );
        assert!(stored(json!({ "list": false, "out_id": "../x" })).is_err());
        assert!(stored(json!({ "list": false })).is_err());
        let r = parse(Tool::Clean, json!({ "work": true, "all": false })).unwrap();
        assert_eq!(r.argv, ["--locked", "clean", "--work"]);
        assert!(parse(Tool::Clean, json!({})).is_err());
        assert!(parse(Tool::Clean, json!({ "dist": false })).is_err());
        let r = parse(
            Tool::TrustAdd,
            json!({ "url": "https://GitHub.com/Org/Repo.git" }),
        )
        .unwrap();
        assert_eq!(r.argv[..3], ["--locked", "trust", "add"]);
        assert_eq!(r.argv.len(), 4);
        assert!(!r.argv[3].contains("://"), "{:?}", r.argv);
        let r = parse(
            Tool::TrustAdd,
            json!({ "url": "github.com/Org/Repo", "plugins": "none" }),
        )
        .unwrap();
        assert_eq!(
            r.argv,
            [
                "--locked",
                "trust",
                "add",
                "github.com/Org/Repo",
                "--plugins=none"
            ]
        );
        for level in ["network", "host", "all"] {
            assert!(
                parse(
                    Tool::TrustAdd,
                    json!({ "url": "github.com/Org/Repo", "plugins": level })
                )
                .is_err()
            );
        }
        assert!(
            parse(
                Tool::TrustAdd,
                json!({ "url": "github.com/Org/Repo", "features": true })
            )
            .is_err()
        );
        assert!(parse(Tool::TrustAdd, json!({ "url": "-x" })).is_err());
        assert!(parse(Tool::TrustAdd, json!({ "url": "file:///etc" })).is_err());
        assert!(parse(Tool::TrustAdd, json!({ "url": ["github.com/a/b"] })).is_err());
        assert_eq!(
            parse(Tool::Lock, json!({ "kind": "tool" })).unwrap().argv,
            ["lock", "--tool"]
        );
        assert_eq!(
            parse(Tool::Lock, json!({ "kind": "vendor" })).unwrap().argv,
            ["vendor", "lock"]
        );
        assert_eq!(
            parse(Tool::Lock, json!({ "kind": "devices" }))
                .unwrap()
                .argv,
            ["devices", "lock"]
        );
        assert_eq!(
            parse(Tool::Lock, json!({ "kind": "external", "ids": ["a"] }))
                .unwrap()
                .argv,
            ["external", "lock", "a"]
        );
        assert!(parse(Tool::Lock, json!({ "kind": "vendor", "ids": ["a"] })).is_err());
        assert!(parse(Tool::Lock, json!({ "kind": "plugin" })).is_err());
        assert!(parse(Tool::Lock, json!({})).is_err());
        assert!(parse(Tool::Lock, json!({ "kind": "external", "ids": ["--all"] })).is_err());
    }

    #[test]
    fn a_check_of_a_working_tree_runs_no_script_of_it() {
        let dir = std::env::temp_dir().display().to_string();
        let r = parse(Tool::Check, json!({ "vendor_dir": dir })).unwrap();
        let only: Vec<&str> = r
            .argv
            .iter()
            .filter_map(|arg| arg.strip_prefix("--only="))
            .collect();
        assert_eq!(
            only,
            [
                "vendor", "lock", "profiles", "devices", "allow", "pins", "index"
            ]
        );
        let r = parse(Tool::Check, json!({ "vendor_dir": dir, "only": ["lock"] })).unwrap();
        assert_eq!(
            r.argv.iter().filter(|a| a.starts_with("--only=")).count(),
            1
        );
        for only in ["format", "lock,format", "nothing"] {
            let only: Vec<&str> = only.split(',').collect();
            assert!(parse(Tool::Check, json!({ "vendor_dir": dir, "only": only })).is_err());
        }
        let r = parse(Tool::Check, json!({ "only": ["format"] })).unwrap();
        assert!(r.argv.contains(&"--only=format".to_string()));
        let r = parse(Tool::Check, json!({})).unwrap();
        assert!(!r.argv.iter().any(|a| a.starts_with("--only=")));
    }

    #[test]
    fn bad_arguments_are_refused() {
        assert!(parse(Tool::Plan, json!({ "profile": "-x" })).is_err());
        assert!(parse(Tool::Plan, json!({ "profile": "a/../b" })).is_err());
        assert!(parse(Tool::Plan, json!({ "profile": "" })).is_err());
        assert!(parse(Tool::Plan, json!({})).is_err());
        assert!(
            parse(
                Tool::Plan,
                json!({ "profile": "p", "channel": "a", "version": "b" })
            )
            .is_err()
        );
        assert!(parse(Tool::Explain, json!({ "subject": "x", "bogus": 1 })).is_err());
        assert!(parse(Tool::Check, json!({ "wait_seconds": 51 })).is_err());
        assert!(parse(Tool::Render, json!({ "id": "a", "paths": ["../x"] })).is_err());
        assert!(
            parse(
                Tool::Plan,
                json!({ "profile": "p", "vendor_dir": "/nonexistent/dir" })
            )
            .is_err()
        );
    }

    #[test]
    fn shape_arguments() {
        let r = parse(
            Tool::Plan,
            json!({ "profile": "p", "view": "full", "sections": ["preflight.findings"], "offset": 2, "limit": 3 }),
        )
        .unwrap();
        assert!(r.shape.full);
        assert_eq!(r.shape.sections, ["preflight.findings"]);
        assert_eq!((r.shape.offset, r.shape.limit), (2, Some(3)));
        assert!(!r.arguments.contains_key("view"));
        let r = parse(Tool::Features, json!({ "offset": 50 })).unwrap();
        assert_eq!(
            r.rule,
            Rule::Features(
                FeatureFilter::default(),
                Page {
                    offset: 50,
                    limit: 50
                }
            )
        );
        assert_eq!(r.shape.limit, None);
        assert!(parse(Tool::JobStatus, json!({ "job_id": "x", "view": "full" })).is_err());
    }

    #[test]
    fn schemas_name_every_argument_parse_takes() {
        for tool in TOOLS {
            let schema = tool.input_schema();
            let props = schema["properties"].as_object().unwrap();
            for required in schema["required"].as_array().unwrap() {
                assert!(
                    props.contains_key(required.as_str().unwrap()),
                    "{}",
                    tool.name()
                );
            }
            // An argument the schema does not list is refused.
            let r = tool.parse(json!({ "not_an_argument": 1 }).as_object().cloned(), None);
            assert!(r.is_err(), "{}", tool.name());
        }
    }

    #[test]
    fn names_round_trip() {
        for tool in TOOLS {
            assert_eq!(Tool::by_name(tool.name()), Some(tool));
        }
    }
}
