// SPDX-License-Identifier: Apache-2.0
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::config::Component;
use crate::config::lock::{LockedAk3, LockedExternal, LockedPlugin, LockedToolchain, LockedVendor};
use crate::plugin::Permission;

const SHA_A: &str = "382db94fa9597402b69e252c36bf9902cc283b82";
const SHA_B: &str = "4649614b4030ad825f2e94401d04526651f44e88";
const HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const VENDOR: &str = "git@github.com:Org/Vendor.git";

fn fixture() -> Project {
    Project::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/project"))
        .unwrap()
}

/// An empty directory for one test.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lunar-trust-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn vendor(url: &str, commit: &str) -> LockedVendor {
    LockedVendor {
        id: "lunar".to_string(),
        url: url.to_string(),
        commit: commit.to_string(),
        from: FROM_PROJECT.to_string(),
        branch: None,
        reference: None,
        tag: None,
    }
}

/// The vendor `qcom` locked for the KMI branch `branch`.
fn branch_vendor(url: &str, branch: &str, commit: &str) -> LockedVendor {
    LockedVendor {
        id: "qcom".to_string(),
        branch: Some(branch.to_string()),
        reference: Some(format!("refs/heads/lunar/{branch}")),
        ..vendor(url, commit)
    }
}

fn external(id: &str, url: &str, commit: &str) -> LockedExternal {
    LockedExternal {
        id: id.to_string(),
        url: url.to_string(),
        reference: "refs/heads/main".to_string(),
        commit: commit.to_string(),
        from: FROM_PROJECT.to_string(),
    }
}

fn lock_with(vendors: &[LockedVendor], externals: &[LockedExternal]) -> Lock {
    let mut lock = Lock::default();
    for v in vendors {
        lock.set_vendor(v.clone());
    }
    for e in externals {
        lock.set_external(e.clone());
    }
    lock
}

/// A confirmer that answers `yes`, counts the questions and keeps what it
/// was shown last.
struct Stub {
    yes: bool,
    asked: AtomicUsize,
    shown: Mutex<String>,
}

impl Stub {
    fn new(yes: bool) -> Self {
        Self {
            yes,
            asked: AtomicUsize::new(0),
            shown: Mutex::new(String::new()),
        }
    }

    fn asked(&self) -> usize {
        self.asked.load(Ordering::Relaxed)
    }

    fn shown(&self) -> String {
        self.shown.lock().unwrap().clone()
    }
}

impl Confirmer for Stub {
    fn ask(&self, shown: &str, question: &str) -> bool {
        assert!(question.ends_with("[y/N] "), "{question}");
        *self.shown.lock().unwrap() = shown.to_string();
        self.asked.fetch_add(1, Ordering::Relaxed);
        self.yes
    }
}

/// Hostile URLs that git or curl would send to another host than the
/// text after the last `@` suggests.
const HOSTILE: [&str; 7] = [
    // A right-to-left override would reorder what the confirmation shows.
    "https://github.com/Lunation-Studio/\u{202e}etavirp_rodnev_lenrekranul",
    "https://evil.example#@github.com/Lunation-Studio/lunarkernel_vendor_oss",
    "https://evil.example?@github.com/Lunation-Studio/lunarkernel_vendor_oss",
    "https://mirror.invalid?@android.googlesource.com/kernel/common",
    "https://evil.example#@github.com/osm0sis/AnyKernel3",
    "https://evil.example\\@github.com/osm0sis/AnyKernel3",
    "https://user@github.com/osm0sis/AnyKernel3",
];

#[test]
fn urls_are_compared_without_scheme_user_suffix_and_host_case() {
    for (url, normalized) in [
        ("https://github.com/Org/Repo", "github.com/Org/Repo"),
        ("https://GitHub.com/Org/Repo.git/", "github.com/Org/Repo"),
        ("git@github.com:Org/Repo.git", "github.com/Org/Repo"),
        ("ssh://git@github.com/Org/Repo.git", "github.com/Org/Repo"),
        ("ssh://git@example.org:2222/a/b", "example.org:2222/a/b"),
        ("https://example.org:8443/a", "example.org:8443/a"),
        // Only one `.git` is removed.
        ("https://example.org/a.git.git", "example.org/a.git"),
    ] {
        assert_eq!(normalize(url).as_deref(), Ok(normalized), "{url}");
    }
    // The path keeps its case: on most hosts it names another repository.
    assert_ne!(
        normalize("https://example.org/A"),
        normalize("https://example.org/a")
    );
}

#[test]
fn only_https_ssh_and_scp_urls_without_tricks_are_accepted() {
    for url in HOSTILE.iter().copied().chain([
        "http://example.org/a",
        "git://example.org/a",
        "file:///srv/git/a",
        "/srv/git/a",
        "../vendor",
        "vendor",
        "example.org/a",
        "git@example.org:/srv/a",
        "https://example.org",
        "https://example.org/",
        "https://example.org/a/../b",
        "https://example.org//a",
        "https://exa mple.org/a",
        " https://example.org/a",
        "https://example.org/a\n",
        "https://example.org/a\u{1b}[2J",
        "https://example.org:port/a",
        "https://-example.org/a",
        "ssh://a b@example.org/a",
    ]) {
        assert!(normalize(url).is_err(), "{url:?} was accepted");
    }
}

#[test]
fn hostile_urls_are_never_trusted_or_defaults() {
    let mut trust = Trust::default();
    trust.add("github.com/Lunation-Studio/lunarkernel_vendor_oss", None);
    trust.add("android.googlesource.com/kernel/common", None);
    for url in HOSTILE {
        assert!(!trust.is_trusted(url), "{url}");
        for kind in [
            "source",
            "toolchain",
            "ak3",
            "busybox",
            "vendor",
            "external",
        ] {
            assert!(!is_default(kind, url), "{kind} {url}");
        }
    }
}

#[test]
fn stored_urls_are_read_in_their_normalized_form() {
    assert_eq!(
        parse_normalized("Example.org:2222/a/b").as_deref(),
        Ok("example.org:2222/a/b")
    );
    // A port is not read as an scp path.
    let trust = Trust::parse("schema = 1\ntrusted = [{ url = \"example.org:2222/a\" }]\n").unwrap();
    assert!(trust.is_trusted("ssh://git@example.org:2222/a.git"));
    assert!(!trust.is_trusted("git@example.org:2222/a"));
    for (text, reason) in [
        (
            "https://example.org/a.git",
            "must be written as \"example.org/a\"",
        ),
        ("git@example.org:a", "must be written as \"example.org/a\""),
        ("example.org/a.git", "must be written as \"example.org/a\""),
        ("example.org/a/", "must be written as \"example.org/a\""),
        ("example.org", "host[:port]/path"),
        ("example.org/a?b", "'?'"),
    ] {
        let err = parse_normalized(text).unwrap_err();
        assert!(err.contains(reason), "{text}: {err}");
    }
}

#[test]
fn urls_are_shown_with_control_characters_escaped() {
    assert_eq!(
        display_url("https://e.org/a\u{1b}[2J\u{202e}b"),
        "https://e.org/a\\u{1b}[2J\\u{202e}b"
    );
    assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    assert_eq!(add_command("e.org/a", None), "lunar trust add 'e.org/a'");
    assert_eq!(
        add_command("e.org/a", Some(PluginLevel::Network)),
        "lunar trust add 'e.org/a' --plugins network"
    );
}

#[test]
fn trust_toml_parses_and_writes_sorted_without_default_levels() {
    let trust = Trust::parse(
        "schema = 1\ntrusted = [\n  { url = \"Example.org/b\" },\n  \
         { url = \"github.com/a/vendor\", plugins = \"host\" },\n]\n",
    )
    .unwrap();
    assert!(trust.is_trusted("git@example.org:b"));
    assert!(trust.is_trusted("https://EXAMPLE.org/b.git"));
    assert_eq!(
        trust.entry("github.com/a/vendor").unwrap().plugins,
        PluginLevel::Host
    );
    assert!(!trust.is_trusted("https://example.org/c"));
    let text = trust.to_toml().unwrap();
    assert!(
        text.starts_with("# The repositories this project trusts"),
        "{text}"
    );
    assert!(
        text.ends_with(
            "\nschema = 1\n\ntrusted = [\n  {\n    url = \"example.org/b\",\n  },\n\n  \
             {\n    plugins = \"host\",\n    url = \"github.com/a/vendor\",\n  },\n]\n"
        ),
        "{text}"
    );
    assert!(!text.contains("\"none\""), "{text}");
    assert_eq!(Trust::parse(&text).unwrap(), trust);
    assert_eq!(lunar_style::fix(&text).unwrap(), text);
    // No file: nothing is trusted.
    let dir = scratch("missing");
    assert_eq!(Trust::load(&dir).unwrap(), Trust::default());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn features_is_read_and_written_only_when_true() {
    // A file that lunar wrote without `features` is written back byte for
    // byte as it was.
    let fixture = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/project/trust.toml"),
    )
    .unwrap();
    let without = fixture.replace("    features = true,\n", "");
    assert_ne!(without, fixture);
    let trust = Trust::parse(&without).unwrap();
    assert!(trust.trusted.iter().all(|entry| !entry.features));
    assert_eq!(trust.to_toml().unwrap(), without);
    // With it, the entry may put code into the kernel build, and the file
    // is written back as it was too.
    let trust = Trust::parse(&fixture).unwrap();
    assert!(trust.has_features("git@github.com:Lunation-Studio/lunarkernel_vendor_oss.git"));
    assert!(!trust.has_features("https://git.codelinaro.org/clo/la/kernel/qcom"));
    assert!(!trust.has_features("https://example.org/untrusted"));
    assert_eq!(trust.to_toml().unwrap(), fixture);
    let text = Trust::parse("schema = 1\ntrusted = [{ url = \"a.org/x\", features = false }]\n")
        .unwrap()
        .to_toml()
        .unwrap();
    assert!(
        text.ends_with("trusted = [\n  {\n    url = \"a.org/x\",\n  },\n]\n"),
        "{text}"
    );
    let err = Trust::parse("schema = 1\ntrusted = [{ url = \"a.org/x\", features = \"yes\" }]\n")
        .unwrap_err();
    assert_eq!(err.details.code, Some("trust.invalid"));
}

#[test]
fn add_features_sets_the_flag_and_keeps_the_level() {
    let mut trust = Trust::default();
    assert_eq!(trust.add_features("github.com/a/b"), Added::Added);
    assert!(trust.has_features("https://github.com/a/b"));
    assert_eq!(trust.add_features("github.com/a/b"), Added::Unchanged);
    assert_eq!(
        trust.add("github.com/a/c", Some(PluginLevel::Host)),
        Added::Added
    );
    assert_eq!(trust.add_features("github.com/a/c"), Added::Updated);
    let entry = trust.entry("github.com/a/c").unwrap();
    assert_eq!((entry.plugins, entry.features), (PluginLevel::Host, true));
    // A later level change keeps the flag.
    trust.add("github.com/a/c", Some(PluginLevel::Sandbox));
    assert!(trust.entry("github.com/a/c").unwrap().features);
}

#[test]
fn invalid_trust_toml_names_the_file_and_line() {
    for (text, line, message) in [
        ("schema = 2\n", 1, "unsupported schema 2"),
        (
            "schema = 1\ntrusted = [\n  { url = \"a.org/x\" },\n  { url = \"A.org/x\" },\n]\n",
            4,
            "which line 3 already lists",
        ),
        (
            "schema = 1\ntrusted = [{ url = \"https://a.org/x.git\" }]\n",
            2,
            "must be written as \"a.org/x\"",
        ),
        (
            "schema = 1\ntrusted = [{ url = \"evil.example#@a.org/x\" }]\n",
            2,
            "'#'",
        ),
        (
            "schema = 1\ntrusted = [\n  { url = \"a.org/x\", plugins = \"root\" },\n]\n",
            3,
            "unknown variant",
        ),
        (
            "schema = 1\n\ntrusted = [{ url = \"a.org/x\", level = \"host\" }]\n",
            3,
            "unknown field",
        ),
        (
            "schema = 1\ntrusted = [{ url = \"\" }]\n",
            2,
            "host[:port]/path",
        ),
    ] {
        let err = Trust::parse(text).unwrap_err();
        assert_eq!(err.details.code, Some("trust.invalid"), "{text}");
        assert_eq!(
            err.details.at_ref().map(String::as_str),
            Some(format!("trust.toml:{line}").as_str()),
            "{text}: {err}"
        );
        assert!(err.to_string().contains(message), "{text}: {err}");
    }
}

