// SPDX-License-Identifier: Apache-2.0
//! The kernel types gate of a build: derives the kernel types of each compiled feature
//! with `[rust.bindgen]` ([`crate::kmi::kernel_types::derive`]), compares them with the
//! feature's golden `abi/kernel-types.txt` on the KMI branch of the build (`E-BINDGEN`),
//! and with `lunar build --bless` writes the derived types into the vendor working tree.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use serde::Serialize;

use super::Exec;
use crate::build::bless;
use crate::build::feature::{self, BlessRoots, LUNAR_DIR, PlannedFeature};
use crate::build::manifest::objects::{FeatureBindings, branch_version};
use crate::build::problem::codes;
use crate::build::rust_runtime::{self, Runtime};
use crate::infra::error::{ConfigError, ErrorDetails, ErrorExt};
use crate::infra::progress;
use crate::infra::runner::{Mounts, View};
use crate::kmi::kernel_types::{self, Golden, PROBE_DIR, derive};

/// The kbuild command file of the bindgen output, relative to a feature's object
/// directory.
const CMD_FILE: &str = ".ffi_bindings_generated.rs.cmd";
/// The command that refuses or reports a write.
const COMMAND: &str = "lunar build --bless";
/// What to do about a difference.
const HINT: &str = "run \"lunar build --bless\" with --vendor-dir and review the diff";

/// How many of the lunar crate's bindings files, first in `KernelTypes::lunar_files`, the
/// build generates; the others are optional.
const GENERATED_LUNAR_FILES: usize = 2;

/// A golden that `lunar build --bless` wrote or removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlessedFile {
    /// Relative to the vendor root.
    pub file: String,
    /// `written` or `removed`.
    pub action: &'static str,
}

/// The gate for one build.
pub(super) struct KernelTypes<'a> {
    branch: &'a str,
    /// The staged vendor view, whose features' Rust sources are read.
    staged: &'a crate::build::staged::StagedView,
    /// The vendor working trees that `lunar build --bless` writes, by
    /// repository.
    bless: Option<&'a BlessRoots>,
    /// The command that blesses, for the `next` of a difference.
    bless_command: &'a str,
    mounts: &'a Mounts,
    view: &'a View,
    /// The Rust bindings files of the lunar crate.
    lunar_files: Vec<PathBuf>,
    /// The first crate of the Rust runtime, for messages.
    krate: Option<String>,
    lunar: Option<derive::LunarNames>,
    /// The derived types not yet written, by feature.
    pending: BTreeMap<String, BTreeSet<String>>,
    /// What bless wrote so far.
    pub blessed: Vec<BlessedFile>,
}

/// The `[rust.bindgen]` of a planned feature.
pub(super) fn bindgen_of(feature: &PlannedFeature) -> Option<&FeatureBindings> {
    feature
        .spec
        .v2
        .build
        .rust
        .as_ref()
        .and_then(|rust| rust.bindgen.as_ref())
}

/// The FFI boundary of `feature` that holds its bindgen output, when it has
/// `[rust.bindgen]`.
pub(super) fn bindgen_dir_of(feature: &PlannedFeature) -> Option<&str> {
    feature.spec.v2.build.bindgen_dir()
}

