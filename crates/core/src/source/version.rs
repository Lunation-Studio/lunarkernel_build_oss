// SPDX-License-Identifier: Apache-2.0
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::Path;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::config::{Flavor, Generation, Profile, Source, UnameMode};
use crate::infra::error::ConfigError;

pub const MAX_RELEASE_LEN: usize = 64;
const UNKNOWN_KERNEL_VERSION_LEN: usize = 9;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Date {
    pub year: u16,
    pub month: u8,
    pub day: u8,
}

impl Date {
    pub fn today_utc() -> Self {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Self::from_days(i64::try_from(secs / 86_400).unwrap_or(0))
    }

    pub(crate) fn from_days(days: i64) -> Self {
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + i64::from(month <= 2);
        Self {
            year: year as u16,
            month: month as u8,
            day: day as u8,
        }
    }

    /// Days since 1970-01-01.
    pub fn to_days(self) -> i64 {
        let year = i64::from(self.year) - i64::from(self.month <= 2);
        let era = year.div_euclid(400);
        let yoe = year.rem_euclid(400);
        let month = i64::from(self.month);
        let mp = if month > 2 { month - 3 } else { month + 9 };
        let doy = (153 * mp + 2) / 5 + i64::from(self.day) - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    /// The date `days` days later (earlier when negative).
    pub fn add_days(self, days: i64) -> Self {
        Self::from_days(self.to_days() + days)
    }

    /// The same day `months` months later, or the last day of that month
    /// when it is shorter.
    pub fn add_months(self, months: u32) -> Self {
        let index = u32::from(self.month) - 1 + months;
        let year = self.year + u16::try_from(index / 12).unwrap_or(u16::MAX);
        let month = u8::try_from(index % 12).unwrap_or(0) + 1;
        Self {
            year,
            month,
            day: self.day.min(days_in_month(year, month)),
        }
    }

    pub fn compact(&self) -> String {
        format!("{:04}{:02}{:02}", self.year, self.month, self.day)
    }

    fn new(year: u16, month: u8, day: u8) -> Option<Self> {
        let valid = (1000..=9999).contains(&year)
            && (1..=12).contains(&month)
            && day >= 1
            && day <= days_in_month(year, month);
        valid.then_some(Self { year, month, day })
    }
}

fn days_in_month(year: u16, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400) => {
            29
        }
        2 => 28,
        _ => 0,
    }
}

impl FromStr for Date {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let invalid = || format!("invalid date {s:?} (expected YYYY-MM-DD)");
        let parts: Vec<&str> = s.split('-').collect();
        let [year, month, day] = parts.as_slice() else {
            return Err(invalid());
        };
        if year.len() != 4 || month.len() != 2 || day.len() != 2 {
            return Err(invalid());
        }
        Date::new(
            digits(year).ok_or_else(invalid)?,
            digits(month).ok_or_else(invalid)?,
            digits(day).ok_or_else(invalid)?,
        )
        .ok_or_else(invalid)
    }
}

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

impl Serialize for Date {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

fn digits<T: FromStr>(value: &str) -> Option<T> {
    (!value.is_empty() && value.chars().all(|c| c.is_ascii_digit()))
        .then(|| value.parse().ok())
        .flatten()
}

fn positive(value: &str) -> Option<u32> {
    (!value.starts_with('0'))
        .then(|| digits::<u32>(value))
        .flatten()
        .filter(|n| *n >= 1)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ReleaseVersion {
    pub year: u16,
    pub month: u8,
    pub number: u32,
    pub beta: Option<u32>,
}

impl ReleaseVersion {
    pub fn is_beta(&self) -> bool {
        self.beta.is_some()
    }

    fn stable(&self) -> Self {
        Self {
            beta: None,
            ..*self
        }
    }
}

impl Ord for ReleaseVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.year, self.month, self.number)
            .cmp(&(other.year, other.month, other.number))
            .then_with(|| match (self.beta, other.beta) {
                (None, None) => Ordering::Equal,
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (Some(a), Some(b)) => a.cmp(&b),
            })
    }
}