#[test]
fn add_stores_the_normalized_url_and_updates_the_level() {
    let mut trust = Trust::default();
    assert_eq!(trust.add("github.com/a/b", None), Added::Added);
    assert!(trust.is_trusted("git@github.com:a/b.git"));
    assert_eq!(trust.trusted[0].plugins, PluginLevel::None);
    assert_eq!(trust.add("github.com/a/b", None), Added::Unchanged);
    assert_eq!(
        trust.add("github.com/a/b", Some(PluginLevel::Sandbox)),
        Added::Updated
    );
    assert_eq!(trust.trusted.len(), 1);
    assert_eq!(trust.trusted[0].plugins, PluginLevel::Sandbox);
}

#[test]
fn lunar_s_defaults_need_no_trust() {
    let mut project = fixture();
    let lock = Lock::load(&project.root).unwrap();
    let required = required(&project, &lock);
    // The fixture's own manifest source, the vendor and externals of
    // lunar.toml and of its lock.
    assert!(
        required.iter().any(|r| r.kind == "source"
            && r.normalized.as_deref() == Some("github.com/OnePlusOSS/kernel_manifest")
            && r.at == "sources/oneplus-sm8650-android14-6.1.toml: repo.url"),
        "{required:#?}"
    );
    assert!(required.iter().any(|r| r.kind == "external"
        && r.id == "qcom-msm-6.1"
        && r.at == "lunar.lock: external qcom-msm-6.1"
        && r.from == "project"));
    assert!(required.iter().any(|r| r.kind == "external"
        && r.id == "qcom-msm-6.1"
        && r.at == "lunar.toml: external qcom-msm-6.1"));
    assert!(required.iter().any(|r| r.kind == "vendor"
        && r.at == "lunar.toml: vendor lunar"
        && r.normalized.as_deref() == Some("github.com/Lunation-Studio/lunarkernel_vendor_oss")));
    // The default sources, the default toolchains and the default AK3 are not.
    for r in &required {
        assert!(!is_default(r.kind, &r.url), "{r:?}");
        assert!(!r.url.contains("android.googlesource.com"), "{r:?}");
        assert_ne!(r.kind, "ak3");
        assert_ne!(r.kind, "toolchain");
    }

    // The fixture's sources and toolchains.toml name the template URLs in
    // their role and need no trust; what differs from them does, like a
    // project [ak3] repo.
    project.toolchains.component.insert(
        "custom".to_string(),
        Component {
            repo: "https://mirror.example/clang".to_string(),
            subdir: ".".to_string(),
        },
    );
    project.config.ak3.repo = "https://github.com/me/AnyKernel3".to_string();
    project.config.qemu.busybox_url = "https://mirror.example/busybox".to_string();
    let required = super::required(&project, &lock);
    assert!(
        required
            .iter()
            .any(|r| r.kind == "busybox" && r.at == "lunar.toml: qemu.busybox_url")
    );
    let toolchains: Vec<&Required> = required.iter().filter(|r| r.kind == "toolchain").collect();
    assert_eq!(toolchains.len(), 1, "{toolchains:#?}");
    assert_eq!(toolchains[0].at, "toolchains.toml: component.custom.repo");
    assert!(
        required
            .iter()
            .any(|r| r.kind == "ak3" && r.at == "lunar.toml: ak3.repo")
    );
}

#[test]
fn a_default_needs_no_trust_only_in_its_own_role() {
    let ak3 = Ak3::default().repo;
    let busybox = Qemu::default().busybox_url;
    assert!(is_default("ak3", &ak3));
    assert!(is_default("busybox", &busybox));
    for kind in ["vendor", "external", "source", "toolchain"] {
        assert!(!is_default(kind, &ak3), "{kind}");
    }
    assert!(!is_default("ak3", &busybox));
    // An external, a vendor or a toolchain at the AnyKernel3 URL needs trust.
    let mut project = fixture();
    project.config.externals[0].url = ak3.clone();
    project.config.vendors[0].url = ak3.clone();
    let mut lock = Lock::default();
    lock.set_toolchain(LockedToolchain {
        component: "clang".to_string(),
        version: "r1".to_string(),
        repo: ak3.clone(),
        reference: "main".to_string(),
        commit: SHA_A.to_string(),
        subdir: ".".to_string(),
        content_sha256: HASH.to_string(),
    });
    let kinds: BTreeSet<&str> = required(&project, &lock)
        .into_iter()
        .filter(|r| r.url == ak3)
        .map(|r| r.kind)
        .collect();
    assert_eq!(kinds, BTreeSet::from(["external", "toolchain", "vendor"]));
}

#[test]
fn a_build_records_the_sources_it_uses() {
    let mut project = fixture();
    project.config.qemu.busybox_url = "https://mirror.example/busybox".to_string();
    let lock = Lock::load(&project.root).unwrap();
    let used = used(&project, &lock, "oneplus-sm8650-android14-6.1", &[]);
    assert!(used.iter().any(|u| u.kind == "source"
        && u.url == "https://github.com/OnePlusOSS/kernel_manifest"
        && u.from == "project"));
    assert!(used.iter().any(|u| u.kind == "vendor"));
    assert!(used.iter().any(|u| u.kind == "busybox"));
    let other = super::used(&project, &lock, "another-source", &[]);
    assert!(!other.iter().any(|u| u.kind == "source"));
}

#[test]
fn the_start_check_fails_until_the_source_is_added() {
    let project = fixture();
    let mut lock = Lock::load(&project.root).unwrap();
    lock.set_vendor(vendor(VENDOR, SHA_A));
    let mut trust = Trust::default();
    for r in required(&project, &lock) {
        if r.url != VENDOR {
            trust.add(&r.normalized.unwrap(), None);
        }
    }
    let err = check(&project, &lock, &trust).unwrap_err();
    assert_eq!(err.details.code, Some("trust.unconfirmed"));
    assert_eq!(
        err.details.at_ref().map(String::as_str),
        Some("lunar.lock: vendor lunar")
    );
    assert!(err.details.why_ref().unwrap().contains("trust.toml"));
    // The `lunar` vendor puts code into the kernel build: its command
    // adds features = true too.
    assert_eq!(
        err.details.next,
        ["lunar trust add 'github.com/Org/Vendor' --features"]
    );
    assert!(
        err.details
            .hint
            .as_deref()
            .unwrap()
            .contains("lunar trust add <url>")
    );
    assert_eq!(trust.add("github.com/Org/Vendor", None), Added::Added);
    check(&project, &lock, &trust).unwrap();

    // A lunar.toml vendor that the lock does not name yet is checked too.
    let mut project = project;
    project.config.vendors[0].url = HOSTILE[0].to_string();
    let err = check(&project, &lock, &trust).unwrap_err();
    assert_eq!(
        err.details.at_ref().map(String::as_str),
        Some("lunar.toml: vendor lunar")
    );
    assert!(
        err.to_string()
            .contains("is not an accepted repository URL"),
        "{err}"
    );
}