impl<'a> KernelTypes<'a> {
    /// The gate of a build of `planned` on the KMI branch `branch` with its host mounts
    /// and the corresponding runner view; the committed bindings of the branch are
    /// read from the provider of the Rust runtime `runtime`. Returns `None` when no
    /// planned feature has `[rust.bindgen]`.
    #[expect(
        clippy::too_many_arguments,
        reason = "the gate keeps each of these for the whole build"
    )]
    pub(super) fn new(
        planned: &[PlannedFeature],
        branch: &'a str,
        staged: &'a crate::build::staged::StagedView,
        bless: Option<&'a BlessRoots>,
        bless_command: &'a str,
        mounts: &'a Mounts,
        view: &'a View,
        runtime: Option<&Runtime>,
    ) -> Option<Self> {
        planned.iter().find(|f| bindgen_of(f).is_some())?;
        let mut lunar_files = vec![
            mounts.out.join("rust/bindings/bindings_generated.rs"),
            mounts.out.join("rust/lunar/bindings_generated.rs"),
        ];
        if let (Some(version), Some(runtime)) = (branch_version(branch), runtime) {
            lunar_files.push(
                mounts
                    .src
                    .join(LUNAR_DIR)
                    .join(&runtime.feature)
                    .join("bindgen")
                    .join(format!("v{}", version.replace('.', "_")))
                    .join("bindings.rs"),
            );
        }
        Some(Self {
            branch,
            staged,
            bless,
            bless_command,
            mounts,
            view,
            lunar_files,
            krate: runtime.map(|runtime| runtime.crate_name().to_string()),
            lunar: None,
            pending: BTreeMap::new(),
            blessed: Vec::new(),
        })
    }

    /// The command file of the built-in feature `id` whose bindgen output
    /// lies in its FFI boundary `ffi_dir` (relative to the feature).
    pub(super) fn builtin_cmd(&self, id: &str, ffi_dir: &str) -> PathBuf {
        self.mounts
            .out
            .join(LUNAR_DIR)
            .join(feature::tree_dir(id))
            .join(ffi_dir)
            .join(CMD_FILE)
    }

    /// The command file of a module feature built in `dir` whose bindgen
    /// output lies in its FFI boundary `ffi_dir`.
    pub(super) fn module_cmd(dir: &Path, ffi_dir: &str) -> PathBuf {
        dir.join(ffi_dir).join(CMD_FILE)
    }

    fn view_workdir(&self, workdir: &Path) -> Result<PathBuf> {
        let out = (&self.mounts.out, &self.view.out);
        let modules = self.mounts.modules.as_ref().zip(self.view.modules.as_ref());
        for (host, view) in [out].into_iter().chain(modules) {
            if let Ok(relative) = workdir.strip_prefix(host) {
                return Ok(view.join(relative));
            }
        }
        Err(anyhow!(
            "the bindgen working directory {} is outside the kernel output tree and the modules mount",
            workdir.display()
        ))
    }

    /// The kernel types of `feature`, from its bindgen command file `cmd` (`None`
    /// without one: kbuild did not run its bindgen).
    fn derive(
        &mut self,
        exec: &Exec,
        feature: &PlannedFeature,
        cmd: &Path,
    ) -> Result<Option<BTreeSet<String>>> {
        let Some(bindgen) = bindgen_of(feature) else {
            return Ok(None);
        };
        let id = &feature.spec.name;
        let cmd_text = match fs::read_to_string(cmd) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err).with_context(|| format!("cannot read {}", cmd.display())),
        };
        if self.lunar.is_none() {
            // The kernel's and the lunar crate's generated bindings must be there: without
            // them the lunar crate's types would count as kernel types. After a failed
            // make (with -k) they may be missing while a feature's bindgen ran.
            for path in &self.lunar_files[..GENERATED_LUNAR_FILES] {
                if !path.is_file() {
                    return Err(anyhow!(
                        "{} is missing, so the types of {} are unknown",
                        path.display(),
                        rust_runtime::crate_text(self.krate.as_deref())
                    ));
                }
            }
            let files: Vec<&Path> = self.lunar_files.iter().map(PathBuf::as_path).collect();
            self.lunar = Some(derive::lunar_names(&files)?);
        }
        let lunar = self.lunar.as_ref().expect("read above");
        let flat = feature::flat_name(id);
        let relative = format!("{PROBE_DIR}/{flat}");
        let dir = self.mounts.out.join(&relative);
        let view_dir = self.view.out.join(&relative);
        fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
        let roots = derive::rust_roots(&self.staged.join(id), &feature.spec.v2.facts)?;
        let plan = derive::plan(
            &cmd_text,
            roots,
            lunar,
            &bindgen.file_names.types,
            &view_dir.join("probe.rs").display().to_string(),
            &view_dir.join("probe.d").display().to_string(),
        )
        .with_context(|| format!("{id}: cannot make the bindgen probe from {}", cmd.display()))?;
        let workdir = plan
            .workdir(cmd, &self.mounts.out)
            .and_then(|host| self.view_workdir(&host))
            .with_context(|| {
                format!(
                    "{id}: cannot find the bindgen working directory from {}",
                    cmd.display()
                )
            })?;
        let output = dir.join("probe.rs");
        let _ = fs::remove_file(&output);
        fs::write(dir.join("probe.sh"), plan.script())
            .with_context(|| format!("cannot write {}", dir.display()))?;
        let name = format!("kernel-types-{flat}");
        let outcome = exec.run_in(
            &name,
            vec![
                "sh".to_string(),
                view_dir.join("probe.sh").display().to_string(),
            ],
            true,
            Some(workdir),
        )?;
        exec.require(&name, &outcome)
            .with_context(|| format!("{id}: the bindgen probe of its kernel types failed"))?;
        let text = fs::read_to_string(&output)
            .with_context(|| format!("cannot read {}", output.display()))?;
        let derived = plan
            .finish(&text)
            .with_context(|| format!("{id}: cannot derive its kernel types"))?;
        Ok(Some(derived))
    }

    /// The difference of the derived types of `feature` from its golden, one line; `None`
    /// when they agree.
    fn difference(&self, feature: &PlannedFeature, derived: &BTreeSet<String>) -> Option<String> {
        let listed = bindgen_of(feature)
            .and_then(|b| b.kernel_types.get(self.branch))
            .cloned()
            .unwrap_or_default();
        let (missing, extra) = kernel_types::differences(&listed, derived);
        if missing.is_empty() && extra.is_empty() {
            return None;
        }
        let mut parts = Vec::new();
        if !missing.is_empty() {
            parts.push(format!("needs {} that it lacks", missing.join(", ")));
        }
        if !extra.is_empty() {
            parts.push(format!("lists {} that nothing needs", extra.join(", ")));
        }
        Some(format!(
            "{} {}/{}: on {} the golden {}",
            codes::E_BINDGEN,
            feature.spec.name,
            kernel_types::FILE,
            self.branch,
            parts.join("; and it ")
        ))
    }

    /// Derives and checks the features `features` with their command files: a difference
    /// fails, unless the build blesses, which keeps the types to write.
    pub(super) fn check(
        &mut self,
        exec: &Exec,
        features: &[(&PlannedFeature, PathBuf)],
    ) -> Result<()> {
        let mut differences = Vec::new();
        let mut first = None;
        for (feature, cmd) in features {
            let id = &feature.spec.name;
            let derived = progress::step(
                progress::Verb::Checking,
                &format!("{id} kernel types"),
                |_| self.derive(exec, feature, cmd),
            )?;
            let Some(derived) = derived else {
                progress::detail(&format!(
                    "{id}: no bindgen command was run; kernel types not checked"
                ));
                continue;
            };
            match self.difference(feature, &derived) {
                None => progress::detail(&format!(
                    "{id}: kernel types match {} ({} on {})",
                    kernel_types::FILE,
                    derived.len(),
                    self.branch
                )),
                Some(line) if self.bless.is_some() => progress::note(&line),
                Some(line) => {
                    first.get_or_insert_with(|| format!("{id}/{}", kernel_types::FILE));
                    differences.push(line);
                }
            }
            if self.bless.is_some() {
                self.pending.insert(id.clone(), derived);
            }
        }
        if differences.is_empty() {
            return Ok(());
        }
        Err(anyhow!(
            "the kernel types that the build derives differ from the golden:\n  {}",
            differences.join("\n  ")
        )
        .coded(
            ErrorDetails::new(codes::E_BINDGEN)
                .at(first.unwrap_or_default())
                .hint(HINT)
                .next(self.bless_command),
        ))
    }

    /// After make failed with `err`: derives the features `features` that have a command
    /// file, as far as that goes, and adds what differs as notes; with bless keeps what it
    /// derived for [`finish`](Self::finish). `err` is returned as it is.
    pub(super) fn after_failure(
        &mut self,
        exec: &Exec,
        features: &[(&PlannedFeature, PathBuf)],
        err: anyhow::Error,
    ) -> anyhow::Error {
        for (feature, cmd) in features {
            let id = &feature.spec.name;
            match self.derive(exec, feature, cmd) {
                Ok(Some(derived)) => {
                    if let Some(line) = self.difference(feature, &derived) {
                        progress::note(&format!("{line} ({HINT})"));
                    }
                    if self.bless.is_some() {
                        self.pending.insert(id.clone(), derived);
                    }
                }
                Ok(None) => {}
                Err(derive_err) => progress::note(&format!(
                    "{id}: the kernel types could not be derived after the failure: {derive_err:#}"
                )),
            }
        }
        err
    }

    /// At the end of the pipeline, with `result` its outcome: with bless, writes the
    /// goldens of every batch that ran, once ([`flush`](Self::flush)), so that a batch
    /// whose repository has no working tree keeps the goldens of every other batch
    /// unwritten too. After a failure, a refusal or a write that fails is a note and the
    /// build's error is returned as it is.
    pub(super) fn finish<T>(&mut self, result: Result<T>) -> Result<T> {
        match result {
            Ok(value) => {
                self.flush()?;
                Ok(value)
            }
            Err(err) => {
                let before = self.blessed.len();
                match self.flush() {
                    Ok(()) if self.blessed.len() > before => {
                        progress::note(&format!(
                            "{COMMAND} wrote the goldens above after the failure; run the build again"
                        ));
                    }
                    Ok(()) => {}
                    Err(write_err) => progress::note(&format!("{write_err:#}")),
                }
                Err(err)
            }
        }
    }

    /// With bless, writes the goldens of the features derived by every batch whose text changes,
    /// each into the working tree of its repository. A golden that would change in a
    /// repository without a working tree is refused, and then nothing is written.
    pub(super) fn flush(&mut self) -> Result<()> {
        let Some(roots) = self.bless else {
            return Ok(());
        };
        let pending = std::mem::take(&mut self.pending);
        let mut writes: Vec<(&Path, String, Option<String>)> = Vec::new();
        let mut problems = Vec::new();
        let mut untreed = Vec::new();
        for (id, derived) in &pending {
            let file = format!("{id}/{}", kernel_types::FILE);
            let repo = &self.staged.repo_of(id).id;
            let root = roots.get(repo).map(PathBuf::as_path);
            // Without a working tree, the golden the build staged.
            let path = match root {
                Some(root) => root.join(&file),
                None => self.staged.join(&file),
            };
            // Also when its text would not change: a linked golden is refused.
            if let Some(root) = root
                && let Some(problem) = bless::linked_component(root, &file, COMMAND)
            {
                problems.push(problem);
                continue;
            }
            let (old_text, old) = match fs::read(&path) {
                Ok(bytes) => match String::from_utf8(bytes) {
                    Ok(text) => {
                        let (lines, errors) = kernel_types::parse(&text);
                        if let Some((line, message)) = errors.first() {
                            problems.push(format!("{file}:{line}: {message}; fix or delete it"));
                            continue;
                        }
                        (Some(text), kernel_types::golden_of(&lines))
                    }
                    Err(_) => {
                        problems.push(format!("{file}: is not UTF-8 text"));
                        continue;
                    }
                },
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => (None, Golden::new()),
                Err(err) => {
                    problems.push(format!("{file}: cannot read it: {err}"));
                    continue;
                }
            };
            let text =
                kernel_types::render(&kernel_types::replace_branch(&old, self.branch, derived));
            if text == old_text {
                continue;
            }
            let Some(root) = root else {
                untreed.push(format!(
                    "{file}: repository {repo} is read from its locked commit; pass --vendor-dir {repo}=<dir> to bless {repo}"
                ));
                continue;
            };
            // The merge with the other branches' rows must be a golden the build loads.
            if let Some((line, message)) = text
                .as_deref()
                .and_then(|text| kernel_types::parse(text).1.into_iter().next())
            {
                problems.push(format!(
                    "{file}: with the rows of {} it would be invalid at line {line}: {message}",
                    self.branch
                ));
                continue;
            }
            writes.push((root, file, text));
        }
        if !problems.is_empty() || !untreed.is_empty() {
            let hint = if problems.is_empty() {
                "pass --vendor-dir <id>=<dir> for each repository it names and run the build with --bless again; it wrote no golden"
            } else {
                "repair, delete or replace the files it names and run the build with --bless again; it wrote no golden"
            };
            problems.extend(untreed);
            return Err(ConfigError::many(problems)
                .with_code(bless::BLESS_FAILED)
                .with_hint(hint)
                .with_next("lunar vendor check")
                .into());
        }
        for (root, file, text) in writes {
            let path = root.join(&file);
            let action = match text {
                Some(text) => {
                    if let Some(parent) = path.parent() {
                        fs::create_dir_all(parent)
                            .with_context(|| format!("cannot create {}", parent.display()))?;
                    }
                    bless::replace_file(&path, &text)?;
                    "written"
                }
                None => {
                    fs::remove_file(&path)
                        .with_context(|| format!("cannot remove {}", path.display()))?;
                    "removed"
                }
            };
            progress::note(&format!("{COMMAND}: {action} {file}"));
            self.blessed.push(BlessedFile { file, action });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;

    use super::*;
    use crate::build::pipeline::Env;
    use crate::build::staged::{StagedRepo, StagedView};
    use crate::config::FeatureMode;
    use crate::infra::error::error_report;
    use crate::infra::home::Home;
    use crate::infra::runner::{HostRunner, Runner};

    const BRANCH: &str = "android16-6.12";
    const ID: &str = "sched/demo";
    /// What the fake bindgen writes: `demo_rq` holds `rq_flags` by value and points to
    /// `unused_t`, which the feature does not use.
    const OUTPUT: &str = "pub struct demo_rq { pub flags: rq_flags, pub next: *mut demo_rq }\n\
                          pub struct rq_flags { pub f: u32 }\n\
                          pub struct unused_t { pub u: u32 }\n";

    struct Fixture {
        dir: PathBuf,
        runner: Runner,
        home: Home,
        mounts: Mounts,
        feature: PlannedFeature,
    }

    fn fixture(name: &str, golden: &[&str]) -> Fixture {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/kernel-types")
            .join(name);
        let _ = fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let bindgen = bin.join("bindgen");
        fs::write(
            &bindgen,
            format!(
                r#"#!/bin/sh
if [ ! -f "$1" ]; then
    printf 'header %s does not exist\n' "$1" >&2
    exit 1
fi
while [ "$#" -gt 0 ]; do
    case "$1" in
        -o) out=$2 ;;
        -Wp,-MMD,*) depfile=${{1#-Wp,-MMD,}} ;;
    esac
    shift
done
: > "$depfile" || exit 1
printf '%s' '{OUTPUT}' > "$out"
"#
            ),
        )
        .unwrap();
        fs::set_permissions(&bindgen, fs::Permissions::from_mode(0o755)).unwrap();
        let home = Home::new(dir.join("home"));
        let runner = Runner::Host(HostRunner {
            home: home.clone(),
            search_dirs: vec![
                bin.clone(),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
            ],
        });
        let mounts = Mounts {
            src: dir.join("src"),
            out: dir.join("out"),
            toolchains: Vec::new(),
            ccache: None,
            modules: None,
            home: dir.join("build-home"),
            tmp: dir.join("tmp"),
        };
        for path in [
            &mounts.src,
            &mounts.out,
            &mounts.home,
            &mounts.tmp,
            &dir.join("logs"),
        ] {
            fs::create_dir_all(path).unwrap();
        }
        for generated in ["rust/bindings", "rust/lunar"] {
            let path = mounts.out.join(generated);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("bindings_generated.rs"), "").unwrap();
        }
        let source = dir.join("vendor").join(ID).join("ffi");
        fs::create_dir_all(&source).unwrap();
        fs::write(
            source.join("mod.rs"),
            "mod private {\n    use lunar::bindings::*;\n    include!(\"ffi_bindings.rs\");\n}\n\
             pub(crate) fn f(rq: *mut private::demo_rq) {}\n",
        )
        .unwrap();
        let cmd_dir = mounts.out.join("lunar").join(ID).join("ffi");
        fs::create_dir_all(&cmd_dir).unwrap();
        fs::write(cmd_dir.join("demo.h"), "").unwrap();
        fs::write(
            cmd_dir.join(CMD_FILE),
            format!(
                "savedcmd_lunar/{ID}/ffi/ffi_bindings_generated.rs := {} lunar/{ID}/ffi/demo.h --no-recursive-allowlist --generate types --allowlist-type 'demo_rq' -o lunar/{ID}/ffi/ffi_bindings_generated.rs -- -Wp,-MMD,lunar/{ID}/ffi/.ffi_bindings_generated.rs.d -I./include\n",
                bindgen.display()
            ),
        )
        .unwrap();
        let mut spec = crate::build::feature::tests::manifest_spec(
            ID,
            "[support]\nmodes = [\"builtin\", \"module\"]\nbranches = [\"*\"]\n",
            "[enable]\ntype = \"bool\"\n",
            "[rust]\nbindgen = { header = \"ffi/demo.h\" }\n[[object]]\nname = \"demo\"\nsources = [\"main.rs\"]\nwhen = \"enable\"\n",
        );
        let v2 = Arc::make_mut(&mut spec.v2);
        let bindgen = v2.build.rust.as_mut().unwrap().bindgen.as_mut().unwrap();
        if !golden.is_empty() {
            bindgen.kernel_types.insert(
                BRANCH.to_string(),
                golden.iter().map(|n| (*n).to_string()).collect(),
            );
        }
        let staged = dir.join("vendor").join(ID);
        v2.facts = Arc::new(crate::build::facts::recorded::of_dir_with(
            &staged, &v2.build,
        ));
        Fixture {
            dir,
            runner,
            home,
            mounts,
            feature: PlannedFeature {
                spec,
                mode: FeatureMode::Builtin,
                layer_config: false,
            },
        }
    }

    impl Fixture {
        /// Runs `body` with the gate, blessing into `bless`, the working tree of
        /// lunar's repository.
        fn with_gate<T>(
            &self,
            bless: Option<&Path>,
            body: impl FnOnce(&Exec, &mut KernelTypes, PathBuf) -> T,
        ) -> T {
            let roots =
                bless.map(|dir| BlessRoots::from([("lunar".to_string(), dir.to_path_buf())]));
            let staged = StagedView::single(self.dir.join("vendor"), Vec::new());
            self.with_gate_in(&staged, roots.as_ref(), body)
        }

        /// Runs `body` with the gate of the staged view `staged`, blessing into
        /// the working trees `bless`.
        fn with_gate_in<T>(
            &self,
            staged: &StagedView,
            bless: Option<&BlessRoots>,
            body: impl FnOnce(&Exec, &mut KernelTypes, PathBuf) -> T,
        ) -> T {
            self.with_slot_in(staged, bless, |exec, gate, cmd| {
                body(exec, gate.as_mut().unwrap(), cmd)
            })
        }

        /// [`with_gate_in`](Self::with_gate_in) with the gate as the
        /// pipeline holds it.
        fn with_slot_in<T>(
            &self,
            staged: &StagedView,
            bless: Option<&BlessRoots>,
            body: impl FnOnce(&Exec, &mut Option<KernelTypes>, PathBuf) -> T,
        ) -> T {
            let env = Env {
                home: &self.home,
                runner: &self.runner,
            };
            let rerun = Vec::new();
            let exec = Exec {
                env: &env,
                mounts: &self.mounts,
                vars: &[],
                logs: self.dir.join("logs"),
                rerun: &rerun,
            };
            let planned = [self.feature.clone()];
            let view = self.runner.view(&self.mounts).unwrap();
            let gate = KernelTypes::new(
                &planned,
                BRANCH,
                staged,
                bless,
                "lunar build demo --bless --vendor-dir v",
                &self.mounts,
                &view,
                Some(&crate::build::rust_runtime::lunar()),
            )
            .unwrap();
            let cmd = gate.builtin_cmd(ID, "ffi");
            body(&exec, &mut Some(gate), cmd)
        }
    }

    #[test]
    fn the_derived_types_must_equal_the_golden_of_the_branch() {
        let f = fixture("agree", &["demo_rq", "rq_flags"]);
        f.with_gate(None, |exec, gate, cmd| {
            gate.check(exec, &[(&f.feature, cmd)])
        })
        .unwrap();
        // A type the golden lacks, and one nothing needs.
        for (name, golden, needle) in [
            (
                "lacks",
                &["demo_rq"][..],
                "on android16-6.12 the golden needs rq_flags that it lacks",
            ),
            (
                "extra",
                &["demo_rq", "rq_flags", "unused_t"][..],
                "the golden lists unused_t that nothing needs",
            ),
            ("none", &[][..], "needs demo_rq, rq_flags that it lacks"),
        ] {
            let f = fixture(name, golden);
            let err = f
                .with_gate(None, |exec, gate, cmd| {
                    gate.check(exec, &[(&f.feature, cmd)])
                })
                .unwrap_err();
            let report = error_report(&err);
            assert_eq!(report.code, "E-BINDGEN");
            assert_eq!(report.exit_code, 1);
            assert_eq!(
                report.at.as_deref(),
                Some("sched/demo/abi/kernel-types.txt")
            );
            assert_eq!(report.next, ["lunar build demo --bless --vendor-dir v"]);
            assert!(format!("{err:#}").contains(needle), "{err:#}");
        }
        // A feature whose bindgen did not run is not checked.
        let f = fixture("not-run", &["demo_rq"]);
        f.with_gate(None, |exec, gate, _| {
            gate.check(exec, &[(&f.feature, f.dir.join("missing.cmd"))])
        })
        .unwrap();
    }

    #[test]
    fn a_module_probe_runs_in_the_module_directory() {
        let mut fixture = fixture("module-target", &["demo_rq", "rq_flags"]);
        let modules = fixture.dir.join("modules");
        let module = modules.join("oems/demo");
        fixture.mounts.modules = Some(modules);
        fixture.feature.mode = FeatureMode::Module;
        fs::create_dir_all(module.join("ffi")).unwrap();
        fs::write(module.join("ffi/hooks.h"), "").unwrap();
        let cmd = KernelTypes::module_cmd(&module, "ffi");
        fs::write(
            &cmd,
            format!(
                "savedcmd_ffi/ffi_bindings_generated.rs := {} ././ffi/hooks.h --no-recursive-allowlist --generate types --allowlist-type 'demo_rq' -o ffi/ffi_bindings_generated.rs -- -Wp,-MMD,ffi/.ffi_bindings_generated.rs.d -I./include\n",
                fixture.dir.join("bin/bindgen").display(),
            ),
        )
        .unwrap();
        fixture
            .with_gate(None, |exec, gate, _| {
                gate.check(exec, &[(&fixture.feature, cmd)])
            })
            .unwrap();
        let probe_dir = fixture
            .mounts
            .out
            .join(PROBE_DIR)
            .join(feature::flat_name(ID));
        assert!(probe_dir.join("probe.d").is_file());
    }

    #[test]
    fn bless_refuses_a_golden_of_a_repository_without_a_working_tree() {
        let f = fixture("bless-untreed", &["demo_rq"]);
        let tree = f.dir.join("tree");
        fs::create_dir_all(&tree).unwrap();
        // The feature's repository acme, whose namespace is its first name,
        // is read from its locked commit: only lunar has a working tree.
        let vendor = f.dir.join("vendor");
        let repo = |id: &str, namespace: &str| StagedRepo {
            id: id.to_string(),
            namespace: namespace.to_string(),
            dir: vendor.clone(),
            vendors: Vec::new(),
        };
        let staged = StagedView::new(vec![repo("lunar", ""), repo("acme", "sched")]);
        let roots = BlessRoots::from([("lunar".to_string(), tree.clone())]);
        let err = f
            .with_gate_in(&staged, Some(&roots), |exec, gate, cmd| {
                let checked = gate.check(exec, &[(&f.feature, cmd)]);
                gate.finish(checked)
            })
            .unwrap_err();
        assert_eq!(error_report(&err).code, bless::BLESS_FAILED);
        assert!(
            format!("{err:#}").contains("pass --vendor-dir acme=<dir> to bless acme"),
            "{err:#}"
        );
        assert!(!tree.join(ID).exists());
        // With acme's tree the golden goes there.
        let roots = BlessRoots::from([("acme".to_string(), tree.clone())]);
        f.with_gate_in(&staged, Some(&roots), |exec, gate, cmd| {
            let checked = gate.check(exec, &[(&f.feature, cmd)]);
            gate.finish(checked)
        })
        .unwrap();
        assert!(tree.join(ID).join(kernel_types::FILE).is_file());
    }

    #[test]
    fn a_later_batch_without_a_working_tree_keeps_every_golden_unwritten() {
        let f = fixture("bless-later-untreed", &["demo_rq"]);
        let tree = f.dir.join("tree");
        fs::create_dir_all(&tree).unwrap();
        let vendor = f.dir.join("vendor");
        let repo = |id: &str, namespace: &str| StagedRepo {
            id: id.to_string(),
            namespace: namespace.to_string(),
            dir: vendor.clone(),
            vendors: Vec::new(),
        };
        let roots = BlessRoots::from([("lunar".to_string(), tree.clone())]);
        // An earlier batch checks a feature of lunar's repository, which has
        // a working tree; the later batch fails, and its feature is in
        // `later`'s repository. The batches run as the pipeline runs them.
        let mut other = f.feature.clone();
        other.spec.name = "core/other".to_string();
        let original = || anyhow!("make failed").coded(ErrorDetails::new("build.make_failed"));
        let run = |staged: &StagedView, succeed: bool| {
            f.with_slot_in(staged, Some(&roots), |exec, gate, cmd| {
                super::super::run_gated(gate, |gate| {
                    let gate = gate.as_mut().unwrap();
                    gate.check(exec, &[(&other, cmd.clone())])?;
                    if succeed {
                        gate.check(exec, &[(&f.feature, cmd)])
                    } else {
                        Err(gate.after_failure(exec, &[(&f.feature, cmd)], original()))
                    }
                })
            })
        };
        let golden = tree.join("core/other").join(kernel_types::FILE);
        // In acme, which has no working tree: nothing is written, after a
        // failure or not.
        let staged = StagedView::new(vec![repo("lunar", ""), repo("acme", "sched")]);
        let err = run(&staged, false).unwrap_err();
        assert_eq!(error_report(&err).code, "build.make_failed");
        assert!(!golden.exists());
        let err = run(&staged, true).unwrap_err();
        assert_eq!(error_report(&err).code, bless::BLESS_FAILED);
        assert!(!golden.exists());
        // In lunar's: the golden of the earlier batch is written at the end,
        // also after the later batch failed.
        let staged = StagedView::new(vec![repo("lunar", "")]);
        let err = run(&staged, false).unwrap_err();
        assert_eq!(error_report(&err).code, "build.make_failed");
        assert!(golden.is_file());
        assert!(tree.join(ID).join(kernel_types::FILE).is_file());
    }

    #[test]
    fn bless_writes_the_branch_and_keeps_the_others() {
        let f = fixture("bless", &["demo_rq"]);
        let tree = f.dir.join("tree");
        let golden = tree.join(ID).join(kernel_types::FILE);
        fs::create_dir_all(golden.parent().unwrap()).unwrap();
        let header = format!("# {}\n", kernel_types::MARKER);
        fs::write(
            &golden,
            format!("{header}android16-6.12\tdemo_rq\nandroid17-6.18\tother\n"),
        )
        .unwrap();
        let blessed = f.with_gate(Some(&tree), |exec, gate, cmd| {
            let checked = gate.check(exec, &[(&f.feature, cmd)]);
            gate.finish(checked).unwrap();
            gate.blessed.clone()
        });
        assert_eq!(
            blessed,
            [BlessedFile {
                file: "sched/demo/abi/kernel-types.txt".into(),
                action: "written"
            }]
        );
        assert_eq!(
            fs::read_to_string(&golden).unwrap(),
            format!(
                "{header}android16-6.12\tdemo_rq\nandroid16-6.12\trq_flags\nandroid17-6.18\tother\n"
            )
        );
        // Again: nothing changes, nothing is written.
        let again = f.with_gate(Some(&tree), |exec, gate, cmd| {
            let checked = gate.check(exec, &[(&f.feature, cmd)]);
            gate.finish(checked).unwrap();
            gate.blessed.clone()
        });
        assert!(again.is_empty());
        // A golden that bless cannot read is refused, and so is a symbolic link.
        fs::write(&golden, "android16-6.12\tdemo_rq\n").unwrap();
        let err = f
            .with_gate(Some(&tree), |exec, gate, cmd| {
                let checked = gate.check(exec, &[(&f.feature, cmd)]);
                gate.finish(checked)
            })
            .unwrap_err();
        assert_eq!(error_report(&err).code, bless::BLESS_FAILED);
        fs::remove_file(&golden).unwrap();
        std::os::unix::fs::symlink(f.dir.join("elsewhere"), &golden).unwrap();
        let err = f
            .with_gate(Some(&tree), |exec, gate, cmd| {
                let checked = gate.check(exec, &[(&f.feature, cmd)]);
                gate.finish(checked)
            })
            .unwrap_err();
        assert!(format!("{err:#}").contains("is a symbolic link"), "{err:#}");
        assert!(!f.dir.join("elsewhere").exists());
        // Also a link to a golden whose text would not change.
        let same = f.dir.join("same.txt");
        fs::write(
            &same,
            format!("{header}android16-6.12\tdemo_rq\nandroid16-6.12\trq_flags\n"),
        )
        .unwrap();
        fs::remove_file(&golden).unwrap();
        std::os::unix::fs::symlink(&same, &golden).unwrap();
        let err = f
            .with_gate(Some(&tree), |exec, gate, cmd| {
                let checked = gate.check(exec, &[(&f.feature, cmd)]);
                gate.finish(checked)
            })
            .unwrap_err();
        assert!(format!("{err:#}").contains("is a symbolic link"), "{err:#}");
        // A merge that leaves two branches of one kernel version is refused.
        fs::remove_file(&golden).unwrap();
        let other = format!("{header}android17-6.12\tother\n");
        fs::write(&golden, &other).unwrap();
        let err = f
            .with_gate(Some(&tree), |exec, gate, cmd| {
                let checked = gate.check(exec, &[(&f.feature, cmd)]);
                gate.finish(checked)
            })
            .unwrap_err();
        assert_eq!(error_report(&err).code, bless::BLESS_FAILED);
        assert!(
            format!("{err:#}").contains("same kernel version"),
            "{err:#}"
        );
        assert_eq!(fs::read_to_string(&golden).unwrap(), other);
    }

    #[test]
    fn after_a_failed_make_the_error_stays_and_bless_still_writes() {
        let f = fixture("failed", &["demo_rq"]);
        let original = || anyhow!("make failed").coded(ErrorDetails::new("build.make_failed"));
        let err = f.with_gate(None, |exec, gate, cmd| {
            let err = gate.after_failure(exec, &[(&f.feature, cmd)], original());
            gate.finish::<()>(Err(err)).unwrap_err()
        });
        assert_eq!(format!("{err:#}"), "make failed");
        assert_eq!(error_report(&err).code, "build.make_failed");
        let tree = f.dir.join("tree");
        let err = f.with_gate(Some(&tree), |exec, gate, cmd| {
            let err = gate.after_failure(exec, &[(&f.feature, cmd)], original());
            gate.finish::<()>(Err(err)).unwrap_err()
        });
        assert_eq!(error_report(&err).code, "build.make_failed");
        assert_eq!(
            fs::read_to_string(tree.join(ID).join(kernel_types::FILE)).unwrap(),
            format!(
                "# {}\nandroid16-6.12\tdemo_rq\nandroid16-6.12\trq_flags\n",
                kernel_types::MARKER
            )
        );
    }

    #[test]
    fn without_the_generated_lunar_bindings_nothing_is_derived_or_written() {
        let f = fixture("no-lunar", &["demo_rq"]);
        fs::remove_file(f.mounts.out.join("rust/lunar/bindings_generated.rs")).unwrap();
        let err = f
            .with_gate(None, |exec, gate, cmd| {
                gate.check(exec, &[(&f.feature, cmd)])
            })
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("rust/lunar/bindings_generated.rs is missing"),
            "{err:#}"
        );
        let tree = f.dir.join("tree");
        let err = f.with_gate(Some(&tree), |exec, gate, cmd| {
            gate.after_failure(exec, &[(&f.feature, cmd)], anyhow!("make failed"))
        });
        assert_eq!(format!("{err:#}"), "make failed");
        assert!(!tree.join(ID).join(kernel_types::FILE).exists());
    }
}