impl PartialOrd for ReleaseVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for ReleaseVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}.{:02}.{}", self.year, self.month, self.number)?;
        if let Some(beta) = self.beta {
            write!(f, "-beta.{beta}")?;
        }
        Ok(())
    }
}

impl FromStr for ReleaseVersion {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let invalid = || {
            format!(
                "invalid version {s:?} (expected YYYY.MM.N, YYYY.MM.N-beta.M or nightly.YYYYMMDD)"
            )
        };
        let (base, beta) = match s.split_once('-') {
            Some((base, suffix)) => {
                let beta = suffix
                    .strip_prefix("beta.")
                    .and_then(positive)
                    .ok_or_else(invalid)?;
                (base, Some(beta))
            }
            None => (s, None),
        };
        let parts: Vec<&str> = base.split('.').collect();
        let [year, month, number] = parts.as_slice() else {
            return Err(invalid());
        };
        if year.len() != 4 || month.len() != 2 {
            return Err(invalid());
        }
        let year: u16 = digits(year).filter(|y| *y >= 1000).ok_or_else(invalid)?;
        let month: u8 = digits(month)
            .filter(|m| (1..=12).contains(m))
            .ok_or_else(invalid)?;
        let number = positive(number).ok_or_else(invalid)?;
        Ok(Self {
            year,
            month,
            number,
            beta,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProductVersion {
    Release(ReleaseVersion),
    Nightly(Date),
}

impl FromStr for ProductVersion {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Some(compact) = s.strip_prefix("nightly.") {
            let invalid = || format!("invalid nightly version {s:?} (expected nightly.YYYYMMDD)");
            if compact.len() != 8 || !compact.chars().all(|c| c.is_ascii_digit()) {
                return Err(invalid());
            }
            let date = Date::new(
                compact[0..4].parse().map_err(|_| invalid())?,
                compact[4..6].parse().map_err(|_| invalid())?,
                compact[6..8].parse().map_err(|_| invalid())?,
            )
            .ok_or_else(invalid)?;
            return Ok(ProductVersion::Nightly(date));
        }
        s.parse().map(ProductVersion::Release)
    }
}

impl fmt::Display for ProductVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProductVersion::Release(version) => version.fmt(f),
            ProductVersion::Nightly(date) => write!(f, "nightly.{}", date.compact()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    Stable,
    Beta,
    Nightly,
}

pub fn read_releases(dir: &Path) -> Result<Vec<ReleaseVersion>, ConfigError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(ConfigError::new(format!(
                "cannot read {}: {err}",
                dir.display()
            )));
        }
    };
    let mut versions = Vec::new();
    let mut problems = Vec::new();
    for entry in entries.filter_map(|entry| entry.ok()) {
        let path = entry.path();
        if !path.is_file() || path.extension().is_none_or(|ext| ext != "toml") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        match stem.parse::<ReleaseVersion>() {
            Ok(version) => versions.push(version),
            Err(err) => problems.push(format!("{}: {err}", path.display())),
        }
    }
    if !problems.is_empty() {
        return Err(ConfigError::many(problems));
    }
    versions.sort();
    Ok(versions)
}

pub fn next_version(released: &[ReleaseVersion], channel: Channel, date: Date) -> ProductVersion {
    let next_stable_number = released
        .iter()
        .filter(|v| !v.is_beta() && v.year == date.year && v.month == date.month)
        .map(|v| v.number)
        .max()
        .map_or(1, |n| n + 1);
    let stable = ReleaseVersion {
        year: date.year,
        month: date.month,
        number: next_stable_number,
        beta: None,
    };
    match channel {
        Channel::Stable => ProductVersion::Release(stable),
        Channel::Beta => {
            let beta = released
                .iter()
                .filter(|v| v.stable() == stable)
                .filter_map(|v| v.beta)
                .max()
                .map_or(1, |m| m + 1);
            ProductVersion::Release(ReleaseVersion {
                beta: Some(beta),
                ..stable
            })
        }
        Channel::Nightly => ProductVersion::Nightly(date),
    }
}

