use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use super::core_api::{
    config::{Project, Repo, trust::Trust},
    source::fetch,
    tool::project_template,
};

pub const BRANCH: &str = "android16-6.12";
pub const TAG: &str = "android16-6.12-2026-03_r73";
pub const ALPHA_START: &str = "alpha/patches/android16-6.12/0002-alpha-start.patch";
pub const ALPHA_END: &str = "alpha/patches/android16-6.12/0007-alpha-end.patch";
pub const BETA: &str = "beta/patches/android16-6.12/0001-beta.patch";
pub const PROFILE: &str = "patches/0001-profile.patch";

pub struct Fixture {
    pub root: PathBuf,
    pub project: PathBuf,
    pub vendor: PathBuf,
    pub home: PathBuf,
}

impl Fixture {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let root =
                std::env::temp_dir().join(format!("lunar-test-dev-{}-{id}", std::process::id()));
            match fs::create_dir(&root) {
                Ok(()) => break root,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("{}: {err}", root.display()),
            }
        };
        let fixture = Self {
            project: root.join("project"),
            vendor: root.join("vendor"),
            home: root.join("cache"),
            root,
        };
        write(
            &fixture.project,
            "lunar.toml",
            r#"vendor = [{ id = "lunar", local = "../vendor", url = "https://example.invalid/vendor" }]

[general]
generate_modinfo = false

[release]
name = "fixture"
gki = { package_prefix = "Fixture-GKI", public_repo = "example/gki" }
ogki = { install_warning = "For fixture devices.", package_prefix = "Fixture-OGKI", public_repo = "example/ogki" }
"#,
        );
        let mut trust = Trust::default();
        trust.add_features("example.invalid/vendor");
        trust.save(&fixture.project).unwrap();
        write(
            &fixture.project,
            "toolchains.toml",
            project_template::TOOLCHAINS,
        );
        write(
            &fixture.project,
            &format!("sources/{BRANCH}.toml"),
            project_template::source(BRANCH).unwrap().replace(
                "kernel_dir = \".\"",
                "kernel_dir = \".\"\nprotected_exports = [\"protected.txt\", \"unused.txt\"]",
            ),
        );
        fixture.profile("demo", &["alpha", "beta", "empty"], true);
        write(
            &fixture.vendor,
            "vendor.toml",
            include_str!("vendor-v2/vendor.toml"),
        );
        write(
            &fixture.vendor,
            "tombi.toml",
            include_str!("../../tombi.toml"),
        );
        let kernel = fixture.root.join("kernel");
        fs::create_dir(&kernel).unwrap();
        git(&kernel, &["init", "-q", "--initial-branch=main"]);
        git(
            &kernel,
            &["commit", "-qm", "Unfetched parent", "--allow-empty"],
        );
        let original = (1..=32)
            .map(|line| format!("line {line:02}\n"))
            .collect::<String>();
        write(&kernel, "alpha.txt", &original);
        for file in [
            "beta.txt",
            "profile.txt",
            "protected.txt",
            "spare.txt",
            "gamma.txt",
        ] {
            write(&kernel, file, "original\n");
        }
        write(&kernel, "beta.txt", "original\r\n");
        git(&kernel, &["add", "."]);
        git(&kernel, &["commit", "-qm", "Base"]);
        git(&kernel, &["tag", TAG]);
        let project = Project::load(&fixture.project).unwrap();
        let source = project.source(BRANCH).unwrap();
        let Repo::Git { url, .. } = &source.repo else {
            panic!("expected git source")
        };
        let cache = fixture.home.join(fetch::bare_repo_path(url));
        fs::create_dir_all(cache.parent().unwrap()).unwrap();
        git(
            &kernel,
            &[
                "clone",
                "-q",
                "--bare",
                "--no-local",
                "--depth=1",
                ".",
                cache.to_str().unwrap(),
            ],
        );
        write(&kernel, "alpha.txt", format!("alpha start\n{original}"));
        capture_patch(&kernel, "Alpha start", &fixture.vendor, ALPHA_START);
        let second = format!("alpha start\n{}", original.replace("line 25", "alpha end"));
        write(&kernel, "alpha.txt", second);
        capture_patch(&kernel, "Alpha end", &fixture.vendor, ALPHA_END);
        write(&kernel, "beta.txt", "beta\r\n");
        capture_patch(&kernel, "Beta", &fixture.vendor, BETA);
        write(&kernel, "profile.txt", "profile\n");
        capture_patch(&kernel, "Profile patch", &fixture.project, PROFILE);
        fixture.feature("alpha");
        fixture.feature("beta");
        fixture.feature("empty");
        fixture
    }

    /// Writes the files of feature `id`, which has objects (`build.toml`), so
    /// it writes `support.branches`; its patches are the files of
    /// `patches/<branch>/`.
    pub fn feature(&self, id: &str) {
        let alias = if id == "alpha" {
            "aliases = [\"old_alpha\"]\n"
        } else {
            ""
        };
        write(
            &self.vendor,
            &format!("{id}/manifest.toml"),
            format!(
                "name = \"{id}\"\n{alias}\n[license]\nspdx = \"GPL-2.0-only\"\n\n[origin]\nkind = \"original\"\n\n[support]\nbranches = [\"{BRANCH}\"]\nmodes = [\"builtin\"]\n\n[preset]\nenable = true\n"
            ),
        );
        write(&self.vendor, &format!("{id}/config.toml"), "[enable]\n");
        write(
            &self.vendor,
            &format!("{id}/README.md"),
            format!("# {id}\n\nEnable the fixture.\n"),
        );
        write(&self.vendor, &format!("{id}/build.toml"), "");
    }

    pub fn profile(&self, name: &str, features: &[&str], patch: bool) {
        let patches = if patch { vec![PROFILE] } else { Vec::new() };
        write(
            &self.project,
            &format!("profiles/{name}.toml"),
            format!(
                "name = \"{name}\"\nsource = \"{BRANCH}\"\ntag = \"{TAG}\"\nfeatures = {features:?}\npatches = {patches:?}\n"
            ),
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub fn write(dir: &Path, file: &str, contents: impl AsRef<[u8]>) {
    let file = dir.join(file);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, contents).unwrap();
}

pub fn git_command(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test Author")
        .env("GIT_AUTHOR_EMAIL", "author@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test Committer")
        .env("GIT_COMMITTER_EMAIL", "committer@example.invalid")
        .env("GIT_AUTHOR_DATE", "2024-02-01T10:00:00+02:00")
        .env("GIT_COMMITTER_DATE", "2024-02-02T09:00:00+01:00")
        .env("GIT_ALLOW_PROTOCOL", "file");
    command
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(git_bytes(git_command(dir).args(args)))
        .unwrap()
        .trim()
        .to_string()
}

pub fn git_bytes(command: &mut Command) -> Vec<u8> {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn capture_patch(kernel: &Path, title: &str, root: &Path, file: &str) {
    git(
        kernel,
        &["commit", "-qam", title, "-m", "Fixture body.", "--signoff"],
    );
    write(
        root,
        file,
        git_bytes(git_command(kernel).args(["format-patch", "-1", "--stdout", "--zero-commit"])),
    );
}