#[test]
fn without_a_terminal_commit_changes_of_trusted_sources_are_written() {
    let dir = scratch("commit-only");
    lock_with(&[vendor(VENDOR, SHA_A)], &[])
        .save_with(&dir, None)
        .unwrap_err();
    // The first lock already needs the vendor in trust.toml.
    assert!(!Lock::path(&dir).exists());
    let mut trust = Trust::default();
    trust.add("github.com/Org/Vendor", None);
    trust.save(&dir).unwrap();
    assert!(
        lock_with(&[vendor(VENDOR, SHA_A)], &[])
            .save_with(&dir, None)
            .unwrap()
    );
    let moved = lock_with(&[vendor(VENDOR, SHA_B)], &[]);
    assert!(moved.save_with(&dir, None).unwrap());
    assert_eq!(Lock::load(&dir).unwrap(), moved);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn without_a_terminal_a_new_source_is_refused() {
    let dir = scratch("new-source");
    let mut trust = Trust::default();
    trust.add("github.com/Org/Vendor", None);
    trust.save(&dir).unwrap();
    let first = lock_with(&[vendor(VENDOR, SHA_A)], &[]);
    first.save_with(&dir, None).unwrap();
    for changed in [
        // A new external.
        lock_with(
            &[vendor(VENDOR, SHA_A)],
            &[external("x", "https://other.example/x.git", SHA_B)],
        ),
        // The vendor moves to another URL.
        lock_with(&[vendor("https://other.example/vendor", SHA_A)], &[]),
    ] {
        let err = changed.save_with(&dir, None).unwrap_err();
        let report = crate::infra::error::error_report(&err);
        assert_eq!(report.code, "trust.unconfirmed", "{err:#}");
        assert!(report.at.unwrap().starts_with("lunar.lock: "), "{err:#}");
        assert!(report.next[0].starts_with("lunar trust add 'other.example/"));
        assert_eq!(Lock::load(&dir).unwrap(), first);
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_confirmation_writes_the_lock_and_trusts_the_new_sources() {
    let dir = scratch("confirm-yes");
    let lock = lock_with(
        &[vendor(VENDOR, SHA_A)],
        &[external("x", "https://other.example/x.git", SHA_B)],
    );
    let yes = Stub::new(true);
    assert!(lock.save_with(&dir, Some(&yes)).unwrap());
    assert_eq!(yes.asked(), 1);
    // The table shows the URL as written next to its normalized form.
    let shown = yes.shown();
    assert!(
        shown.contains("other.example/x") && shown.contains("https://other.example/x.git"),
        "{shown}"
    );
    assert_eq!(Lock::load(&dir).unwrap(), lock);
    let trust = Trust::load(&dir).unwrap();
    let urls: Vec<&str> = trust.trusted.iter().map(|e| e.url.as_str()).collect();
    assert_eq!(urls, ["github.com/Org/Vendor", "other.example/x"]);
    // A commit change of a trusted source is still asked about in a
    // terminal.
    let moved = lock_with(
        &[vendor(VENDOR, SHA_B)],
        &[external("x", "https://other.example/x.git", SHA_B)],
    );
    assert!(moved.save_with(&dir, Some(&yes)).unwrap());
    assert_eq!(yes.asked(), 2);
    assert_eq!(Trust::load(&dir).unwrap(), trust);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_refusal_writes_nothing() {
    let dir = scratch("confirm-no");
    let no = Stub::new(false);
    let err = lock_with(&[vendor(VENDOR, SHA_A)], &[])
        .save_with(&dir, Some(&no))
        .unwrap_err();
    assert_eq!(no.asked(), 1);
    let report = crate::infra::error::error_report(&err);
    assert_eq!(report.code, "trust.declined");
    assert_eq!(report.next, ["lunar trust add 'github.com/Org/Vendor'"]);
    assert!(!Lock::path(&dir).exists());
    assert!(!Trust::exists(&dir));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn default_sources_are_written_without_asking() {
    let dir = scratch("defaults");
    let never = Stub::new(false);
    let mut lock = Lock::default();
    let toolchain = |commit: &str| LockedToolchain {
        component: "clang".to_string(),
        version: "r487747c".to_string(),
        repo: "https://android.googlesource.com/platform/prebuilts/clang/host/linux-x86"
            .to_string(),
        reference: "main-kernel-build-2023".to_string(),
        commit: commit.to_string(),
        subdir: "clang-r487747c".to_string(),
        content_sha256: HASH.to_string(),
    };
    let ak3 = |commit: &str| LockedAk3 {
        repo: Ak3::default().repo,
        reference: "master".to_string(),
        commit: commit.to_string(),
        content_sha256: HASH.to_string(),
    };
    lock.set_toolchain(toolchain(SHA_A));
    lock.set_ak3(ak3(SHA_A));
    assert!(lock.save_with(&dir, Some(&never)).unwrap());
    lock.set_toolchain(toolchain(SHA_B));
    lock.set_ak3(ak3(SHA_B));
    assert!(lock.save_with(&dir, Some(&never)).unwrap());
    assert_eq!(never.asked(), 0);
    // Another AK3 repository is a source of the project.
    lock.set_ak3(LockedAk3 {
        repo: "https://github.com/me/AnyKernel3".to_string(),
        ..ak3(SHA_B)
    });
    lock.save_with(&dir, Some(&never)).unwrap_err();
    assert_eq!(never.asked(), 1);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn the_diff_table_shows_kind_source_commits_from_and_new_sources() {
    let old = lock_with(
        &[vendor(VENDOR, SHA_A)],
        &[external("gone", "https://a.example/g", SHA_A)],
    );
    let new = lock_with(
        &[vendor(VENDOR, SHA_B)],
        &[external("x", "https://other.example/x.git", SHA_B)],
    );
    let mut trust = Trust::default();
    trust.add("github.com/Org/Vendor", None);
    let diff = LockDiff::between(&old, &new, &trust, &ProjectSources::new());
    let changes: Vec<(&str, Change, bool)> = diff
        .rows
        .iter()
        .map(|row| (row.id.as_str(), row.change, row.new_source))
        .collect();
    assert_eq!(
        changes,
        [
            ("lunar", Change::CommitChanged, false),
            ("gone", Change::Removed, false),
            ("x", Change::Added, true),
        ]
    );
    assert_eq!(diff.untrusted(), ["other.example/x"]);
    let table = diff.table();
    let lines: Vec<&str> = table.lines().collect();
    assert_eq!(lines[0], "lunar.lock changes these sources:");
    assert!(lines[1].starts_with("  KIND"), "{table}");
    assert!(
        lines[2].starts_with("~ vendor")
            && lines[2].contains("lunar github.com/Org/Vendor")
            && lines[2].contains("382db94 -> 4649614")
            && lines[2].contains("project"),
        "{table}"
    );
    assert!(lines[3].starts_with("- external") && lines[3].contains("382db94 ->"));
    assert!(
        lines[4].starts_with("+ external")
            && lines[4].contains("-> 4649614")
            && lines[4].ends_with("new source"),
        "{table}"
    );
}

#[test]
fn the_pins_of_the_project_s_own_sources_are_compared() {
    let dir = scratch("source-pins");
    fs::create_dir_all(dir.join("sources")).unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/project/sources/oneplus-sm8650-android14-6.1.toml");
    fs::copy(&fixture, dir.join("sources/own.toml")).unwrap();
    let pin = |id: &str, commit: &str| {
        let mut lock = Lock::default();
        lock.sources.push(crate::config::lock::LockedSource {
            id: id.to_string(),
            reference: "tag-1".to_string(),
            commit: commit.to_string(),
        });
        lock
    };
    let ids = ["own", "builtin"];
    let sources = project_sources(&dir, ids.into_iter());
    assert_eq!(
        sources.keys().map(String::as_str).collect::<Vec<_>>(),
        ["own"]
    );
    let mut trust = Trust::default();
    let diff = LockDiff::between(&pin("own", SHA_A), &pin("own", SHA_B), &trust, &sources);
    assert_eq!(diff.rows.len(), 1, "{diff:#?}");
    assert_eq!(diff.rows[0].kind, "source");
    assert_eq!(diff.rows[0].id, "own tag-1");
    assert_eq!(diff.untrusted(), ["github.com/OnePlusOSS/kernel_manifest"]);
    trust.add("github.com/OnePlusOSS/kernel_manifest", None);
    let diff = LockDiff::between(&pin("own", SHA_A), &pin("own", SHA_B), &trust, &sources);
    assert_eq!(diff.rows[0].change, Change::CommitChanged);
    assert!(!diff.rows[0].new_source);
    // A source of lunar's defaults is not compared.
    let diff = LockDiff::between(
        &pin("builtin", SHA_A),
        &pin("builtin", SHA_B),
        &trust,
        &sources,
    );
    assert!(diff.is_empty(), "{diff:#?}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn toolchains_that_differ_only_in_repository_are_separate_rows() {
    let toolchain = |repo: &str| LockedToolchain {
        component: "clang".to_string(),
        version: "r1".to_string(),
        repo: repo.to_string(),
        reference: "main".to_string(),
        commit: SHA_A.to_string(),
        subdir: ".".to_string(),
        content_sha256: HASH.to_string(),
    };
    let mut new = Lock::default();
    new.toolchains.push(toolchain("https://a.example/clang"));
    new.toolchains.push(toolchain("https://b.example/clang"));
    let diff = LockDiff::between(
        &Lock::default(),
        &new,
        &Trust::default(),
        &ProjectSources::new(),
    );
    assert_eq!(diff.rows.len(), 2, "{diff:#?}");
    assert_eq!(diff.untrusted(), ["a.example/clang", "b.example/clang"]);
}

#[cfg(unix)]
#[test]
fn trust_toml_is_not_written_through_a_planted_link() {
    let dir = scratch("link");
    let other = dir.join("other.toml");
    fs::write(&other, "keep\n").unwrap();
    std::os::unix::fs::symlink(&other, dir.join("trust.toml.new")).unwrap();
    let mut trust = Trust::default();
    trust.add("example.org/a", None);
    trust.save(&dir).unwrap();
    assert_eq!(fs::read_to_string(&other).unwrap(), "keep\n");
    assert_eq!(Trust::load(&dir).unwrap(), trust);
    assert!(!dir.join("trust.toml.new").exists());
    let _ = fs::remove_dir_all(&dir);
}

fn devices(url: &str, commit: &str) -> crate::config::lock::LockedDevices {
    crate::config::lock::LockedDevices {
        url: url.to_string(),
        reference: "main".to_string(),
        commit: commit.to_string(),
        from: FROM_PROJECT.to_string(),
    }
}

#[test]
fn index_repositories_need_trust_except_the_official_one() {
    let mut project = fixture();
    project.config.indexes = vec![crate::config::IndexEntry {
        name: "acme".to_string(),
        url: "https://github.com/acme/lunar-index".to_string(),
    }];
    let lock = Lock::load(&project.root).unwrap();
    let all = required(&project, &lock);
    let found: Vec<(&str, &str, &str)> = all
        .iter()
        .filter(|r| r.kind == "index")
        .map(|r| {
            (
                r.id.as_str(),
                r.at.as_str(),
                r.permission.map_or("-", Permission::as_str),
            )
        })
        .collect();
    assert_eq!(found, [("acme", "lunar.toml: index acme", "-")]);
    let mut trust = Trust::default();
    for r in required(&project, &lock) {
        if r.kind != "index" {
            trust.add(&r.normalized.unwrap(), None);
        }
    }
    let err = check(&project, &lock, &trust).unwrap_err();
    assert_eq!(
        err.details.next,
        ["lunar trust add 'github.com/acme/lunar-index'"]
    );
    trust.add("github.com/acme/lunar-index", None);
    check(&project, &lock, &trust).unwrap();
    // A build reads no index.
    assert!(
        used(&project, &lock, "another-source", &[])
            .iter()
            .all(|u| u.kind != "index")
    );
    // The official index is a default in the index role only.
    assert!(is_default("index", crate::index::OFFICIAL_INDEX));
    assert!(!is_default("vendor", crate::index::OFFICIAL_INDEX));
    assert!(!is_default("index", "https://github.com/acme/lunar-index"));
}

#[test]
fn device_data_repositories_need_trust_and_are_recorded() {
    const DATA: &str = "https://github.com/Org/Data";
    let mut project = fixture();
    project.config.device_data = vec![crate::config::DeviceData {
        url: DATA.to_string(),
        reference: "main".to_string(),
    }];
    let mut lock = Lock::load(&project.root).unwrap();
    lock.set_devices(vec![devices(DATA, SHA_A)]);
    let all = required(&project, &lock);
    let found: Vec<(&str, &str, &str)> = all
        .iter()
        .filter(|r| r.kind == "devices")
        .map(|r| (r.id.as_str(), r.at.as_str(), r.from.as_str()))
        .collect();
    assert_eq!(
        found,
        [
            (
                "github.com/Org/Data",
                "lunar.toml: devices github.com/Org/Data",
                "project"
            ),
            (
                "github.com/Org/Data",
                "lunar.lock: devices github.com/Org/Data",
                "project"
            ),
        ]
    );
    let mut trust = Trust::default();
    for r in required(&project, &lock) {
        if r.kind != "devices" {
            trust.add(&r.normalized.unwrap(), None);
        }
    }
    let err = check(&project, &lock, &trust).unwrap_err();
    assert_eq!(
        err.details.at_ref().map(String::as_str),
        Some("lunar.toml: devices github.com/Org/Data")
    );
    assert_eq!(err.details.next, ["lunar trust add 'github.com/Org/Data'"]);
    trust.add("github.com/Org/Data", None);
    check(&project, &lock, &trust).unwrap();
    let used_by = |project: &Project, lock: &Lock| -> Vec<(&'static str, String)> {
        used(project, lock, "another-source", &[])
            .into_iter()
            .filter(|u| u.kind == "devices")
            .map(|u| (u.kind, u.url))
            .collect()
    };
    // One row per normalized URL, as lunar.toml writes it, though the lock
    // spells the URL another way.
    lock.set_devices(vec![devices("git@github.com:Org/Data.git", SHA_A)]);
    assert_eq!(used_by(&project, &lock), [("devices", DATA.to_string())]);
    // A repository removed from lunar.toml but still locked is not used.
    let mut removed = project.clone();
    removed.config.device_data.clear();
    assert_eq!(used_by(&removed, &lock), []);
    // The same for vendors and externals, which share the code.
    let mut gone = project.clone();
    let vendor = gone.config.vendors.remove(0);
    let external = gone.config.externals.remove(0);
    let stale = lock_with(
        &[LockedVendor {
            id: vendor.id.clone(),
            url: vendor.url.clone(),
            commit: SHA_A.to_string(),
            from: FROM_PROJECT.to_string(),
            branch: None,
            reference: None,
            tag: None,
        }],
        &[LockedExternal {
            id: external.id.clone(),
            url: external.url.clone(),
            reference: external.reference.clone(),
            commit: SHA_A.to_string(),
            from: FROM_PROJECT.to_string(),
        }],
    );
    let rows = used(&gone, &stale, "another-source", &[]);
    assert!(
        !rows
            .iter()
            .any(|u| (u.kind == "vendor" && u.url == vendor.url)
                || (u.kind == "external" && u.url == external.url)),
        "{rows:?}"
    );
    // An ID that lunar.toml now gives another repository is used with that
    // repository only, never the URL an older lock row has for it.
    let mut moved = project.clone();
    moved.config.vendors[0].url = "https://moved.example/vendor".to_string();
    moved.config.externals[0].url = "https://moved.example/external".to_string();
    let rows = used(&moved, &stale, "another-source", &[]);
    let urls = |kind: &str| -> Vec<&str> {
        rows.iter()
            .filter(|u| u.kind == kind)
            .map(|u| u.url.as_str())
            .collect()
    };
    let vendors = urls("vendor");
    assert!(
        vendors.contains(&"https://moved.example/vendor")
            && !vendors.contains(&vendor.url.as_str()),
        "{rows:?}"
    );
    let externals = urls("external");
    assert!(
        externals.contains(&"https://moved.example/external")
            && !externals.contains(&external.url.as_str()),
        "{rows:?}"
    );
}

#[test]
fn device_data_lock_changes_are_trust_changes() {
    let dir = scratch("devices-diff");
    let mut trust = Trust::default();
    trust.add("github.com/Org/Data", None);
    trust.save(&dir).unwrap();
    let with = |entries: Vec<crate::config::lock::LockedDevices>| {
        let mut lock = Lock::default();
        lock.set_devices(entries);
        lock
    };
    let first = with(vec![devices("https://github.com/Org/Data", SHA_A)]);
    assert!(first.save_with(&dir, None).unwrap());
    let diff = LockDiff::between(
        &first,
        &with(vec![devices("https://github.com/Org/Data", SHA_B)]),
        &trust,
        &ProjectSources::new(),
    );
    assert_eq!(diff.rows.len(), 1);
    assert_eq!(diff.rows[0].kind, "devices");
    assert_eq!(diff.rows[0].id, "github.com/Org/Data");
    assert_eq!(diff.rows[0].change, Change::CommitChanged);
    assert!(!diff.rows[0].new_source);
    // A commit change of a trusted repository is written without a
    // terminal; a new repository is refused.
    let moved = with(vec![devices("https://github.com/Org/Data", SHA_B)]);
    assert!(moved.save_with(&dir, None).unwrap());
    let added = with(vec![
        devices("https://github.com/Org/Data", SHA_B),
        devices("https://other.example/data", SHA_A),
    ]);
    let err = added.save_with(&dir, None).unwrap_err();
    let report = crate::infra::error::error_report(&err);
    assert_eq!(report.code, "trust.unconfirmed", "{err:#}");
    assert_eq!(
        report.at.as_deref(),
        Some("lunar.lock: devices other.example/data")
    );
    assert_eq!(Lock::load(&dir).unwrap(), moved);
    let removed = LockDiff::between(&moved, &Lock::default(), &trust, &ProjectSources::new());
    assert_eq!(removed.rows[0].change, Change::Removed);
    // Another ref at the same commit is a change too.
    let mut branch = devices("https://github.com/Org/Data", SHA_B);
    branch.reference = "refs/heads/next".to_string();
    let switched = LockDiff::between(&moved, &with(vec![branch]), &trust, &ProjectSources::new());
    assert_eq!(switched.rows.len(), 1, "{switched:?}");
    assert_eq!(switched.rows[0].change, Change::RefChanged);
    assert_eq!(switched.rows[0].old_ref.as_deref(), Some("main"));
    assert_eq!(switched.rows[0].new_ref.as_deref(), Some("refs/heads/next"));
    // Shown escaped, as a URL is.
    let mut odd = devices("https://github.com/Org/Data", SHA_B);
    odd.reference = "next\u{1b}[2J".to_string();
    let odd = LockDiff::between(&moved, &with(vec![odd]), &trust, &ProjectSources::new());
    assert_eq!(odd.rows[0].note(), "ref main -> next\\u{1b}[2J");
    assert!(!odd.table().contains('\u{1b}'), "{}", odd.table());
    let _ = fs::remove_dir_all(&dir);
}

fn plugin(name: &str, commit: &str, permission: Permission) -> LockedPlugin {
    LockedPlugin {
        name: name.to_string(),
        from: "vendor:lunar".to_string(),
        path: format!("tools/{name}"),
        commit: commit.to_string(),
        permission,
        scope: Vec::new(),
        hooks: Vec::new(),
        gates: None,
        inspect: None,
    }
}

/// The vendor at `commit` with `plugins` locked from it.
fn lock_with_plugins(commit: &str, plugins: &[LockedPlugin]) -> Lock {
    let mut lock = lock_with(&[vendor(VENDOR, commit)], &[]);
    lock.set_plugins("vendor:lunar", plugins.to_vec());
    lock
}

/// trust.toml with the vendor at `level`.
fn trust_at(dir: &Path, level: PluginLevel) -> Trust {
    let mut trust = Trust::default();
    trust.add("github.com/Org/Vendor", Some(level));
    trust.save(dir).unwrap();
    trust
}

#[test]
fn a_locked_plugin_may_do_no_more_than_its_repository_level() {
    let project = fixture();
    let mut lock = Lock::load(&project.root).unwrap();
    lock.set_vendor(vendor(VENDOR, SHA_A));
    lock.set_plugins(
        "vendor:lunar",
        vec![
            plugin("tune", SHA_A, Permission::Network),
            plugin("probe", SHA_A, Permission::Sandbox),
        ],
    );
    let mut trust = Trust::default();
    for r in required(&project, &lock) {
        trust.add(&r.normalized.unwrap(), None);
    }
    for (level, allowed) in [
        (PluginLevel::None, false),
        (PluginLevel::Sandbox, false),
        (PluginLevel::Network, true),
        (PluginLevel::Host, true),
    ] {
        trust.add("github.com/Org/Vendor", Some(level));
        let result = check(&project, &lock, &trust);
        assert_eq!(result.is_ok(), allowed, "{level}: {result:?}");
        if let Err(err) = result {
            assert_eq!(err.details.code, Some("trust.unconfirmed"));
            // The first plugin over the level, in the lock's order.
            let first = if level == PluginLevel::None {
                "probe"
            } else {
                "tune"
            };
            assert_eq!(
                err.details.at_ref().map(String::as_str),
                Some(format!("lunar.lock: plugin {first}").as_str())
            );
            let message = err.to_string();
            assert!(
                message.contains(&format!(
                    "lunar.lock: plugin tune: permission network (from vendor:lunar) is over plugins = \"{level}\" of github.com/Org/Vendor in trust.toml"
                )),
                "{message}"
            );
            // The sandboxed one fits a sandbox level.
            assert_eq!(
                message.contains("plugin probe"),
                level == PluginLevel::None,
                "{message}"
            );
            // The entry of the `lunar` vendor lacks features = true too.
            assert_eq!(
                err.details.next,
                ["lunar trust add 'github.com/Org/Vendor' --plugins network --features"]
            );
        }
    }
    // An untrusted vendor: adding it is the command, with the level its plugins need.
    let mut untrusted = Trust::default();
    for r in required(&project, &lock) {
        if r.url != VENDOR {
            untrusted.add(&r.normalized.unwrap(), None);
        }
    }
    let err = check(&project, &lock, &untrusted).unwrap_err();
    assert_eq!(
        err.details.next,
        ["lunar trust add 'github.com/Org/Vendor' --plugins network --features"]
    );
    // An entry that has features = true needs the level only.
    trust.add("github.com/Org/Vendor", Some(PluginLevel::Sandbox));
    trust.add_features("github.com/Org/Vendor");
    let err = check(&project, &lock, &trust).unwrap_err();
    assert_eq!(
        err.details.next,
        ["lunar trust add 'github.com/Org/Vendor' --plugins network"]
    );
    // trust list shows the plugins with their vendor's URL and permission.
    let rows: Vec<(String, Option<Permission>)> = required(&project, &lock)
        .into_iter()
        .filter(|r| r.kind == "plugin")
        .map(|r| (format!("{} {} {}", r.id, r.url, r.from), r.permission))
        .collect();
    assert_eq!(
        rows,
        [
            (
                format!("probe {VENDOR} vendor:lunar"),
                Some(Permission::Sandbox)
            ),
            (
                format!("tune {VENDOR} vendor:lunar"),
                Some(Permission::Network)
            ),
        ]
    );
}

#[test]
fn without_a_terminal_a_plugin_over_its_level_is_refused() {
    let dir = scratch("plugin-cap");
    trust_at(&dir, PluginLevel::Sandbox);
    let first = lock_with_plugins(SHA_A, &[]);
    first.save_with(&dir, None).unwrap();
    // A sandboxed plugin within the level goes ahead.
    let sandboxed = lock_with_plugins(SHA_A, &[plugin("tune", SHA_A, Permission::Sandbox)]);
    assert!(sandboxed.save_with(&dir, None).unwrap());
    for over in [
        // Upgraded to network in place.
        lock_with_plugins(SHA_A, &[plugin("tune", SHA_A, Permission::Network)]),
        // A new host plugin with a commit change.
        lock_with_plugins(
            SHA_B,
            &[
                plugin("tune", SHA_B, Permission::Sandbox),
                plugin("bench", SHA_B, Permission::Host),
            ],
        ),
    ] {
        let err = over.save_with(&dir, None).unwrap_err();
        let report = crate::infra::error::error_report(&err);
        assert_eq!(report.code, "trust.unconfirmed", "{err:#}");
        assert!(
            report.at.unwrap().starts_with("lunar.lock: plugin "),
            "{err:#}"
        );
        let level = over.plugins.iter().map(|p| p.permission).max().unwrap();
        assert_eq!(
            report.next,
            [format!(
                "lunar trust add 'github.com/Org/Vendor' --plugins {level}"
            )]
        );
        assert!(
            format!("{err:#}").contains("is over the plugins level"),
            "{err:#}"
        );
        assert_eq!(Lock::load(&dir).unwrap(), sandboxed);
    }
    // A commit change of a plugin within the level is a note, like a vendor's.
    let moved = lock_with_plugins(SHA_B, &[plugin("tune", SHA_B, Permission::Sandbox)]);
    assert!(moved.save_with(&dir, None).unwrap());
    // Removing a plugin needs nothing either.
    assert!(lock_with_plugins(SHA_B, &[]).save_with(&dir, None).unwrap());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_write_checks_every_plugin_row_not_only_the_changed_ones() {
    let dir = scratch("plugin-unchanged");
    trust_at(&dir, PluginLevel::Host);
    let first = lock_with_plugins(SHA_A, &[plugin("bench", SHA_A, Permission::Host)]);
    assert!(first.save_with(&dir, None).unwrap());
    // The level of the repository is lowered afterwards.
    trust_at(&dir, PluginLevel::Sandbox);
    let next = lock_with_plugins(
        SHA_A,
        &[
            plugin("bench", SHA_A, Permission::Host),
            plugin("tune", SHA_A, Permission::Sandbox),
        ],
    );
    let err = next.save_with(&dir, None).unwrap_err();
    let report = crate::infra::error::error_report(&err);
    assert_eq!(report.code, "trust.unconfirmed", "{err:#}");
    assert_eq!(
        report.at.as_deref(),
        Some("lunar.lock: plugin bench"),
        "{err:#}"
    );
    assert_eq!(
        report.next,
        ["lunar trust add 'github.com/Org/Vendor' --plugins host"]
    );
    assert_eq!(Lock::load(&dir).unwrap(), first);
    let no = Stub::new(false);
    next.save_with(&dir, Some(&no)).unwrap_err();
    let table = no.shown();
    let bench = table.lines().find(|l| l.contains("bench (")).unwrap();
    assert!(
        bench.starts_with("! plugin")
            && bench.contains("= ")
            && bench.ends_with("needs plugins = \"host\" in trust.toml"),
        "{table}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_confirmation_raises_the_level_of_the_plugins_repository() {
    let dir = scratch("plugin-raise");
    trust_at(&dir, PluginLevel::Sandbox);
    lock_with_plugins(SHA_A, &[plugin("tune", SHA_A, Permission::Sandbox)])
        .save_with(&dir, None)
        .unwrap();
    let upgraded = lock_with_plugins(
        SHA_A,
        &[
            plugin("tune", SHA_A, Permission::Host),
            plugin("probe", SHA_A, Permission::Network),
        ],
    );
    let no = Stub::new(false);
    let err = upgraded.save_with(&dir, Some(&no)).unwrap_err();
    let report = crate::infra::error::error_report(&err);
    assert_eq!(report.code, "trust.declined");
    assert_eq!(
        report.next,
        ["lunar trust add 'github.com/Org/Vendor' --plugins host"]
    );
    let table = no.shown();
    let tune = table.lines().find(|l| l.contains("tune (")).unwrap();
    assert!(
        tune.starts_with("~ plugin")
            && tune.contains("tune (github.com/Org/Vendor: tools/tune)")
            && tune.contains("vendor:lunar")
            && tune.contains("host (not isolated) (upgrade from sandbox)")
            && tune.ends_with("needs plugins = \"host\" in trust.toml"),
        "{table}"
    );
    let probe = table.lines().find(|l| l.contains("probe (")).unwrap();
    assert!(
        probe.starts_with("+ plugin") && probe.contains("network"),
        "{table}"
    );
    // Where network is granted, the table says what it reaches.
    assert!(
        table.contains("note: a network plugin shares the host's network")
            && table.contains("abstract Unix sockets, such as an X11 display"),
        "{table}"
    );
    assert!(
        table.lines().nth(1).unwrap().contains("PERMISSION"),
        "{table}"
    );
    assert_eq!(
        Trust::load(&dir)
            .unwrap()
            .entry("github.com/Org/Vendor")
            .unwrap()
            .plugins,
        PluginLevel::Sandbox
    );
    let yes = Stub::new(true);
    assert!(upgraded.save_with(&dir, Some(&yes)).unwrap());
    assert_eq!(Lock::load(&dir).unwrap(), upgraded);
    assert_eq!(
        Trust::load(&dir)
            .unwrap()
            .entry("github.com/Org/Vendor")
            .unwrap()
            .plugins,
        PluginLevel::Host
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_new_vendor_with_plugins_is_trusted_at_the_level_they_need() {
    let dir = scratch("plugin-new-vendor");
    Trust::default().save(&dir).unwrap();
    let lock = lock_with_plugins(SHA_A, &[plugin("tune", SHA_A, Permission::Network)]);
    let err = lock.save_with(&dir, None).unwrap_err();
    assert_eq!(
        crate::infra::error::error_report(&err).next,
        ["lunar trust add 'github.com/Org/Vendor' --plugins network"]
    );
    assert!(lock.save_with(&dir, Some(&Stub::new(true))).unwrap());
    assert_eq!(
        Trust::load(&dir)
            .unwrap()
            .entry("github.com/Org/Vendor")
            .unwrap()
            .plugins,
        PluginLevel::Network
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_build_records_the_vendor_plugins_with_their_permission() {
    let project = fixture();
    let mut lock = Lock::load(&project.root).unwrap();
    let url = project.config.lunar_vendor().url.clone();
    lock.set_vendor(vendor(&url, SHA_A));
    lock.set_plugins(
        "vendor:lunar",
        vec![
            plugin("tune", SHA_A, Permission::Network),
            plugin("bench", SHA_A, Permission::Host),
        ],
    );
    let plugins: Vec<(Option<String>, Option<Permission>, String)> =
        used(&project, &lock, "android14-6.1", &[])
            .into_iter()
            .filter(|u| u.kind == "plugin")
            .map(|u| (u.name, u.permission, u.from))
            .collect();
    assert_eq!(
        plugins,
        [
            (
                Some("bench".to_string()),
                Some(Permission::Host),
                "vendor:lunar".to_string()
            ),
            (
                Some("tune".to_string()),
                Some(Permission::Network),
                "vendor:lunar".to_string()
            ),
        ]
    );
    // A vendor that lunar.toml now gives another URL brings no plugins to the build.
    let mut moved = project;
    moved.config.vendors[0].url = "https://example.com/other/vendor".to_string();
    assert!(
        !used(&moved, &lock, "android14-6.1", &[])
            .iter()
            .any(|u| u.kind == "plugin")
    );
}

const FORK: &str = "https://github.com/Fork/lunar";

/// The lock of `dir` pinning lunar at `commit` from `url`.
fn lock_with_tool(url: &str, commit: &str) -> Lock {
    let mut lock = Lock::default();
    lock.lunar = Some(crate::config::lock::LockedTool {
        version: "0.1.0".to_string(),
        commit: commit.to_string(),
        url: Some(url.to_string()),
    });
    lock
}

#[test]
fn a_build_repository_of_lunar_other_than_its_own_needs_host() {
    let project = fixture();
    // lunar's own repository, written or not, needs no entry.
    for url in [
        crate::tool::OFFICIAL_URL,
        "git@github.com:Lunation-Studio/lunarkernel_build_oss.git",
    ] {
        let lock = lock_with_tool(url, SHA_A);
        assert!(
            required(&project, &lock).iter().all(|r| r.kind != "tool"),
            "{url}"
        );
    }
    let mut lock = Lock::load(&project.root).unwrap();
    lock.lunar = lock_with_tool(FORK, SHA_A).lunar;
    let tools: Vec<(String, String, Option<Permission>)> = required(&project, &lock)
        .into_iter()
        .filter(|r| r.kind == "tool")
        .map(|r| (r.id, r.at, r.permission))
        .collect();
    assert_eq!(
        tools,
        [(
            "lunar".to_string(),
            "lunar.lock: lunar".to_string(),
            Some(Permission::Host)
        )]
    );
    let mut trust = Trust::default();
    for r in required(&project, &lock) {
        if r.kind != "tool" {
            trust.add(&r.normalized.unwrap(), None);
        }
    }
    // Untrusted: adding it at host is the command.
    let err = check(&project, &lock, &trust).unwrap_err();
    assert_eq!(err.details.code, Some("trust.unconfirmed"));
    assert_eq!(
        err.details.next,
        ["lunar trust add 'github.com/Fork/lunar' --plugins host"]
    );
    for (level, allowed) in [
        (PluginLevel::None, false),
        (PluginLevel::Network, false),
        (PluginLevel::Host, true),
    ] {
        trust.add("github.com/Fork/lunar", Some(level));
        let result = check(&project, &lock, &trust);
        assert_eq!(result.is_ok(), allowed, "{level}: {result:?}");
        if let Err(err) = result {
            assert!(
                err.to_string().contains(&format!(
                    "lunar.lock: lunar: permission host (from project) is over plugins = \"{level}\" of github.com/Fork/lunar"
                )),
                "{err}"
            );
        }
    }
    // A build never uses it.
    assert!(
        used(&project, &lock, "android16-6.12", &[])
            .iter()
            .all(|u| u.kind != "tool")
    );
}

#[test]
fn lunar_toml_names_the_build_repository_of_lunar() {
    let mut project = fixture();
    project.config.tool.url = Some(FORK.to_string());
    let lock = Lock::load(&project.root).unwrap();
    let tools: Vec<(String, Option<Permission>)> = required(&project, &lock)
        .into_iter()
        .filter(|r| r.kind == "tool")
        .map(|r| (r.at, r.permission))
        .collect();
    assert_eq!(
        tools,
        [("lunar.toml: tool.url".to_string(), Some(Permission::Host))]
    );
    assert_eq!(project.config.tool.url(), FORK);
    assert_eq!(
        crate::config::ToolConfig::default().url(),
        crate::tool::OFFICIAL_URL
    );
}

#[test]
fn pinning_lunar_from_another_repository_raises_its_level_to_host() {
    let dir = scratch("tool-pin");
    let none = Trust::default();
    let sources = ProjectSources::default();
    let official = lock_with_tool(crate::tool::OFFICIAL_URL, SHA_A);
    // lunar's own repository is no row, and neither is a lock without a url.
    assert!(LockDiff::between(&Lock::default(), &official, &none, &sources).is_empty());
    let mut bare = official.clone();
    bare.lunar.as_mut().unwrap().url = None;
    assert!(LockDiff::between(&official, &bare, &none, &sources).is_empty());
    let fork = lock_with_tool(FORK, SHA_A);
    let diff = LockDiff::between(&official, &fork, &none, &sources);
    let row = &diff.rows[0];
    assert_eq!(
        (row.kind, row.change, row.permission, row.raises),
        (
            "tool",
            Change::UrlChanged,
            Some(Permission::Host),
            Some(PluginLevel::Host)
        )
    );
    assert_eq!(row.old_url.as_deref(), Some(crate::tool::OFFICIAL_URL));
    assert_eq!(diff.untrusted(), ["github.com/Fork/lunar"]);
    // Trusted below host: a pin that stays is still a row.
    let mut network = Trust::default();
    network.add("github.com/Fork/lunar", Some(PluginLevel::Network));
    let rows = LockDiff::between(&fork, &fork, &network, &sources).rows;
    assert_eq!(
        rows.iter()
            .map(|r| (r.change, r.raises))
            .collect::<Vec<_>>(),
        [(Change::Unchanged, Some(PluginLevel::Host))]
    );
    // At host: a commit change is a note, no confirmation.
    let mut host = Trust::default();
    host.add("github.com/Fork/lunar", Some(PluginLevel::Host));
    assert!(LockDiff::between(&fork, &fork, &host, &sources).is_empty());
    let moved = lock_with_tool(FORK, SHA_B);
    let rows = LockDiff::between(&fork, &moved, &host, &sources).rows;
    assert_eq!(
        rows.iter()
            .map(|r| (r.change, r.raises, r.unconfirmed()))
            .collect::<Vec<_>>(),
        [(Change::CommitChanged, None, false)]
    );
    // Without a terminal, writing the fork pin under a network entry is refused.
    network.save(&dir).unwrap();
    official.save_with(&dir, None).unwrap();
    let err = fork.save_with(&dir, None).unwrap_err();
    let report = crate::infra::error::error_report(&err);
    assert_eq!(report.code, "trust.unconfirmed", "{err:#}");
    assert_eq!(report.at.as_deref(), Some("lunar.lock: tool lunar"));
    assert_eq!(
        report.next,
        ["lunar trust add 'github.com/Fork/lunar' --plugins host"]
    );
    assert_eq!(Lock::load(&dir).unwrap(), official);
    // A confirmation raises it to host.
    let stub = Stub::new(true);
    fork.save_with(&dir, Some(&stub)).unwrap();
    let trust = Trust::load(&dir).unwrap();
    assert_eq!(
        trust.entry("github.com/Fork/lunar").map(|e| e.plugins),
        Some(PluginLevel::Host)
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_vendor_locked_per_kmi_branch_is_one_entry_per_branch() {
    const QCOM: &str = "https://github.com/Org/qcom";
    let old = lock_with(&[branch_vendor(QCOM, "android14-6.1", SHA_A)], &[]);
    let new = lock_with(
        &[
            branch_vendor(QCOM, "android14-6.1", SHA_B),
            branch_vendor(QCOM, "android17-6.18", SHA_A),
        ],
        &[],
    );
    let mut trust = Trust::default();
    trust.add("github.com/Org/qcom", None);
    let diff = LockDiff::between(&old, &new, &trust, &ProjectSources::new());
    let changes: Vec<(&str, Change, bool)> = diff
        .rows
        .iter()
        .map(|row| (row.id.as_str(), row.change, row.new_source))
        .collect();
    assert_eq!(
        changes,
        [
            ("qcom@android14-6.1", Change::CommitChanged, false),
            ("qcom@android17-6.18", Change::Added, false),
        ]
    );
    // Another branch template is a change of ref at the same commit.
    let mut moved = branch_vendor(QCOM, "android17-6.18", SHA_A);
    moved.reference = Some("refs/heads/other/android17-6.18".to_string());
    let diff = LockDiff::between(
        &new,
        &lock_with(&[branch_vendor(QCOM, "android14-6.1", SHA_B), moved], &[]),
        &trust,
        &ProjectSources::new(),
    );
    assert_eq!(diff.rows.len(), 1);
    assert_eq!(diff.rows[0].change, Change::RefChanged);
}

#[test]
fn a_new_branch_of_a_trusted_vendor_is_written_and_an_untrusted_one_refused() {
    const QCOM: &str = "https://github.com/Org/qcom";
    let dir = scratch("branch-vendor");
    let mut trust = Trust::default();
    trust.add("github.com/Org/qcom", None);
    trust.save(&dir).unwrap();
    let mut lock = lock_with(&[branch_vendor(QCOM, "android14-6.1", SHA_A)], &[]);
    assert!(lock.save_with(&dir, None).unwrap());
    lock.set_vendor(branch_vendor(QCOM, "android17-6.18", SHA_B));
    assert!(lock.save_with(&dir, None).unwrap());
    lock.set_vendor(branch_vendor(
        "https://github.com/Other/qcom",
        "android16-6.12",
        SHA_B,
    ));
    let err = lock.save_with(&dir, None).unwrap_err();
    let report = crate::infra::error::error_report(&err);
    assert_eq!(report.code, "trust.unconfirmed");
    assert!(
        format!("{err:#}").contains("qcom@android16-6.12"),
        "{err:#}"
    );
    let _ = fs::remove_dir_all(&dir);
}

fn off_main(commit: &str) -> PluginFlags {
    PluginFlags::from([(
        "tune".to_string(),
        RowFlags {
            source: Some(SourceCheck::NotOnMain {
                url: VENDOR.to_string(),
                commit: commit.to_string(),
                reason: None,
            }),
            ..RowFlags::default()
        },
    )])
}

#[test]
fn a_commit_off_main_needs_a_confirmation_whatever_else_the_row_changes() {
    let dir = scratch("plugin-off-main");
    let trust = trust_at(&dir, PluginLevel::Host);
    let first = lock_with_plugins(SHA_A, &[plugin("tune", SHA_A, Permission::Sandbox)]);
    assert!(first.save_with(&dir, None).unwrap());
    // A new commit with a permission within the level: alone a note, but
    // the commit is not on main, which the permission change must not
    // hide.
    let next = lock_with_plugins(SHA_B, &[plugin("tune", SHA_B, Permission::Network)]);
    let err = next.save_checked(&dir, None, &off_main(SHA_B)).unwrap_err();
    let report = crate::infra::error::error_report(&err);
    assert_eq!(report.code, "trust.unconfirmed", "{err:#}");
    assert_eq!(report.at.as_deref(), Some("lunar.lock: plugin tune"));
    assert!(
        format!("{err:#}").contains(&format!(
            "lunar.lock: plugin tune: commit {SHA_B} is not on the main branch of github.com/Org/Vendor (or could not be checked); its network or host plugins would run code that the trusted URL does not have"
        )),
        "{err:#}"
    );
    assert!(report.next.is_empty(), "{:?}", report.next);
    assert_eq!(Lock::load(&dir).unwrap(), first);
    // In a terminal it is asked, shown on the row of its change; a yes
    // writes the lock and trusts nothing more.
    let yes = Stub::new(true);
    assert!(
        next.save_checked(&dir, Some(&yes), &off_main(SHA_B))
            .unwrap()
    );
    let table = yes.shown();
    let tune = table.lines().find(|l| l.contains("tune (")).unwrap();
    assert!(
        tune.starts_with("~ plugin")
            && tune.contains("network (upgrade from sandbox)")
            && tune.ends_with("not on github.com/Org/Vendor main"),
        "{table}"
    );
    assert_eq!(Trust::load(&dir).unwrap(), trust);
    // A row that is otherwise unchanged is a row of its own.
    let rows = LockDiff::between_flagged(
        &next,
        &next,
        &trust,
        &ProjectSources::new(),
        &off_main(SHA_B),
    )
    .rows;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].change, Change::Unchanged);
    assert!(rows[0].unconfirmed());
    // On main it is a note on the row.
    let on_main = PluginFlags::from([(
        "tune".to_string(),
        RowFlags {
            source: Some(SourceCheck::OnMain {
                url: VENDOR.to_string(),
            }),
            ..RowFlags::default()
        },
    )]);
    let back = lock_with_plugins(SHA_A, &[plugin("tune", SHA_A, Permission::Host)]);
    let diff = LockDiff::between_flagged(&next, &back, &trust, &ProjectSources::new(), &on_main);
    assert!(!diff.rows.iter().any(DiffRow::unconfirmed), "{diff:?}");
    let tune = diff.rows.iter().find(|row| row.kind == "plugin").unwrap();
    assert!(
        tune.line().ends_with("on github.com/Org/Vendor main"),
        "{}",
        tune.line()
    );
    assert!(back.save_checked(&dir, None, &on_main).unwrap());
    assert!(
        LockDiff::between_flagged(&back, &back, &trust, &ProjectSources::new(), &on_main)
            .is_empty()
    );
    let _ = fs::remove_dir_all(&dir);
}

const EXTRAS: &str = "git@git.example.com:org/extras.git";
const OTHER: &str = "git@git.example.com:org/other.git";

/// A plugin row of the vendor without features `from` with `scope`.
fn scoped(from: &str, commit: &str, permission: Permission, scope: &[&str]) -> LockedPlugin {
    LockedPlugin {
        from: format!("vendor:{from}"),
        scope: scope.iter().map(|s| s.to_string()).collect(),
        ..plugin("tune", commit, permission)
    }
}

/// The lunar vendor at `lunar_url`, the vendors without features `extras`
/// (at `extras_url`) and `other`, and `rows`.
fn lock_with_scopes(lunar_url: &str, extras_url: &str, rows: &[LockedPlugin]) -> Lock {
    let commit = rows.first().map_or(SHA_A, |row| row.commit.as_str());
    let featureless = |id: &str, url: &str| LockedVendor {
        id: id.to_string(),
        ..vendor(url, commit)
    };
    let mut lock = lock_with(
        &[
            vendor(lunar_url, SHA_A),
            featureless("extras", extras_url),
            featureless("other", OTHER),
        ],
        &[],
    );
    lock.plugins = rows.to_vec();
    lock
}

/// trust.toml with the lunar vendor and both vendors without features at
/// `network`.
fn trust_scoped(dir: &Path) -> Trust {
    let mut trust = Trust::default();
    for url in [VENDOR, EXTRAS, OTHER, FORK] {
        trust.add(&normalize(url).unwrap(), Some(PluginLevel::Network));
    }
    trust.save(dir).unwrap();
    Trust::load(dir).unwrap()
}

/// The flags of a lock written over `old` as `new`, with the repository
/// URL of each vendor ID at the commits of each (`old_urls`, `new_urls`).
fn owned(
    old: &Lock,
    new: &Lock,
    old_urls: &[(&str, &str)],
    new_urls: &[(&str, &str)],
) -> LockFlags {
    let map = |lock: &Lock, urls: &[(&str, &str)]| OwnerMap {
        rows: single_rows(lock),
        urls: urls
            .iter()
            .map(|(id, url)| (id.to_string(), url.to_string()))
            .collect(),
    };
    LockFlags {
        owners: Some(Owners {
            old: map(old, old_urls),
            new: map(new, new_urls),
        }),
        ..LockFlags::default()
    }
}

fn plugin_row(diff: &LockDiff) -> &DiffRow {
    diff.rows.iter().find(|row| row.kind == "plugin").unwrap()
}

#[test]
fn a_wider_scope_needs_a_confirmation_whatever_else_the_row_changes() {
    let dir = scratch("plugin-widens");
    let trust = trust_scoped(&dir);
    let first = lock_with_scopes(
        VENDOR,
        EXTRAS,
        &[scoped("extras", SHA_A, Permission::Network, &["lunar"])],
    );
    // The first lock records a scope that nothing approved yet.
    assert_eq!(
        crate::infra::error::error_report(&first.save_with(&dir, None).unwrap_err()).code,
        "trust.unconfirmed"
    );
    assert!(first.save_with(&dir, Some(&Stub::new(true))).unwrap());
    // A new commit and a lower permission: alone notes, but the plugin now
    // acts on lunar-x too, which neither change may hide.
    for permission in [Permission::Network, Permission::Sandbox] {
        let next = lock_with_scopes(
            VENDOR,
            EXTRAS,
            &[scoped("extras", SHA_B, permission, &["lunar", "lunar-x"])],
        );
        // lunar stayed in lunar's repository at both commits.
        let flags = owned(&first, &next, &[("lunar", VENDOR)], &[("lunar", VENDOR)]);
        let diff = LockDiff::between_with(&first, &next, &trust, &ProjectSources::new(), &flags);
        let row = plugin_row(&diff);
        assert_ne!(row.change, Change::Unchanged, "{row:?}");
        assert_eq!(row.flags.widens, ["lunar-x"], "{row:?}");
        assert!(row.unconfirmed(), "{row:?}");
        // Without the repositories read, a vendor commit that changed
        // keeps nothing of the old scope.
        let diff = LockDiff::between(&first, &next, &trust, &ProjectSources::new());
        assert_eq!(plugin_row(&diff).flags.widens, ["lunar", "lunar-x"]);
        let err = next.save_with(&dir, None).unwrap_err();
        let report = crate::infra::error::error_report(&err);
        assert_eq!(report.code, "trust.unconfirmed", "{err:#}");
        assert_eq!(report.at.as_deref(), Some("lunar.lock: plugin tune"));
        assert!(
            format!("{err:#}").contains(
                "lunar.lock: plugin tune: the plugin would now act on lunar, lunar-x of another repository"
            ),
            "{err:#}"
        );
        assert_eq!(Lock::load(&dir).unwrap(), first);
    }
    // A scope that grows alone is a row of its own.
    let wider = lock_with_scopes(
        VENDOR,
        EXTRAS,
        &[scoped(
            "extras",
            SHA_A,
            Permission::Network,
            &["lunar", "lunar-x"],
        )],
    );
    let diff = LockDiff::between(&first, &wider, &trust, &ProjectSources::new());
    assert_eq!(diff.rows.len(), 1, "{diff:?}");
    assert_eq!(diff.rows[0].change, Change::Unchanged);
    assert!(diff.rows[0].unconfirmed());
    // In a terminal it is asked on its row; a yes writes the lock and
    // trusts nothing more.
    let yes = Stub::new(true);
    assert!(wider.save_with(&dir, Some(&yes)).unwrap());
    let table = yes.shown();
    let tune = table.lines().find(|l| l.contains("tune (")).unwrap();
    assert!(tune.ends_with("now acts on lunar-x"), "{table}");
    assert_eq!(Trust::load(&dir).unwrap(), trust);
    // A narrower scope is a note.
    let narrower = lock_with_scopes(
        VENDOR,
        EXTRAS,
        &[scoped("extras", SHA_A, Permission::Network, &["lunar-x"])],
    );
    let diff = LockDiff::between(&wider, &narrower, &trust, &ProjectSources::new());
    let row = plugin_row(&diff);
    assert!(!row.unconfirmed(), "{row:?}");
    assert_eq!(row.flags.narrows, ["lunar"]);
    assert!(
        row.line().ends_with("no longer acts on lunar"),
        "{}",
        row.line()
    );
    assert!(narrower.save_with(&dir, None).unwrap());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn the_recorded_scope_counts_only_for_the_same_source() {
    let dir = scratch("plugin-scope-source");
    let trust = trust_scoped(&dir);
    let _ = fs::remove_dir_all(&dir);
    let old = lock_with_scopes(
        VENDOR,
        EXTRAS,
        &[scoped("extras", SHA_A, Permission::Sandbox, &["lunar-x"])],
    );
    let widens = |new: &Lock| {
        plugin_row(&LockDiff::between(
            &old,
            new,
            &trust,
            &ProjectSources::new(),
        ))
        .flags
        .widens
        .clone()
    };
    // Moved to another vendor with the same targets.
    let moved = lock_with_scopes(
        VENDOR,
        EXTRAS,
        &[scoped("other", SHA_A, Permission::Sandbox, &["lunar-x"])],
    );
    assert_eq!(widens(&moved), ["lunar-x"]);
    // Its vendor's URL changed.
    let rehomed = lock_with_scopes(
        VENDOR,
        OTHER,
        &[scoped("extras", SHA_A, Permission::Sandbox, &["lunar-x"])],
    );
    assert_eq!(widens(&rehomed), ["lunar-x"]);
    // The URL of the lunar vendor, whose vendors the scope names, changed.
    let elsewhere = lock_with_scopes(
        FORK,
        EXTRAS,
        &[scoped("extras", SHA_A, Permission::Sandbox, &["lunar-x"])],
    );
    assert_eq!(widens(&elsewhere), ["lunar-x"]);
    // The same source keeps what it was granted.
    assert!(LockDiff::between(&old, &old, &trust, &ProjectSources::new()).is_empty());
}

#[test]
fn an_old_scope_holds_only_for_vendors_that_stayed_in_a_repository_of_one_url() {
    let dir = scratch("plugin-scope-owners");
    let trust = trust_scoped(&dir);
    let _ = fs::remove_dir_all(&dir);
    let old = lock_with_scopes(
        VENDOR,
        EXTRAS,
        &[scoped(
            "extras",
            SHA_A,
            Permission::Sandbox,
            &["lunar", "lunar-x"],
        )],
    );
    // A new commit of the plugin's vendor, the same targets.
    let new = lock_with_scopes(
        VENDOR,
        EXTRAS,
        &[scoped(
            "extras",
            SHA_B,
            Permission::Sandbox,
            &["lunar", "lunar-x"],
        )],
    );
    let both = [("lunar", VENDOR), ("lunar-x", VENDOR)];
    let widens = |old_urls: &[(&str, &str)], new_urls: &[(&str, &str)]| {
        let flags = owned(&old, &new, old_urls, new_urls);
        LockDiff::between_with(&old, &new, &trust, &ProjectSources::new(), &flags)
            .rows
            .iter()
            .find(|row| row.kind == "plugin")
            .map(|row| row.flags.widens.clone())
            .unwrap_or_default()
    };
    // Both read in the same repository at both commits: nothing to ask.
    assert!(widens(&both, &both).is_empty());
    // A member moved to another repository, which is still listed.
    assert_eq!(
        widens(&both, &[("lunar", VENDOR), ("lunar-x", OTHER)]),
        ["lunar-x"]
    );
    // The repository of both changed its URL.
    assert_eq!(
        widens(&both, &[("lunar", FORK), ("lunar-x", FORK)]),
        ["lunar", "lunar-x"]
    );
    // The old commit could not be read: nothing shows where they were.
    assert_eq!(widens(&[], &both), ["lunar", "lunar-x"]);
    // Read at other commits than the locks have: no evidence either.
    let stale = LockFlags {
        owners: Some(Owners {
            old: OwnerMap {
                rows: Vec::new(),
                urls: both
                    .iter()
                    .map(|(i, u)| (i.to_string(), u.to_string()))
                    .collect(),
            },
            new: OwnerMap {
                rows: single_rows(&new),
                urls: both
                    .iter()
                    .map(|(i, u)| (i.to_string(), u.to_string()))
                    .collect(),
            },
        }),
        ..LockFlags::default()
    };
    let diff = LockDiff::between_with(&old, &new, &trust, &ProjectSources::new(), &stale);
    assert_eq!(plugin_row(&diff).flags.widens, ["lunar", "lunar-x"]);
}

#[test]
fn a_lock_saved_without_its_repositories_read_keeps_an_old_scope_only_over_the_same_vendor_rows() {
    // `lunar lock --tool` and the like save without reading the commits.
    let dir = scratch("plugin-scope-unread");
    let trust = trust_scoped(&dir);
    let old = lock_with_scopes(
        VENDOR,
        EXTRAS,
        &[scoped("extras", SHA_A, Permission::Sandbox, &["lunar-x"])],
    );
    assert!(old.save_with(&dir, Some(&Stub::new(true))).unwrap());
    // Another row of the lock changes, the vendor rows do not.
    let mut tool = old.clone();
    tool.lunar = Some(crate::config::lock::LockedTool {
        version: "1.0.0".to_string(),
        commit: SHA_B.to_string(),
        url: None,
    });
    let diff = LockDiff::between(&old, &tool, &trust, &ProjectSources::new());
    assert!(diff.rows.iter().all(|row| row.kind != "plugin"), "{diff:?}");
    // A vendor commit changed: no vendor can be shown to have stayed.
    let mut moved = old.clone();
    let lunar = moved.vendors.iter_mut().find(|v| v.id == "lunar").unwrap();
    lunar.commit = SHA_B.to_string();
    let diff = LockDiff::between(&old, &moved, &trust, &ProjectSources::new());
    let row = plugin_row(&diff);
    assert_eq!(row.flags.widens, ["lunar-x"]);
    assert!(row.unconfirmed());
    let err = moved.save_with(&dir, None).unwrap_err();
    assert_eq!(
        crate::infra::error::error_report(&err).code,
        "trust.unconfirmed"
    );
    assert_eq!(Lock::load(&dir).unwrap(), old);
    let _ = fs::remove_dir_all(&dir);
}

/// The fixture project with the vendors `entries` (`(id, url, ref)`) added
/// to lunar.toml.
fn with_vendors(entries: &[(&str, &str, Option<&str>)]) -> Project {
    let mut project = fixture();
    for (id, url, reference) in entries {
        project.config.vendors.push(crate::config::VendorEntry {
            id: id.to_string(),
            url: url.to_string(),
            local: format!("../{id}"),
            reference: reference.map(str::to_string),
            tag: None,
        });
    }
    project
}

/// The vendor rows of `url` in `uses`.
fn vendor_rows(uses: &[TrustUse], url: &str) -> usize {
    uses.iter()
        .filter(|u| u.kind == "vendor" && u.url == url)
        .count()
}

#[test]
fn a_used_vendor_keeps_its_row_when_an_idle_vendor_without_features_shares_its_url() {
    const SHARED: &str = "https://example.com/acme/vendor.git";
    let project = with_vendors(&[
        ("acme", SHARED, Some("refs/heads/lunar/{branch}")),
        ("extras", SHARED, None),
    ]);
    let lock = Lock::default();
    let uses = crate::plugin::vendor::build_uses(&project, &std::env::temp_dir(), &lock, "", &[]);
    assert_eq!(vendor_rows(&uses, SHARED), 1, "{uses:?}");
    // No plugin of extras acted: nothing adds its row.
    assert!(
        crate::plugin::vendor::acting_uses(&project, &std::env::temp_dir(), &lock, &[]).is_empty()
    );
}

#[test]
fn an_acting_vendor_without_features_keeps_its_row_when_an_idle_one_shares_its_url() {
    const SHARED: &str = "https://example.com/acme/plugins.git";
    let project = with_vendors(&[("extras", SHARED, None), ("more", SHARED, None)]);
    let mut lock = Lock::default();
    lock.plugins.push(LockedPlugin {
        name: "hooked".to_string(),
        from: "vendor:extras".to_string(),
        path: "tools/hooked".to_string(),
        commit: SHA_A.to_string(),
        permission: Permission::Sandbox,
        scope: Vec::new(),
        hooks: Vec::new(),
        gates: None,
        inspect: None,
    });
    let built = crate::plugin::vendor::build_uses(&project, &std::env::temp_dir(), &lock, "", &[]);
    assert_eq!(vendor_rows(&built, SHARED), 0, "{built:?}");
    let acted = [("hooked".to_string(), "vendor:extras".to_string())];
    let acting = crate::plugin::vendor::acting_uses(&project, &std::env::temp_dir(), &lock, &acted);
    assert_eq!(vendor_rows(&acting, SHARED), 1, "{acting:?}");
    // Idle, both: neither row.
    assert!(
        crate::plugin::vendor::acting_uses(&project, &std::env::temp_dir(), &lock, &[]).is_empty()
    );
}

/// The flags of a lock whose `lunar` row is a repository with features,
/// with what was checked of its commit.
fn lunar_features(checked: Option<&str>) -> LockFlags {
    LockFlags {
        plugins: PluginFlags::new(),
        features: BTreeMap::from([(
            "lunar".to_string(),
            RowFlags {
                source: checked.map(|url| SourceCheck::OnMain {
                    url: url.to_string(),
                }),
                ..RowFlags::default()
            },
        )]),
        owners: None,
    }
}

/// Saves `lock` in `dir` through the trust gate with `flags`.
fn save_flagged(
    lock: &Lock,
    dir: &Path,
    confirmer: Option<&dyn Confirmer>,
    flags: &LockFlags,
) -> Result<bool> {
    lock.save_checked_then(dir, confirmer, flags, &mut || Ok(()))
}

#[test]
fn without_a_terminal_a_repository_with_features_needs_features_in_trust_toml() {
    let dir = scratch("features-refused");
    let mut trust = Trust::default();
    trust.add("github.com/Org/Vendor", Some(PluginLevel::Sandbox));
    trust.save(&dir).unwrap();
    let lock = lock_with(&[vendor(VENDOR, SHA_A)], &[]);
    // A row that is no repository with features needs nothing more.
    assert!(save_flagged(&lock, &dir, None, &LockFlags::default()).unwrap());
    fs::remove_file(Lock::path(&dir)).unwrap();
    // As one, it is refused without a terminal, with the command that
    // confirms it; the level stays as it is in that command.
    let err = save_flagged(&lock, &dir, None, &lunar_features(Some(VENDOR))).unwrap_err();
    let report = crate::infra::error::error_report(&err);
    assert_eq!(report.code, "trust.unconfirmed", "{err:#}");
    assert_eq!(report.at.as_deref(), Some("lunar.lock: vendor lunar"));
    assert_eq!(
        report.next,
        ["lunar trust add 'github.com/Org/Vendor' --features"]
    );
    let text = format!("{err:#}");
    assert!(
        text.contains(
            "lunar.lock: vendor lunar: github.com/Org/Vendor puts code into the kernel build, and \
             trust.toml has no features = true for it"
        ),
        "{text}"
    );
    assert!(!Lock::path(&dir).exists());
    // With the flag it is written, and a write that keeps the row asks
    // nothing again.
    let mut trust = Trust::load(&dir).unwrap();
    trust.add_features("github.com/Org/Vendor");
    trust.save(&dir).unwrap();
    assert!(save_flagged(&lock, &dir, None, &lunar_features(Some(VENDOR))).unwrap());
    // A new source and a missing flag: one command confirms both.
    Trust::default().save(&dir).unwrap();
    let moved = lock_with(&[vendor(VENDOR, SHA_B)], &[]);
    let err = save_flagged(&moved, &dir, None, &lunar_features(None)).unwrap_err();
    assert_eq!(
        crate::infra::error::error_report(&err).next,
        ["lunar trust add 'github.com/Org/Vendor' --features"]
    );
    assert_eq!(Lock::load(&dir).unwrap(), lock);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_row_that_stays_still_needs_features_when_the_lock_is_written() {
    let dir = scratch("features-unchanged");
    let mut trust = Trust::default();
    trust.add("github.com/Org/Vendor", None);
    trust.add("other.example/x", None);
    trust.save(&dir).unwrap();
    let lock = lock_with(&[vendor(VENDOR, SHA_A)], &[]);
    assert!(save_flagged(&lock, &dir, None, &LockFlags::default()).unwrap());
    // Only an external changes; the lunar row stays, but its URL has no
    // features = true (as in a project from before the flag): a row of its
    // own, marked as one that stays.
    let next = lock_with(
        &[vendor(VENDOR, SHA_A)],
        &[external("x", "https://other.example/x.git", SHA_B)],
    );
    let diff = LockDiff::between_with(
        &lock,
        &next,
        &trust,
        &ProjectSources::new(),
        &lunar_features(None),
    );
    let row = diff.rows.iter().find(|row| row.kind == "vendor").unwrap();
    assert_eq!(row.change, Change::Unchanged);
    assert!(row.features && row.unconfirmed());
    let table = diff.table();
    assert!(
        table.contains("! vendor")
            && table
                .contains("puts code into the kernel build: needs features = true in trust.toml")
            && table.ends_with("github.com/Org/Vendor puts code into the kernel build\n"),
        "{table}"
    );
    let err = save_flagged(&next, &dir, None, &lunar_features(None)).unwrap_err();
    assert_eq!(
        crate::infra::error::error_report(&err).code,
        "trust.unconfirmed"
    );
    assert_eq!(Lock::load(&dir).unwrap(), lock);
    // With the flag, the row is none.
    trust.add_features("github.com/Org/Vendor");
    let diff = LockDiff::between_with(
        &lock,
        &next,
        &trust,
        &ProjectSources::new(),
        &lunar_features(None),
    );
    assert!(diff.rows.iter().all(|row| row.kind != "vendor"), "{diff:?}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_terminal_is_told_what_a_repository_with_features_does_and_a_yes_records_it() {
    let dir = scratch("features-asked");
    let mut trust = Trust::default();
    trust.add("github.com/Org/Vendor", Some(PluginLevel::Sandbox));
    trust.save(&dir).unwrap();
    let old = lock_with(&[vendor(VENDOR, SHA_A)], &[]);
    assert!(save_flagged(&old, &dir, None, &LockFlags::default()).unwrap());
    // A vendor that was not a repository with features at its old commit
    // and is one at the new: asked once.
    let new = lock_with(&[vendor(VENDOR, SHA_B)], &[]);
    let no = Stub::new(false);
    let err = save_flagged(&new, &dir, Some(&no), &lunar_features(Some(VENDOR))).unwrap_err();
    assert_eq!(no.asked(), 1);
    let report = crate::infra::error::error_report(&err);
    assert_eq!(report.code, "trust.declined", "{err:#}");
    assert_eq!(
        report.next,
        ["lunar trust add 'github.com/Org/Vendor' --features"]
    );
    let shown = no.shown();
    assert!(
        shown.contains("github.com/Org/Vendor puts code into the kernel build\n")
            && shown.contains("on github.com/Org/Vendor main"),
        "{shown}"
    );
    assert_eq!(Lock::load(&dir).unwrap(), old);
    assert_eq!(
        Trust::load(&dir).unwrap().entry("github.com/Org/Vendor"),
        trust.entry("github.com/Org/Vendor")
    );
    // A yes writes the lock and the flag, and keeps the level.
    struct Question(Mutex<String>);
    impl Confirmer for Question {
        fn ask(&self, _shown: &str, question: &str) -> bool {
            *self.0.lock().unwrap() = question.to_string();
            true
        }
    }
    let yes = Question(Mutex::new(String::new()));
    assert!(save_flagged(&new, &dir, Some(&yes), &lunar_features(Some(VENDOR))).unwrap());
    assert_eq!(
        *yes.0.lock().unwrap(),
        "Write lunar.lock and add features = true to trust.toml? [y/N] "
    );
    assert_eq!(Lock::load(&dir).unwrap(), new);
    let entry = Trust::load(&dir)
        .unwrap()
        .entry("github.com/Org/Vendor")
        .cloned()
        .unwrap();
    assert_eq!(
        (entry.plugins, entry.features),
        (PluginLevel::Sandbox, true)
    );
    // Another URL of the repository with features is asked again, with
    // the new source.
    let elsewhere = lock_with(&[vendor("https://other.example/vendor", SHA_B)], &[]);
    let yes = Stub::new(true);
    assert!(
        save_flagged(
            &elsewhere,
            &dir,
            Some(&yes),
            &lunar_features(Some("https://other.example/vendor"))
        )
        .unwrap()
    );
    assert!(
        yes.shown()
            .contains("other.example/vendor puts code into the kernel build"),
        "{}",
        yes.shown()
    );
    assert!(
        Trust::load(&dir)
            .unwrap()
            .has_features("https://other.example/vendor")
    );
    let _ = fs::remove_dir_all(&dir);
}

/// `features = true` is given only for a row whose commit this run
/// checked on the main branch of the URL that the row locks it from: one
/// that was not checked, or checked at another URL, is refused without
/// asking, whatever the terminal would answer.
#[test]
fn features_are_added_only_for_rows_checked_on_main() {
    let dir = scratch("features-checked");
    let mut trust = Trust::default();
    trust.add("github.com/Org/Vendor", None);
    trust.save(&dir).unwrap();
    let before = fs::read_to_string(Trust::path(&dir)).unwrap();
    let lock = lock_with(&[vendor(VENDOR, SHA_A)], &[]);
    for flags in [
        lunar_features(None),
        lunar_features(Some("https://github.com/Org/Vendor")),
    ] {
        let yes = Stub::new(true);
        let err = save_flagged(&lock, &dir, Some(&yes), &flags).unwrap_err();
        let report = crate::infra::error::error_report(&err);
        assert_eq!(report.code, "trust.unconfirmed", "{err:#}");
        assert!(
            format!("{err:#}").contains(&format!(
                "lunar.lock: vendor lunar: commit {SHA_A} of github.com/Org/Vendor was not \
                 checked on the main branch of its URL in this run"
            )),
            "{err:#}"
        );
        assert_eq!(yes.asked(), 0);
        assert_eq!(fs::read_to_string(Trust::path(&dir)).unwrap(), before);
        assert!(!Lock::path(&dir).exists());
    }
    let yes = Stub::new(true);
    assert!(save_flagged(&lock, &dir, Some(&yes), &lunar_features(Some(VENDOR))).unwrap());
    assert!(Trust::load(&dir).unwrap().has_features(VENDOR));
    let _ = fs::remove_dir_all(&dir);
}

/// The flag is written after the lock: a lock that fails to be written
/// leaves trust.toml without it, and a trust.toml that fails to be written
/// after the lock is [`FeaturesNotWritten`].
#[test]
fn features_are_written_after_the_lock() {
    let dir = scratch("features-after-lock");
    let mut trust = Trust::default();
    trust.add("github.com/Org/Vendor", None);
    trust.save(&dir).unwrap();
    let before = fs::read_to_string(Trust::path(&dir)).unwrap();
    let lock = lock_with(&[vendor(VENDOR, SHA_A)], &[]);
    let yes = Stub::new(true);
    lock.save_checked_then(&dir, Some(&yes), &lunar_features(Some(VENDOR)), &mut || {
        anyhow::bail!("injected")
    })
    .unwrap_err();
    assert_eq!(yes.asked(), 1);
    assert_eq!(fs::read_to_string(Trust::path(&dir)).unwrap(), before);
    assert!(!Lock::path(&dir).exists());
    // trust.toml cannot be replaced: its staging path is a directory.
    fs::create_dir(dir.join("trust.toml.new")).unwrap();
    let err = save_flagged(&lock, &dir, Some(&yes), &lunar_features(Some(VENDOR))).unwrap_err();
    let unwritten = err.downcast_ref::<FeaturesNotWritten>().unwrap();
    assert_eq!(
        unwritten.commands(),
        ["lunar trust add 'github.com/Org/Vendor' --features"]
    );
    assert!(
        format!("{err:#}").starts_with(
            "lunar.lock was written, but features = true for github.com/Org/Vendor could not be \
             added to trust.toml"
        ),
        "{err:#}"
    );
    assert_eq!(Lock::load(&dir).unwrap(), lock);
    assert_eq!(fs::read_to_string(Trust::path(&dir)).unwrap(), before);
    let _ = fs::remove_dir_all(&dir);
}

/// Locks `commit` for the vendor in lunar.lock while the terminal is
/// asked, as another writer would, and answers yes.
struct Relocker {
    dir: PathBuf,
    commit: &'static str,
}

impl Confirmer for Relocker {
    fn ask(&self, _shown: &str, _question: &str) -> bool {
        relock(&Lock::path(&self.dir), self.commit);
        true
    }
}

/// Replaces lunar.lock at `path` by one that locks the vendor at `commit`.
fn relock(path: &Path, commit: &str) {
    let mut lock = Lock::parse(&fs::read_to_string(path).unwrap()).unwrap();
    lock.vendors[0].commit = commit.to_string();
    fs::write(path, lock.to_toml().unwrap()).unwrap();
}

/// `features = true` covers the commits that were checked and only them:
/// when lunar.lock locks another commit by the time trust.toml is written
/// (changed while the terminal was asked, or right after the lock was
/// written), the flag is not added, and the command says to run again.
#[test]
fn features_are_added_only_while_the_checked_rows_are_locked() {
    const URL: &str = "github.com/Org/Vendor";
    let dir = scratch("features-relocked");
    trust_at(&dir, PluginLevel::Sandbox);
    let lock = lock_with(&[vendor(VENDOR, SHA_A)], &[]);
    assert!(save_flagged(&lock, &dir, None, &LockFlags::default()).unwrap());
    // The lock stays as it is: changed while asked.
    let relocker = Relocker {
        dir: dir.clone(),
        commit: SHA_B,
    };
    let err =
        save_flagged(&lock, &dir, Some(&relocker), &lunar_features(Some(VENDOR))).unwrap_err();
    let report = crate::infra::error::error_report(&err);
    assert_eq!(report.code, "trust.unconfirmed", "{err:#}");
    assert!(
        format!("{err:#}").contains(&format!(
            "lunar.lock changed while lunar checked the commits it locks from {URL} or asked \
             about them, so features = true was not added to trust.toml"
        )),
        "{err:#}"
    );
    assert_eq!(
        report.hint.as_deref(),
        Some("run the command again: it checks the commits that lunar.lock locks now")
    );
    assert_eq!(report.next, ["lunar vendor lock"]);
    assert!(!Trust::load(&dir).unwrap().has_features(VENDOR));
    // A new lock, replaced right after it was written.
    relock(&Lock::path(&dir), SHA_A);
    let moved = lock_with(&[vendor(VENDOR, SHA_B)], &[]);
    let yes = Stub::new(true);
    crate::config::lock::AFTER_RENAME.set(Some(Box::new(|path: &Path| relock(path, SHA_A))));
    let result = save_flagged(&moved, &dir, Some(&yes), &lunar_features(Some(VENDOR)));
    crate::config::lock::AFTER_RENAME.set(None);
    let err = result.unwrap_err();
    assert_eq!(yes.asked(), 1);
    let unwritten = err.downcast_ref::<FeaturesNotWritten>().unwrap();
    assert!(
        format!("{:#}", unwritten.cause).contains(&format!(
            "lunar.lock changed while lunar checked the commits it locks from {URL}"
        )),
        "{err:#}"
    );
    assert!(!Trust::load(&dir).unwrap().has_features(VENDOR));
    assert_eq!(Lock::load(&dir).unwrap(), lock);
    // Locked as checked: added.
    assert!(save_flagged(&moved, &dir, Some(&yes), &lunar_features(Some(VENDOR))).unwrap());
    assert!(Trust::load(&dir).unwrap().has_features(VENDOR));
    let _ = fs::remove_dir_all(&dir);
}

/// Removes the entry of `url` from trust.toml while the terminal is
/// asked, and answers yes.
struct Revoker {
    dir: PathBuf,
    url: &'static str,
}

impl Confirmer for Revoker {
    fn ask(&self, _shown: &str, _question: &str) -> bool {
        let mut trust = Trust::load(&self.dir).unwrap();
        trust.trusted.retain(|entry| entry.url != self.url);
        trust.save(&self.dir).unwrap();
        true
    }
}

/// An entry removed from trust.toml while the terminal asked only for
/// `features = true` is not brought back with the flag once the lock is
/// written: a note names the command that adds it.
#[test]
fn an_entry_removed_while_asked_is_not_brought_back() {
    const URL: &str = "github.com/Org/Vendor";
    let dir = scratch("features-entry-removed");
    trust_at(&dir, PluginLevel::Sandbox);
    let old = lock_with(&[vendor(VENDOR, SHA_A)], &[]);
    assert!(save_flagged(&old, &dir, None, &LockFlags::default()).unwrap());
    let new = lock_with(&[vendor(VENDOR, SHA_B)], &[]);
    let revoker = Revoker {
        dir: dir.clone(),
        url: URL,
    };
    let (written, notes) = crate::infra::progress::capture(|| {
        save_flagged(&new, &dir, Some(&revoker), &lunar_features(Some(VENDOR)))
    });
    assert!(written.unwrap());
    assert_eq!(Lock::load(&dir).unwrap(), new);
    assert!(Trust::load(&dir).unwrap().entry(URL).is_none());
    assert!(
        notes.iter().any(|note| note.contains(&format!(
            "{URL} left trust.toml while lunar asked, so features = true was not added for it"
        ))),
        "{notes:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// A yes that adds sources or plugin levels with `features = true` does
/// not write back the trust.toml that lunar read before it asked: an
/// entry removed meanwhile would come back, and get the flag. The command
/// stops, and nothing is written.
#[test]
fn a_trust_toml_changed_while_asked_is_not_written_back() {
    const URL: &str = "github.com/Org/Vendor";
    let dir = scratch("features-revoked");
    let old = lock_with(&[vendor(VENDOR, SHA_A)], &[]);
    // A new source, and a plugin level to raise.
    let new_source = lock_with(
        &[vendor(VENDOR, SHA_A)],
        &[external("x", "https://other.example/x.git", SHA_B)],
    );
    let raised = lock_with_plugins(SHA_A, &[plugin("tune", SHA_A, Permission::Network)]);
    for new in [new_source, raised] {
        let _ = fs::remove_file(Lock::path(&dir));
        trust_at(&dir, PluginLevel::Sandbox);
        assert!(save_flagged(&old, &dir, None, &LockFlags::default()).unwrap());
        let revoker = Revoker {
            dir: dir.clone(),
            url: URL,
        };
        let err =
            save_flagged(&new, &dir, Some(&revoker), &lunar_features(Some(VENDOR))).unwrap_err();
        let report = crate::infra::error::error_report(&err);
        assert_eq!(report.code, "trust.unconfirmed", "{err:#}");
        assert!(
            format!("{err:#}").contains(
                "trust.toml changed while lunar asked; neither it nor lunar.lock was written"
            ),
            "{err:#}"
        );
        assert_eq!(
            report.hint.as_deref(),
            Some("run the command again: it reads trust.toml anew and asks again")
        );
        assert!(Trust::load(&dir).unwrap().entry(URL).is_none());
        assert_eq!(Lock::load(&dir).unwrap(), old);
    }
    let _ = fs::remove_dir_all(&dir);
}

/// A lock that stays as it is goes through the gate when a row of a
/// repository with features lacks the flag: refused without a terminal, a
/// yes writes trust.toml only; with the flag, nothing is asked.
#[test]
fn an_unchanged_lock_without_features_goes_through_the_gate() {
    let dir = scratch("features-same-lock");
    let mut trust = Trust::default();
    trust.add("github.com/Org/Vendor", None);
    trust.save(&dir).unwrap();
    let lock = lock_with(&[vendor(VENDOR, SHA_A)], &[]);
    lock.save_checked_then(&dir, None, &LockFlags::default(), &mut || Ok(()))
        .unwrap();
    let written = fs::read_to_string(Lock::path(&dir)).unwrap();
    let flags = lunar_features(Some(VENDOR));
    let err = save_flagged(&lock, &dir, None, &flags).unwrap_err();
    assert_eq!(
        crate::infra::error::error_report(&err).code,
        "trust.unconfirmed"
    );
    let yes = Stub::new(true);
    assert!(!save_flagged(&lock, &dir, Some(&yes), &flags).unwrap());
    assert_eq!(yes.asked(), 1);
    assert!(Trust::load(&dir).unwrap().has_features(VENDOR));
    assert_eq!(fs::read_to_string(Lock::path(&dir)).unwrap(), written);
    let again = Stub::new(true);
    assert!(!save_flagged(&lock, &dir, Some(&again), &flags).unwrap());
    assert_eq!(again.asked(), 0);
    let _ = fs::remove_dir_all(&dir);
}

/// Each line of a refusal that names the URL of a repository with
/// features whose entry lacks the flag gives the command with
/// `--features`: as a new source, and as a plugin level to raise.
#[test]
fn the_commands_of_a_refusal_add_features_where_it_is_missing() {
    let dir = scratch("features-commands");
    let lock = lock_with(&[vendor(VENDOR, SHA_A)], &[]);
    let err = save_flagged(&lock, &dir, None, &lunar_features(Some(VENDOR))).unwrap_err();
    let text = format!("{err:#}");
    assert!(
        text.contains(
            "lunar.lock: vendor lunar: github.com/Org/Vendor (confirm with `lunar trust add \
             'github.com/Org/Vendor' --features`)"
        ),
        "{text}"
    );
    trust_at(&dir, PluginLevel::None);
    let lock = lock_with_plugins(SHA_A, &[plugin("probe", SHA_A, Permission::Host)]);
    let err = save_flagged(&lock, &dir, None, &lunar_features(Some(VENDOR))).unwrap_err();
    let text = format!("{err:#}");
    assert!(
        text.contains(
            "lunar.lock: plugin probe: permission host is over the plugins level of \
             github.com/Org/Vendor in trust.toml (confirm with `lunar trust add \
             'github.com/Org/Vendor' --plugins host --features`)"
        ),
        "{text}"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// A URL that is not accepted is shown without its user information in
/// the error of a read of a repository with features. (A lock row with
/// such a URL is refused before the trust gate.)
#[test]
fn a_rejected_url_is_shown_without_its_credential() {
    let url = "https://user:secret-token@example.org/x.git";
    let err = check_features(&Trust::default(), url, "lunar.toml: vendor lunar").unwrap_err();
    let text = err.to_string();
    assert!(
        !text.contains("secret-token") && text.contains("https://***@example.org/x.git"),
        "{text}"
    );
}