#[derive(Debug, Clone)]
pub struct UnameRequest<'a> {
    pub profile: &'a Profile,
    pub source: &'a Source,
    /// The `[release] name` in effect for the profile
    /// ([`Profile::release_name`]): the `-<name>` of the lunar suffix.
    pub name: &'a str,
    pub version: ProductVersion,
    pub kernel_version: Option<&'a str>,
    pub build_sha: Option<&'a str>,
    pub tree_generation: Option<u32>,
    /// The rendered template of the build's release channel; when set, the
    /// lunar suffix is `-<androidNN>-<generation>-<channel>` and the
    /// suffixes of the unsafe keys that are on
    /// instead of the one of `version`.
    pub channel: Option<&'a str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Uname {
    pub profile: String,
    pub source: String,
    pub version: String,
    pub mode: &'static str,
    pub suffix: String,
    pub kernel_version: Option<String>,
    pub release: Option<String>,
    pub length: usize,
    pub max_length: usize,
    pub config: BTreeMap<String, String>,
    pub make_vars: BTreeMap<String, String>,
}

/// A kernel version must be `x.y.z`.
pub fn check_kernel_version(kernel_version: &str) -> Result<(), ConfigError> {
    let parts: Vec<&str> = kernel_version.split('.').collect();
    if parts.len() == 3 && parts.iter().all(|p| digits::<u32>(p).is_some()) {
        return Ok(());
    }
    Err(ConfigError::new(format!(
        "invalid kernel version {kernel_version:?} (expected x.y.z)"
    ))
    .with_hint("supply a kernel version in x.y.z form"))
}

/// A build sha must have at least 8 hex digits.
pub fn check_build_sha(sha: &str) -> Result<(), ConfigError> {
    if sha.len() >= 8 && sha.chars().all(|c| c.is_ascii_hexdigit()) {
        return Ok(());
    }
    Err(ConfigError::new(format!(
        "invalid build sha {sha:?} (expected at least 8 hex characters)"
    ))
    .with_hint("supply a build SHA with at least eight hexadecimal characters"))
}

/// The error of a nightly version without a build SHA. Each entry point
/// gives its own fix with [`hint_missing_sha`].
const NIGHTLY_NEEDS_SHA: &str = "nightly versions need --build-sha";

/// `err` with `hint` when it is the error of a nightly version without a
/// build SHA: `lunar version uname` takes `--build-sha`, a build reads the
/// project's commit.
pub fn hint_missing_sha(err: ConfigError, hint: &str) -> ConfigError {
    if err.details.hint.is_none() && err.problems.iter().any(|p| p == NIGHTLY_NEEDS_SHA) {
        err.with_hint(hint)
    } else {
        err
    }
}

/// The hint of a build (and `--plan`) whose nightly version has no commit.
pub const BUILD_SHA_HINT: &str = "build in a git checkout of the project with at least one commit: a nightly version names the project's commit";

pub fn compute_uname(request: &UnameRequest) -> Result<Uname, ConfigError> {
    let profile = request.profile;
    let source = request.source;
    if let Some(kernel_version) = request.kernel_version {
        check_kernel_version(kernel_version)?;
    }

    // The suffix is split between CONFIG_LOCALVERSION (part of .config and
    // so of every object's preprocessed input) and make's LOCALVERSION
    // (only include/config/kernel.release and utsrelease.h). The part that
    // changes from build to build (product version, date, build sha) goes to
    // make, so ccache still hits after a commit; `uname -r` is the same.
    let (mode, stable, variable) = match &profile.uname {
        UnameMode::Stock(stock) => {
            // The stock string is kept as it is, so it cannot carry the
            // suffix that tells an unsafe build apart.
            let unsafe_keys = profile.checked_unsafe_keys()?.unsafe_names();
            if !unsafe_keys.is_empty() {
                return Err(ConfigError::new(format!(
                    "profile {}: uname = {{ stock = {stock:?} }} keeps the stock kernel release, which cannot carry the suffix of the unsafe key(s) it turns on: {}",
                    profile.name,
                    unsafe_keys.join(", ")
                ))
                .with_code("config.invalid")
                .with_hint("use uname = \"lunar\" for a profile that turns on an unsafe key"));
            }
            ("stock", format!("-{stock}"), String::new())
        }
        UnameMode::Lunar => {
            let (stable, variable) = match request.channel {
                Some(channel) => channel_suffix(request, channel)?,
                None => lunar_suffix(request)?,
            };
            ("lunar", stable, variable)
        }
    };
    let suffix = format!("{stable}{variable}");

    let release = request.kernel_version.map(|k| format!("{k}{suffix}"));
    let length = match &release {
        Some(release) => release.len(),
        None => suffix.len() + UNKNOWN_KERNEL_VERSION_LEN,
    };
    if length > MAX_RELEASE_LEN {
        let what = match &release {
            Some(release) => format!("kernel release {release:?}"),
            None => format!(
                "kernel release suffix {suffix:?} (plus about {UNKNOWN_KERNEL_VERSION_LEN} characters of kernel version)"
            ),
        };
        let err = ConfigError::new(format!(
            "{what} is {length} characters, longer than the {MAX_RELEASE_LEN} allowed for uname -r"
        ));
        return Err(match (request.channel, &profile.uname) {
            (Some(_), UnameMode::Lunar) => err
                .with_code("release.uname_invalid")
                .with_hint(
                    "shorten the channel template, or [release] name in lunar.toml or in the profile",
                )
                .with_next(format!("lunar build {} --plan", profile.name)),
            _ => err,
        });
    }

    let mut config = BTreeMap::new();
    config.insert("CONFIG_LOCALVERSION".to_string(), format!("\"{stable}\""));
    config.insert("CONFIG_LOCALVERSION_AUTO".to_string(), "n".to_string());
    let mut make_vars = BTreeMap::new();
    // Always set, even when empty: an unset LOCALVERSION makes setlocalversion
    // append "+" in a git work tree.
    make_vars.insert("LOCALVERSION".to_string(), variable);

    Ok(Uname {
        profile: profile.name.clone(),
        source: source.id.clone(),
        version: request.version.to_string(),
        mode,
        suffix,
        kernel_version: request.kernel_version.map(str::to_string),
        release,
        length,
        max_length: MAX_RELEASE_LEN,
        config,
        make_vars,
    })
}

/// The KMI prefix of a lunar suffix: `-<androidNN>-<gen>`.
fn kmi_prefix(request: &UnameRequest) -> Result<String, ConfigError> {
    let source = request.source;
    let android = source.kmi.android_release().ok_or_else(|| {
        ConfigError::new(format!(
            "kmi.branch {:?} of source {} has no androidNN prefix",
            source.kmi.branch, source.id
        ))
        .with_hint("set kmi.branch to a branch with an androidNN prefix")
    })?;
    let generation = match source.kmi.generation {
        Generation::Value(n) => n,
        Generation::Tree => request.tree_generation.ok_or_else(|| {
            ConfigError::new(format!(
                "kmi.generation of source {} is \"tree\" and no cached value exists; run `lunar sources check {}` first",
                source.id, source.id
            ))
            .with_hint("run the source check to cache the tree generation")
        })?,
    };
    Ok(format!("-{android}-{generation}"))
}

/// `-<suffix>` of each unsafe key the profile turns on, in the order of the
/// key names: the per-build part of `uname -r` ends with them.
fn push_unsafe_suffixes(profile: &Profile, suffix: &mut String) -> Result<(), ConfigError> {
    for unsafe_suffix in profile.checked_unsafe_keys()?.suffixes() {
        suffix.push('-');
        suffix.push_str(unsafe_suffix);
    }
    Ok(())
}

/// The suffix of a release channel as (stable part, per-build part):
/// `-<androidNN>-<gen>` and `-<rendered template>[-<unsafe suffix>...]`.
/// The template holds dates and commits, so all of it goes to make.
fn channel_suffix(request: &UnameRequest, channel: &str) -> Result<(String, String), ConfigError> {
    let stable = kmi_prefix(request)?;
    let mut suffix = format!("-{channel}");
    push_unsafe_suffixes(request.profile, &mut suffix)?;
    Ok((stable, suffix))
}

/// The lunar suffix as (stable part, per-build part): `-<androidNN>-<gen>-<name>[-ogki]`
/// and `-<version>[-<unsafe suffix>...]`, where `<name>` is the `[release] name` in effect.
fn lunar_suffix(request: &UnameRequest) -> Result<(String, String), ConfigError> {
    let profile = request.profile;
    let source = request.source;
    let mut stable = format!("{}-{}", kmi_prefix(request)?, request.name);
    if profile.effective_flavor(source) == Flavor::Ogki {
        stable.push_str("-ogki");
    }
    let mut suffix = String::new();
    match request.version {
        ProductVersion::Release(version) => {
            suffix.push('-');
            suffix.push_str(&version.to_string());
        }
        ProductVersion::Nightly(date) => {
            let sha = request
                .build_sha
                .ok_or_else(|| ConfigError::new(NIGHTLY_NEEDS_SHA))?;
            check_build_sha(sha)?;
            suffix.push_str(&format!(
                "-nightly.{}-g{}",
                date.compact(),
                sha[..8].to_ascii_lowercase()
            ));
        }
    }
    push_unsafe_suffixes(profile, &mut suffix)?;
    Ok((stable, suffix))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> ReleaseVersion {
        s.parse().unwrap()
    }

    fn date(s: &str) -> Date {
        s.parse().unwrap()
    }

    #[test]
    fn parse_and_display() {
        assert_eq!(v("2026.10.1").to_string(), "2026.10.1");
        assert_eq!(v("2026.01.12-beta.3").to_string(), "2026.01.12-beta.3");
        for bad in [
            "2026.1.1",
            "2026.13.1",
            "2026.10.0",
            "2026.10.01",
            "2026.10.1-beta.0",
            "2026.10.1-rc.1",
            "26.10.1",
            "2026.10",
            "2026.10.1.1",
            "",
        ] {
            assert!(
                bad.parse::<ReleaseVersion>().is_err(),
                "{bad} should be rejected"
            );
        }
        assert_eq!(
            "nightly.20261023"
                .parse::<ProductVersion>()
                .unwrap()
                .to_string(),
            "nightly.20261023"
        );
        assert!("nightly.20261332".parse::<ProductVersion>().is_err());
        assert!("2026-02-29".parse::<Date>().is_err());
        assert!("2028-02-29".parse::<Date>().is_ok());
    }

    #[test]
    fn ordering() {
        let mut versions = [
            v("2026.11.1"),
            v("2026.10.2"),
            v("2026.10.1"),
            v("2026.10.1-beta.2"),
            v("2026.10.1-beta.1"),
            v("2026.10.10"),
        ];
        versions.sort();
        let sorted: Vec<String> = versions.iter().map(ToString::to_string).collect();
        assert_eq!(
            sorted,
            [
                "2026.10.1-beta.1",
                "2026.10.1-beta.2",
                "2026.10.1",
                "2026.10.2",
                "2026.10.10",
                "2026.11.1"
            ]
        );
    }

    #[test]
    fn next_without_history() {
        let today = date("2026-10-23");
        assert_eq!(
            next_version(&[], Channel::Stable, today).to_string(),
            "2026.10.1"
        );
        assert_eq!(
            next_version(&[], Channel::Beta, today).to_string(),
            "2026.10.1-beta.1"
        );
        assert_eq!(
            next_version(&[], Channel::Nightly, today).to_string(),
            "nightly.20261023"
        );
    }

    #[test]
    fn next_with_history() {
        let released = [v("2026.10.1-beta.1"), v("2026.10.1-beta.2")];
        let today = date("2026-10-23");
        assert_eq!(
            next_version(&released, Channel::Stable, today).to_string(),
            "2026.10.1"
        );
        assert_eq!(
            next_version(&released, Channel::Beta, today).to_string(),
            "2026.10.1-beta.3"
        );

        let released = [v("2026.10.1-beta.1"), v("2026.10.1"), v("2026.10.2")];
        assert_eq!(
            next_version(&released, Channel::Stable, today).to_string(),
            "2026.10.3"
        );
        assert_eq!(
            next_version(&released, Channel::Beta, today).to_string(),
            "2026.10.3-beta.1"
        );
    }

    #[test]
    fn next_across_months() {
        let released = [v("2026.10.1"), v("2026.10.2"), v("2026.10.3-beta.1")];
        let november = date("2026-11-02");
        assert_eq!(
            next_version(&released, Channel::Stable, november).to_string(),
            "2026.11.1"
        );
        assert_eq!(
            next_version(&released, Channel::Beta, november).to_string(),
            "2026.11.1-beta.1"
        );
        let january = date("2027-01-01");
        assert_eq!(
            next_version(&released, Channel::Stable, january).to_string(),
            "2027.01.1"
        );
    }

    const SOURCE: &str = r#"
id = "android14-6.1"
flavor = "gki"
kernel = "6.1"
arch = "arm64"
[repo]
kind = "git"
url = "https://android.googlesource.com/kernel/common"
branch = "android14-6.1"
[layout]
constants = { file = "build.config.constants", format = "shell" }
defconfig = "arch/arm64/configs/gki_defconfig"
[kmi]
branch = "android14-6.1"
generation = 11
[toolchain]
clang = "r487747c"
rust = "none"
prebuilts_ref = "main-kernel-build-2023"
components = ["clang"]
[build]
targets = ["Image"]
image = "arch/arm64/boot/Image"
"#;

    fn source(flavor: &str, generation: &str) -> Source {
        let text = SOURCE
            .replace("flavor = \"gki\"", &format!("flavor = \"{flavor}\""))
            .replace("generation = 11", &format!("generation = {generation}"));
        toml::from_str(&text).unwrap()
    }

    fn profile(extra: &str) -> Profile {
        toml::from_str(&format!(
            "name = \"p\"\nsource = \"android14-6.1\"\n{extra}"
        ))
        .unwrap()
    }

    fn uname(
        profile: &Profile,
        source: &Source,
        version: &str,
        kernel: Option<&str>,
        sha: Option<&str>,
    ) -> Result<Uname, ConfigError> {
        compute_uname(&UnameRequest {
            profile,
            source,
            name: "lunar",
            version: version.parse().unwrap(),
            kernel_version: kernel,
            build_sha: sha,
            tree_generation: None,
            channel: None,
        })
    }

    #[test]
    fn uname_lunar() {
        let result = uname(
            &profile(""),
            &source("gki", "11"),
            "2026.10.1",
            Some("6.1.141"),
            None,
        )
        .unwrap();
        assert_eq!(result.suffix, "-android14-11-lunar-2026.10.1");
        assert_eq!(
            result.release.as_deref(),
            Some("6.1.141-android14-11-lunar-2026.10.1")
        );
        assert_eq!(
            result.config["CONFIG_LOCALVERSION"],
            "\"-android14-11-lunar\""
        );
        assert_eq!(result.config["CONFIG_LOCALVERSION_AUTO"], "n");
        assert_eq!(result.make_vars["LOCALVERSION"], "-2026.10.1");

        let beta = uname(
            &profile(""),
            &source("gki", "11"),
            "2026.10.2-beta.1",
            None,
            None,
        )
        .unwrap();
        assert_eq!(beta.suffix, "-android14-11-lunar-2026.10.2-beta.1");
        assert_eq!(beta.release, None);
    }

    #[test]
    fn uname_ogki_and_forceload() {
        let ogki = uname(&profile(""), &source("ogki", "11"), "2026.10.1", None, None).unwrap();
        assert_eq!(ogki.suffix, "-android14-11-lunar-ogki-2026.10.1");

        let mut forced = profile("[unsafe]\nforce_module_load = true\n");
        crate::plugin::keys::check_profile_with(
            &mut forced,
            &crate::plugin::keys::tests::force_load_registry(),
        )
        .unwrap();
        let result = uname(&forced, &source("ogki", "11"), "2026.10.1", None, None).unwrap();
        assert_eq!(
            result.suffix,
            "-android14-11-lunar-ogki-2026.10.1-forceload"
        );
        assert_eq!(
            result.config["CONFIG_LOCALVERSION"],
            "\"-android14-11-lunar-ogki\""
        );
        assert_eq!(result.make_vars["LOCALVERSION"], "-2026.10.1-forceload");
    }

    #[test]
    fn uname_nightly() {
        let result = uname(
            &profile(""),
            &source("gki", "11"),
            "nightly.20261023",
            Some("6.1.141"),
            Some("1A2B3C4D5E6F7788"),
        )
        .unwrap();
        assert_eq!(
            result.suffix,
            "-android14-11-lunar-nightly.20261023-g1a2b3c4d"
        );
        // Only the stable part is in .config, so another commit or day keeps
        // every object's input the same.
        assert_eq!(
            result.config["CONFIG_LOCALVERSION"],
            "\"-android14-11-lunar\""
        );
        assert_eq!(
            result.make_vars["LOCALVERSION"],
            "-nightly.20261023-g1a2b3c4d"
        );
        assert!(
            uname(
                &profile(""),
                &source("gki", "11"),
                "nightly.20261023",
                None,
                None
            )
            .is_err()
        );
        assert!(
            uname(
                &profile(""),
                &source("gki", "11"),
                "nightly.20261023",
                None,
                Some("1a2b")
            )
            .is_err()
        );
    }

    #[test]
    fn uname_stock() {
        let stock =
            profile("uname = { stock = \"android15-8-g29d86c5fc9dd-abogki428889875-4k\" }\n");
        let result = uname(
            &stock,
            &source("gki", "11"),
            "2026.10.1",
            Some("6.6.66"),
            None,
        )
        .unwrap();
        assert_eq!(result.mode, "stock");
        assert_eq!(
            result.config["CONFIG_LOCALVERSION"],
            "\"-android15-8-g29d86c5fc9dd-abogki428889875-4k\""
        );
        assert_eq!(result.make_vars["LOCALVERSION"], "");
        assert_eq!(
            result.release.as_deref(),
            Some("6.6.66-android15-8-g29d86c5fc9dd-abogki428889875-4k")
        );
        // The stock string has no room for an unsafe key's suffix.
        let mut forced =
            profile("uname = { stock = \"abc\" }\n[unsafe]\nforce_module_load = true\n");
        crate::plugin::keys::check_profile_with(
            &mut forced,
            &crate::plugin::keys::tests::force_load_registry(),
        )
        .unwrap();
        let err = uname(
            &forced,
            &source("gki", "11"),
            "2026.10.1",
            Some("6.6.66"),
            None,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains(
                "cannot carry the suffix of the unsafe key(s) it turns on: force_module_load"
            ),
            "{err}"
        );
    }

    #[test]
    fn uname_too_long() {
        let long = "x".repeat(60);
        let stock = profile(&format!("uname = {{ stock = \"{long}\" }}\n"));
        let err = uname(
            &stock,
            &source("gki", "11"),
            "2026.10.1",
            Some("6.1.141"),
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("longer than the 64"), "{err}");
        assert!(uname(&stock, &source("gki", "11"), "2026.10.1", None, None).is_err());

        let fits = profile(&format!("uname = {{ stock = \"{}\" }}\n", "x".repeat(56)));
        assert_eq!(
            uname(
                &fits,
                &source("gki", "11"),
                "2026.10.1",
                Some("6.1.141"),
                None
            )
            .unwrap()
            .length,
            64
        );
    }

    #[test]
    fn uname_tree_generation() {
        let tree_source = source("gki", "\"tree\"");
        assert!(uname(&profile(""), &tree_source, "2026.10.1", None, None).is_err());
        let result = compute_uname(&UnameRequest {
            profile: &profile(""),
            source: &tree_source,
            name: "lunar",
            version: "2026.10.1".parse().unwrap(),
            kernel_version: None,
            build_sha: None,
            tree_generation: Some(11),
            channel: None,
        })
        .unwrap();
        assert_eq!(result.suffix, "-android14-11-lunar-2026.10.1");
    }

    #[test]
    fn the_lunar_suffix_names_the_release() {
        let request = |profile: &Profile, flavor: &str| {
            compute_uname(&UnameRequest {
                profile,
                source: &source(flavor, "11"),
                name: "acme",
                version: "2026.10.1".parse().unwrap(),
                kernel_version: None,
                build_sha: None,
                tree_generation: None,
                channel: None,
            })
            .unwrap()
        };
        assert_eq!(
            request(&profile(""), "gki").suffix,
            "-android14-11-acme-2026.10.1"
        );
        assert_eq!(
            request(&profile(""), "ogki").suffix,
            "-android14-11-acme-ogki-2026.10.1"
        );
    }

    #[test]
    fn a_nightly_without_a_sha_gets_the_hint_of_its_entry_point() {
        let err = compute_uname(&UnameRequest {
            profile: &profile(""),
            source: &source("gki", "11"),
            name: "lunar",
            version: ProductVersion::Nightly(date("2026-12-02")),
            kernel_version: None,
            build_sha: None,
            tree_generation: None,
            channel: None,
        })
        .unwrap_err();
        assert_eq!(err.to_string(), NIGHTLY_NEEDS_SHA);
        assert_eq!(err.details.hint, None);
        let hinted = hint_missing_sha(err, BUILD_SHA_HINT);
        assert_eq!(hinted.details.hint.as_deref(), Some(BUILD_SHA_HINT));
        // Another error keeps its own hint, or none.
        let other = hint_missing_sha(ConfigError::new("x"), BUILD_SHA_HINT);
        assert_eq!(other.details.hint, None);
    }

    #[test]
    fn day_and_month_arithmetic() {
        let date: Date = "2024-02-29".parse().unwrap();
        assert_eq!(Date::from_days(date.to_days()), date);
        assert_eq!(Date::from_days(0).to_string(), "1970-01-01");
        assert_eq!(date.add_days(1).to_string(), "2024-03-01");
        assert_eq!(date.add_days(-60).to_string(), "2023-12-31");
        assert_eq!(date.add_months(12).to_string(), "2025-02-28");
        let end: Date = "2026-08-31".parse().unwrap();
        assert_eq!(end.add_months(6).to_string(), "2027-02-28");
        assert_eq!(end.add_months(0), end);
        for days in [-1, 0, 1, 20_000, 2_000_000] {
            assert_eq!(Date::from_days(days).to_days(), days);
        }
    }

    #[test]
    fn today_is_plausible() {
        let today = Date::today_utc();
        assert!(today.year >= 2024);
        assert_eq!(Date::from_days(0), date("1970-01-01"));
        assert_eq!(Date::from_days(20_749), date("2026-10-23"));
    }
}
