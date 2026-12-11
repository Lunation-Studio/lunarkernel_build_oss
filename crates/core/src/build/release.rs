// SPDX-License-Identifier: Apache-2.0
//! Release channels (`[release] channels` in `lunar.toml`): which channel a
//! build is for, the part of `uname -r` that the channel's template gives,
//! and the checks of a channel. The KMI prefix (`-android17-5`) is fixed by
//! the tool and is not part of a template.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::build::index::VendorIndex;
use crate::build::vendor;
use crate::config::{ChannelSpec, Flavor, Profile, Release, Source};
use crate::infra::error::{ConfigError, ErrorDetails, ErrorExt};
use crate::infra::home::Home;
use crate::infra::remote::Fetcher;
use crate::infra::report::EXIT_FAILURE;
use crate::source::system_toolchain::Origin;
use crate::source::version::{Date, ProductVersion};

/// The channel of a build that names none.
pub const DEFAULT_CHANNEL: &str = "nightly";

/// How many hex digits of the build repository's commit `{commit}` takes.
pub const COMMIT_LEN: usize = 8;

const UNAME_CHARS: &str = "letters, digits, '.', '_', '+' and '-'";

/// A placeholder of a channel template.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placeholder {
    /// `[release] name` of the profile, otherwise of `lunar.toml`, with
    /// `-ogki` for an ogki build.
    Name,
    /// The ISO week-numbering year, two digits.
    Yy,
    /// The ISO week, two digits.
    Ww,
    /// The build of the channel in this ISO week: a..z, then aa, ab, ...
    X,
    /// The UTC date as `yymmdd`.
    Yymmdd,
    /// The build of the channel on this day, from 1, counted from the tags
    /// of the release line's public repository.
    N,
    /// The first digits of the build repository's commit.
    Commit,
}

const PLACEHOLDERS: [(&str, Placeholder); 7] = [
    ("name", Placeholder::Name),
    ("yy", Placeholder::Yy),
    ("ww", Placeholder::Ww),
    ("x", Placeholder::X),
    ("yymmdd", Placeholder::Yymmdd),
    ("n", Placeholder::N),
    ("commit", Placeholder::Commit),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    Text(String),
    Value(Placeholder),
}

/// A character `uname -r` may contain: what the kernel's own release
/// strings use, and safe in `/lib/modules/<release>` and C string literals.
pub fn is_uname_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-')
}

/// Splits a channel template into text and placeholders.
pub fn parse_template(template: &str) -> Result<Vec<Segment>, String> {
    if template.is_empty() {
        return Err("the template is empty".to_string());
    }
    let mut segments = Vec::new();
    let mut text = String::new();
    let mut rest = template;
    while let Some(c) = rest.chars().next() {
        match c {
            '{' => {
                let Some(end) = rest.find('}') else {
                    return Err(format!("unclosed '{{' in {template:?}"));
                };
                let name = &rest[1..end];
                let Some((_, placeholder)) = PLACEHOLDERS.iter().find(|(n, _)| *n == name) else {
                    let known: Vec<String> = PLACEHOLDERS
                        .iter()
                        .map(|(n, _)| format!("{{{n}}}"))
                        .collect();
                    return Err(format!(
                        "unknown placeholder {{{name}}} in {template:?} (known: {})",
                        known.join(" ")
                    ));
                };
                if !text.is_empty() {
                    segments.push(Segment::Text(std::mem::take(&mut text)));
                }
                segments.push(Segment::Value(*placeholder));
                rest = &rest[end + 1..];
            }
            '}' => return Err(format!("'}}' without '{{' in {template:?}")),
            _ => {
                if !is_uname_char(c) {
                    return Err(format!(
                        "{c:?} in {template:?} is not allowed in uname -r (only {UNAME_CHARS})"
                    ));
                }
                text.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    if !text.is_empty() {
        segments.push(Segment::Text(text));
    }
    Ok(segments)
}

/// The problem of a `{name}` (`[release] name` of `lunar.toml` or of a
/// profile), if any.
pub(crate) fn name_problem(name: &str) -> Option<String> {
    (!name.starts_with(|c: char| c.is_ascii_alphanumeric()) || !name.chars().all(is_uname_char))
        .then(|| {
            format!(
                "release.name {name:?} must start with a letter or digit and hold only {UNAME_CHARS}"
            )
        })
}

/// The problems of `[release] name` and `[release] channels`.
pub(crate) fn config_problems(release: &Release) -> Vec<String> {
    let mut problems = Vec::new();
    problems.extend(name_problem(&release.name));
    if let Some(channels) = &release.channels {
        if channels.is_empty() {
            problems
                .push("release.channels is empty; remove it for the built-in channels".to_string());
        }
        for (name, spec) in channels {
            if !is_channel_name(name) {
                problems.push(format!(
                    "release.channels: channel name {name:?} must be lower-case letters, digits and '-', starting with a letter"
                ));
            }
            if let Err(err) = check_template(&spec.uname) {
                problems.push(format!("release.channels.{name}.uname: {err}"));
            }
        }
        if !channels.is_empty() && !channels.contains_key(DEFAULT_CHANNEL) {
            problems.push(format!(
                "release.channels has no {DEFAULT_CHANNEL:?} channel, which a build without --channel uses"
            ));
        }
    }
    problems
}

/// [`parse_template`] with the rules of a whole template: it starts with a
/// letter, a digit or a placeholder, and `{n}` is followed by text or ends
/// it (a placeholder right after `{n}` would run into its digits).
pub fn check_template(template: &str) -> Result<Vec<Segment>, String> {
    let segments = parse_template(template)?;
    if let Some(Segment::Text(text)) = segments.first()
        && !text.starts_with(|c: char| c.is_ascii_alphanumeric())
    {
        return Err(format!(
            "{template:?} must start with a letter, a digit or a placeholder"
        ));
    }
    for pair in segments.windows(2) {
        if let [Segment::Value(Placeholder::N), Segment::Value(_)] = pair {
            return Err(format!(
                "{{n}} in {template:?} must be followed by text or end the template"
            ));
        }
    }
    Ok(segments)
}

fn is_channel_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// The ISO 8601 week-numbering year and week of `date`.
pub fn iso_week(date: Date) -> (u16, u8) {
    let days = date.to_days();
    // 1970-01-01 was a Thursday; Monday is 1.
    let weekday = (days + 3).rem_euclid(7) + 1;
    let thursday = Date::from_days(days + 4 - weekday);
    let jan1 = Date {
        year: thursday.year,
        month: 1,
        day: 1,
    };
    let week = (thursday.to_days() - jan1.to_days()) / 7 + 1;
    (thursday.year, u8::try_from(week).unwrap_or(0))
}

/// `{x}` of the `count`th build (from 1): a..z, aa..az, ba, ... zz, aaa.
pub fn week_letters(count: u32) -> String {
    let mut n = count.max(1);
    let mut letters = Vec::new();
    while n > 0 {
        n -= 1;
        letters.push(char::from(b'a' + u8::try_from(n % 26).unwrap_or(0)));
        n /= 26;
    }
    letters.iter().rev().collect()
}

/// The channel a build selects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SelectedChannel {
    pub name: String,
    pub external: bool,
    pub template: String,
}

/// Looks up `name` (the default channel when `None`) in the channels of
/// `release`.
pub fn select(release: &Release, name: Option<&str>, profile: &str) -> Result<SelectedChannel> {
    let channels = release.channels();
    let name = name.unwrap_or(DEFAULT_CHANNEL);
    match channels.get(name) {
        Some(ChannelSpec { uname, external }) => Ok(SelectedChannel {
            name: name.to_string(),
            external: *external,
            template: uname.clone(),
        }),
        None => {
            let known: Vec<&str> = channels.keys().map(String::as_str).collect();
            Err(ConfigError::new(format!(
                "unknown release channel {name:?}; lunar.toml has {}",
                known.join(", ")
            ))
            .with_code("release.unknown_channel")
            .with_hint(
                "pick a channel of [release] channels in lunar.toml (without --channel: nightly)",
            )
            .with_next(format!(
                "lunar build {profile} --plan --channel {}",
                if channels.contains_key(DEFAULT_CHANNEL) {
                    DEFAULT_CHANNEL
                } else {
                    known.first().copied().unwrap_or(DEFAULT_CHANNEL)
                }
            ))
            .into())
        }
    }
}

/// `--day-number` only gives `{n}`, so a channel whose template has no `{n}`
/// refuses it rather than ignore it.
fn check_day_number(
    channel: &SelectedChannel,
    day_number: Option<u32>,
    profile: &str,
) -> Result<()> {
    let Some(day_number) = day_number else {
        return Ok(());
    };
    // A template that does not parse is reported when it is rendered.
    let Ok(segments) = parse_template(&channel.template) else {
        return Ok(());
    };
    if segments.contains(&Segment::Value(Placeholder::N)) {
        return Ok(());
    }
    Err(ConfigError::new(format!(
        "--day-number {day_number} gives {{n}}, and the template of channel {} has no {{n}}: {:?}",
        channel.name, channel.template
    ))
    .with_code("release.day_number_unused")
    .with_hint("--day-number only applies to a channel whose template has {n}; leave it out for this channel")
    .with_next(format!(
        "lunar build {profile} --plan --channel {}",
        channel.name
    ))
    .into())
}

/// A private feature: its own visibility, otherwise its vendor's, is
/// private.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PrivateFeature {
    pub id: String,
    pub vendor: String,
}

/// The release a build is for, as the command line chose it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseChoice<'a> {
    /// `--version`: the uname format of product versions.
    Version(ProductVersion),
    /// `--channel` (the default channel when `None`) and `--day-number`.
    Channel {
        name: Option<&'a str>,
        /// `{n}` as given, instead of counting the release tags.
        day_number: Option<u32>,
    },
}

impl ReleaseChoice<'_> {
    /// `--day-number`: `{n}` as given.
    pub fn day_number(&self) -> Option<u32> {
        match self {
            ReleaseChoice::Channel { day_number, .. } => *day_number,
            ReleaseChoice::Version(_) => None,
        }
    }
}

/// The release a build is for, resolved against `lunar.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Version(ProductVersion),
    Channel(SelectedChannel),
}

impl Target {
    pub fn resolve(release: &Release, choice: ReleaseChoice, profile: &str) -> Result<Self> {
        Ok(match choice {
            ReleaseChoice::Version(version) => Target::Version(version),
            ReleaseChoice::Channel { name, day_number } => {
                let channel = select(release, name, profile)?;
                check_day_number(&channel, day_number, profile)?;
                Target::Channel(channel)
            }
        })
    }

    pub fn channel(&self) -> Option<&SelectedChannel> {
        match self {
            Target::Channel(channel) => Some(channel),
            Target::Version(_) => None,
        }
    }

    /// Whether the build leaves the maintainers: a channel with `external =
    /// true`, or a release or beta version (`--version 2026.10.1`); a
    /// nightly version stays internal.
    pub fn external(&self) -> bool {
        match self {
            Target::Channel(channel) => channel.external,
            Target::Version(version) => matches!(version, ProductVersion::Release(_)),
        }
    }

    fn describe(&self) -> String {
        match self {
            Target::Channel(channel) => {
                format!("channel {} is external (external = true)", channel.name)
            }
            Target::Version(version) => format!("version {version} (--version) is a release"),
        }
    }
}

/// The gate of a build that leaves the maintainers: it refuses private
/// features (by [`VendorIndex::visibility_of`]). `ids` are the build's features; the build calls it
/// before rendering the uname and again with the planned features, `lunar
/// build --plan` with the planned features.
pub fn gate<'a>(
    target: &Target,
    index: &VendorIndex,
    ids: impl IntoIterator<Item = &'a str>,
    profile: &str,
) -> Result<()> {
    if !target.external() {
        return Ok(());
    }
    check_external(target, &vendor::private_features(index, ids), profile)
}

/// [`gate`] for features already known to be private.
pub fn check_external(target: &Target, private: &[PrivateFeature], profile: &str) -> Result<()> {
    if !target.external() || private.is_empty() {
        return Ok(());
    }
    let list: Vec<String> = private
        .iter()
        .map(|f| format!("{} (vendor {})", f.id, f.vendor))
        .collect();
    Err(ConfigError::new(format!(
        "{}, and profile {profile} selects {} private features: {}",
        target.describe(),
        private.len(),
        list.join(", ")
    ))
    .with_code("release.private_features")
    .with_hint(
        "build this profile for a channel without external = true, or leave these features out of it; the check goes by the visibility of each feature (its own, otherwise its vendor's)",
    )
    .with_next(format!("lunar build {profile} --plan --channel {DEFAULT_CHANNEL}"))
    .with_next("lunar vendor show")
    .into())
}

/// The gate of a build that leaves the maintainers against the tool pin:
/// it refuses a build that went ahead with `--allow-tool-mismatch`.
pub fn check_tool(target: &Target, tool: &crate::tool::ToolRecord) -> Result<()> {
    if !target.external() || !tool.mismatch {
        return Ok(());
    }
    Err(ConfigError::new(format!(
        "{}, and this lunar ({} at {}) is not the one lunar.lock [lunar] pins \
         (--allow-tool-mismatch)",
        target.describe(),
        tool.identity.version,
        tool.identity.describe()
    ))
    .with_code("lock.tool_mismatch")
    .with_hint(
        "build with the lunar that lunar.lock pins, or pin this one with `lunar lock --tool`; --allow-tool-mismatch is only for builds that stay with the maintainers",
    )
    .with_next("lunar lock --tool")
    .into())
}

/// The gate of a build with the host's own compilers (`--toolchain
/// system`): only builds that stay with the maintainers may use them, since
/// a release must be built with the toolchain the source pins.
pub fn check_toolchain(target: &Target, origin: Origin) -> Result<()> {
    if !target.external() || origin == Origin::Lock {
        return Ok(());
    }
    Err(ConfigError::new(format!(
        "{}, and --toolchain system builds with the host's compilers instead of the ones lunar.lock pins",
        target.describe()
    ))
    .with_code("toolchain.system_external")
    .with_hint(
        "build releases with the pinned toolchain (leave out --toolchain system); the system toolchain is only for builds that stay with the maintainers",
    )
    .into())
}

/// The weekly build count of a channel in `LUNAR_HOME`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WeekCount {
    pub channel: String,
    pub year: u16,
    pub week: u8,
    /// The number of this build in the week, from 1.
    pub value: u32,
}

impl WeekCount {
    fn path(&self) -> PathBuf {
        counter_path(&self.channel, self.year, self.week)
    }
}

fn counter_path(channel: &str, year: u16, week: u8) -> PathBuf {
    PathBuf::from("counters")
        .join(channel)
        .join(format!("{year:04}-w{week:02}"))
}

fn read_count(home: &Home, path: &std::path::Path) -> Result<u32> {
    match home.read_to_string(path)? {
        None => Ok(0),
        // An empty file is not a count of zero: the count is written whole
        // and synced before it replaces the old file, so an empty file means
        // something else wrote it, and taking it as zero would reuse names.
        Some(text) => text.trim().parse::<u32>().map_err(|_| {
            let full = home.root().join(path);
            ConfigError::new(format!(
                "{}: expected the number of builds, found {:?}",
                full.display(),
                text.trim()
            ))
            .with_code("release.counter_invalid")
            .with_hint("the file counts the successful builds of a channel in one ISO week; write the right number into it, or delete it to start the week again from a")
            .with_next(format!("rm {}", full.display()))
            .into()
        }),
    }
}

/// The weekly count the next build of `channel` takes on `date`.
pub fn next_week_count(home: &Home, channel: &str, date: Date) -> Result<WeekCount> {
    let (year, week) = iso_week(date);
    let stored = read_count(home, &counter_path(channel, year, week))?;
    Ok(WeekCount {
        channel: channel.to_string(),
        year,
        week,
        value: stored.saturating_add(1),
    })
}

/// Records that the build counted as `count` succeeded. A count only goes
/// up, so a parallel build that finished later never lowers it.
pub fn record_week_count(home: &Home, count: &WeekCount) -> Result<()> {
    let path = count.path();
    let full = home.join(&path)?;
    let dir = full
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default();
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    // Two builds that finish together must not both read the old count and
    // write it back: hold the lock from the read to the rename.
    let _lock = CountLock::acquire(&full)?;
    let stored = read_count(home, &path)?;
    if count.value > stored {
        write_synced(&full, &format!("{}\n", count.value))
            .with_context(|| format!("cannot record the build count in {}", full.display()))?;
    }
    Ok(())
}

/// Write `text` to a new file next to `path`, sync it, rename it over `path`
/// and sync the directory: a reader never sees a truncated count, and after a
/// crash the file holds either the old count or the new one.
fn write_synced(path: &std::path::Path, text: &str) -> Result<()> {
    use std::io::Write;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("count");
    let tmp = path.with_file_name(format!("{name}.{}.tmp", std::process::id()));
    let written = std::fs::File::create(&tmp).and_then(|mut file| {
        file.write_all(text.as_bytes())?;
        file.sync_all()
    });
    if let Err(err) = written.and_then(|_| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    if let Some(dir) = path.parent() {
        std::fs::File::open(dir).and_then(|dir| dir.sync_all())?;
    }
    Ok(())
}

/// A lock file next to a count, created exclusively and removed on drop.
/// std has no portable file lock on the supported toolchain, so the lock is
/// the existence of `<count>.lock`; one left by a killed build is taken over
/// once it is older than [`CountLock::STALE`].
struct CountLock {
    path: PathBuf,
}

impl CountLock {
    const STALE: std::time::Duration = std::time::Duration::from_secs(30);
    const WAIT: std::time::Duration = std::time::Duration::from_secs(10);
    const POLL: std::time::Duration = std::time::Duration::from_millis(20);

    fn acquire(count: &std::path::Path) -> Result<Self> {
        let name = count
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("count");
        let path = count.with_file_name(format!("{name}.lock"));
        let start = std::time::Instant::now();
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(_) => return Ok(Self { path }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(err).with_context(|| format!("cannot create {}", path.display()));
                }
            }
            let age = std::fs::metadata(&path)
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|time| time.elapsed().ok());
            if age.is_some_and(|age| age > Self::STALE) {
                let _ = std::fs::remove_file(&path);
                continue;
            }
            if start.elapsed() > Self::WAIT {
                anyhow::bail!(
                    "another build holds {} (delete it if no build is running)",
                    path.display()
                );
            }
            std::thread::sleep(Self::POLL);
        }
    }
}

impl Drop for CountLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// [`record_week_count`] after a build: the build has already succeeded, so
/// a count that cannot be recorded is a warning, not an error.
pub fn record_after_build(home: &Home, rendered: &Rendered, built_image: bool) -> Option<String> {
    let week = rendered.week.as_ref().filter(|_| built_image)?;
    record_week_count(home, week).err().map(|err| {
        format!(
            "the weekly build count {{x}} of channel {} was not recorded, so the next build may take the same uname: {err:#}",
            week.channel
        )
    })
}

/// The ls-remote pattern of the tags that `{n}` reads after `prefix`.
pub fn tag_pattern(prefix: &str) -> String {
    format!("{prefix}*")
}

/// The `{n}` that follows the tags of `tags`: one more than the highest
/// number that follows `prefix` and is followed by `suffix` (or by the end
/// of the tag or a character that is no digit when `suffix` is empty).
///
/// Release tags are named `<uname -r after the KMI prefix>/<source id>`, and
/// the template renders that part from its start, so `prefix` must start the
/// tag. The tags of every source count: `{n}` numbers the builds of the
/// channel on that day.
pub fn next_day_number(tags: &[String], prefix: &str, suffix: &str) -> u32 {
    let mut highest = 0;
    for tag in tags {
        let Some(after) = tag.strip_prefix(prefix) else {
            continue;
        };
        let digits = after.len() - after.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        let ends = suffix.is_empty() || after[digits..].starts_with(suffix);
        if ends && let Ok(n) = after[..digits].parse::<u32>() {
            highest = highest.max(n);
        }
    }
    highest.saturating_add(1)
}

/// What a channel template is rendered from.
pub struct RenderInput<'a> {
    pub project_release: &'a Release,
    pub home: &'a Home,
    pub fetcher: &'a dyn Fetcher,
    pub profile: &'a Profile,
    pub source: &'a Source,
    pub channel: &'a SelectedChannel,
    pub date: Date,
    /// The build repository's commit (`None` outside a git work tree).
    pub commit: Option<&'a str>,
    /// `--day-number`: `{n}` as given, and the release tags are not read.
    pub day_number: Option<u32>,
}

/// A rendered channel template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    /// The template's text: `uname -r` after the KMI prefix and its `-`,
    /// before `-forceload`.
    pub text: String,
    /// The weekly count `{x}` took; record it when the build succeeds.
    pub week: Option<WeekCount>,
}

/// The public repository whose tags `{n}` counts.
pub fn public_repo_url(release: &Release, flavor: Flavor) -> String {
    format!("https://github.com/{}", release.line(flavor).public_repo)
}

/// Renders the channel's template for a build of `profile`. A profile with
/// `uname = { stock = ... }` keeps the stock `uname -r`; the rendered text is
/// still its version.
pub fn render(input: &RenderInput) -> Result<Rendered> {
    let segments = check_template(&input.channel.template).map_err(|err| {
        anyhow::Error::from(
            ConfigError::new(format!(
                "release.channels.{}.uname: {err}",
                input.channel.name
            ))
            .with_code("release.template_invalid")
            .with_hint("write the template with only the placeholders listed in docs/en/reference/versions.md")
            .with_next("lunar check --all --only profiles"),
        )
    })?;
    let flavor = input.profile.effective_flavor(input.source);
    let mut name = input
        .profile
        .release_name(input.project_release)
        .to_string();
    if flavor == Flavor::Ogki {
        name.push_str("-ogki");
    }
    let (year, week) = iso_week(input.date);
    let mut text = String::new();
    let mut week_count = None;
    for (index, segment) in segments.iter().enumerate() {
        match segment {
            Segment::Text(literal) => text.push_str(literal),
            Segment::Value(Placeholder::Name) => text.push_str(&name),
            Segment::Value(Placeholder::Yy) => text.push_str(&format!("{:02}", year % 100)),
            Segment::Value(Placeholder::Ww) => text.push_str(&format!("{week:02}")),
            Segment::Value(Placeholder::Yymmdd) => text.push_str(&format!(
                "{:02}{:02}{:02}",
                input.date.year % 100,
                input.date.month,
                input.date.day
            )),
            Segment::Value(Placeholder::X) => {
                let count = match &week_count {
                    Some(count) => count,
                    None => week_count.insert(next_week_count(
                        input.home,
                        &input.channel.name,
                        input.date,
                    )?),
                };
                text.push_str(&week_letters(count.value));
            }
            Segment::Value(Placeholder::N) => {
                // --day-number: the tags are not read.
                if let Some(day_number) = input.day_number {
                    text.push_str(&day_number.to_string());
                    continue;
                }
                let suffix = match segments.get(index + 1) {
                    Some(Segment::Text(literal)) => literal.as_str(),
                    _ => "",
                };
                let url = public_repo_url(input.project_release, flavor);
                let pattern = tag_pattern(&text);
                let tags = input.fetcher.tags(&url, &pattern).map_err(|err| {
                    anyhow::Error::from(err).coded(
                        ErrorDetails::new("release.tags_unreachable")
                            .hint(format!(
                                "{{n}} of channel {} counts the release tags of {url}; it needs read access to that repository over the network, or give {{n}} with --day-number <N>",
                                input.channel.name
                            ))
                            .next(format!("git ls-remote --tags {url}"))
                            .next(format!(
                                "lunar build {} --plan --channel {DEFAULT_CHANNEL}",
                                input.profile.name
                            ))
                            .exit_code(EXIT_FAILURE),
                    )
                })?;
                text.push_str(&next_day_number(&tags, &text, suffix).to_string());
            }
            Segment::Value(Placeholder::Commit) => {
                let commit = input
                    .commit
                    .filter(|c| c.len() >= COMMIT_LEN && c.chars().all(|c| c.is_ascii_hexdigit()))
                    .ok_or_else(|| {
                        ConfigError::new(format!(
                            "{{commit}} of channel {} needs the commit of the project repository, which is not a git work tree with a commit",
                            input.channel.name
                        ))
                        .with_code("release.commit_unknown")
                        .with_hint("build from a git clone of the project repository")
                        .with_next("git rev-parse HEAD")
                    })?;
                text.push_str(&commit[..COMMIT_LEN].to_ascii_lowercase());
            }
        }
    }
    check_rendered(&input.channel.name, &text)?;
    Ok(Rendered {
        text,
        week: week_count,
    })
}

/// The rendered text may hold only the characters of `uname -r`.
fn check_rendered(channel: &str, text: &str) -> Result<(), ConfigError> {
    if let Some(bad) = text.chars().find(|c| !is_uname_char(*c)) {
        return Err(ConfigError::new(format!(
            "the uname of channel {channel} is {text:?}, and {bad:?} is not allowed in uname -r (only {UNAME_CHARS})"
        ))
        .with_code("release.uname_invalid")
        .with_hint("change the template, or [release] name in lunar.toml or in the profile")
        .with_next("lunar check --all --only profiles"));
    }
    Ok(())
}

/// The channel of a build and what its template gave: the `channel`
/// object of `lunar build --plan` and of `build.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChannelRecord {
    pub name: String,
    pub external: bool,
    pub template: String,
    /// The rendered template: `uname -r` after the KMI prefix (a profile
    /// with a stock uname keeps the stock string), and the build's version
    /// (`/sys/kernel/lunar/version`, `version` in `build.json`).
    pub uname: String,
}

impl ChannelRecord {
    pub fn new(channel: &SelectedChannel, rendered: &Rendered) -> Self {
        Self {
            name: channel.name.clone(),
            external: channel.external,
            template: channel.template.clone(),
            uname: rendered.text.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infra::error::error_report;
    use crate::infra::remote::FixtureFetcher;
    use crate::source::version::{ProductVersion, UnameRequest, compute_uname};

    const RELEASE: &str = r#"
gki = { package_prefix = "LunarKernel-GKI", public_repo = "o/gki" }
ogki = { package_prefix = "LunarKernel-OGKI", public_repo = "o/ogki", install_warning = "w" }
"#;

    const CHANNELS: &str = r#"
channels = {
  nightly = { uname = "{name}-nightly-{yy}w{ww}{x}-g{commit}" },
  nova = { external = true, uname = "{name}-nova-{yymmdd}.{n}-g{commit}" },
}
"#;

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

    const SHA: &str = "1A2B3C4D5E6F";

    /// `[release]` with `extra`, named `lunar` unless `extra` names it.
    fn release(extra: &str) -> Release {
        let name = if extra
            .lines()
            .any(|line| line.trim_start().starts_with("name ="))
        {
            ""
        } else {
            "name = \"lunar\"\n"
        };
        toml::from_str(&format!("{name}{extra}\n{RELEASE}")).unwrap()
    }

    fn source(flavor: &str) -> Source {
        toml::from_str(&SOURCE.replace("flavor = \"gki\"", &format!("flavor = \"{flavor}\"")))
            .unwrap()
    }

    fn profile(extra: &str) -> Profile {
        toml::from_str(&format!(
            "name = \"p\"\nsource = \"android14-6.1\"\n{extra}"
        ))
        .unwrap()
    }

    fn date(s: &str) -> Date {
        s.parse().unwrap()
    }

    fn scratch(name: &str) -> Home {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp/release-channel")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Home::new(dir)
    }

    fn channel(template: &str, external: bool) -> SelectedChannel {
        SelectedChannel {
            name: "c".to_string(),
            external,
            template: template.to_string(),
        }
    }

    struct Case {
        release: Release,
        home: Home,
        fetcher: FixtureFetcher,
        profile: Profile,
        source: Source,
        commit: Option<&'static str>,
        day_number: Option<u32>,
    }

    impl Case {
        fn new(name: &str) -> Self {
            Self {
                release: release(""),
                home: scratch(name),
                fetcher: FixtureFetcher::new(),
                profile: profile(""),
                source: source("gki"),
                commit: Some(SHA),
                day_number: None,
            }
        }

        fn render(&self, channel: &SelectedChannel, on: &str) -> Result<Rendered> {
            render(&RenderInput {
                project_release: &self.release,
                home: &self.home,
                fetcher: &self.fetcher,
                profile: &self.profile,
                source: &self.source,
                channel,
                date: date(on),
                commit: self.commit,
                day_number: self.day_number,
            })
        }

        fn text(&self, template: &str, on: &str) -> String {
            self.render(&channel(template, false), on).unwrap().text
        }
    }

    fn code(err: &anyhow::Error) -> &'static str {
        error_report(err).code
    }

    #[test]
    fn each_placeholder() {
        let case = Case::new("placeholders");
        let on = "2026-11-22";
        assert_eq!(case.text("{name}", on), "lunar");
        assert_eq!(case.text("{yy}", on), "26");
        assert_eq!(case.text("{ww}", on), "47");
        assert_eq!(case.text("w{ww}", "2026-01-05"), "w02");
        assert_eq!(case.text("{x}", on), "a");
        assert_eq!(case.text("{yymmdd}", on), "261122");
        assert_eq!(case.text("{yymmdd}", "2027-01-01"), "270101");
        assert_eq!(case.text("g{commit}", on), "g1a2b3c4d");
        let mut case = case;
        case.fetcher = FixtureFetcher::new().with_tags(
            "https://github.com/o/gki",
            vec![
                "lunar-nova-261122.1-g00000000/android14-6.1".to_string(),
                "lunar-nova-261122.2-g11111111/android14-6.1".to_string(),
                "lunar-nova-261121.7-g22222222/android14-6.1".to_string(),
                "lunar-plena-261122.9-g33333333/android14-6.1".to_string(),
            ],
        );
        assert_eq!(case.text("{name}.{n}", on), "lunar.1");
        assert_eq!(
            case.text("{name}-nova-{yymmdd}.{n}-g{commit}", on),
            "lunar-nova-261122.3-g1a2b3c4d"
        );
        assert_eq!(
            case.text("{name}-nightly-{yy}w{ww}{x}-g{commit}", on),
            "lunar-nightly-26w47a-g1a2b3c4d"
        );
        case.source = source("ogki");
        assert_eq!(case.text("{name}", on), "lunar-ogki");
        case.release = release("name = \"luna\"");
        case.source = source("gki");
        assert_eq!(case.text("{name}", on), "luna");
    }

    #[test]
    fn a_profile_names_its_release() {
        let mut case = Case::new("profile-name");
        case.release = release("name = \"luna\"");
        case.profile = profile("[release]\nname = \"selene\"\n");
        let nightly = channel("{name}-nightly-{x}", false);
        assert_eq!(
            case.render(&nightly, "2026-11-22").unwrap().text,
            "selene-nightly-a"
        );
        case.source = source("ogki");
        assert_eq!(
            case.render(&nightly, "2026-11-22").unwrap().text,
            "selene-ogki-nightly-a"
        );
        // A profile without [release] keeps the name of lunar.toml.
        case.profile = profile("");
        assert_eq!(case.text("{name}", "2026-11-22"), "luna-ogki");
    }

    #[test]
    fn iso_week_across_years() {
        assert_eq!(iso_week(date("2026-11-22")), (2026, 47));
        assert_eq!(iso_week(date("2026-11-23")), (2026, 48));
        assert_eq!(iso_week(date("2026-12-31")), (2026, 53));
        assert_eq!(iso_week(date("2027-01-01")), (2026, 53));
        assert_eq!(iso_week(date("2027-01-03")), (2026, 53));
        assert_eq!(iso_week(date("2027-01-04")), (2027, 1));
        assert_eq!(iso_week(date("2024-12-30")), (2025, 1));
        assert_eq!(iso_week(date("2021-01-03")), (2020, 53));
        assert_eq!(iso_week(date("2026-01-01")), (2026, 1));
        let case = Case::new("iso-week");
        assert_eq!(case.text("{yy}w{ww}", "2026-12-31"), "26w53");
        assert_eq!(case.text("{yy}w{ww}", "2027-01-01"), "26w53");
        assert_eq!(case.text("{yy}w{ww}", "2025-12-29"), "26w01");
        // {yymmdd} is the calendar date, not the week-numbering year.
        assert_eq!(case.text("{yymmdd}", "2025-12-29"), "251229");
    }

    #[test]
    fn week_letters_carry() {
        let letters: Vec<String> = [1, 2, 25, 26, 27, 28, 52, 53, 702, 703]
            .into_iter()
            .map(week_letters)
            .collect();
        assert_eq!(
            letters,
            ["a", "b", "y", "z", "aa", "ab", "az", "ba", "zz", "aaa"]
        );
    }

    #[test]
    fn week_count_rises_only_on_success() {
        let case = Case::new("week-count");
        let nightly = channel("{x}", false);
        let first = case.render(&nightly, "2026-11-22").unwrap();
        assert_eq!(first.text, "a");
        // Nothing recorded (a plan, or a failed build): the same letter again.
        let again = case.render(&nightly, "2026-11-22").unwrap();
        assert_eq!(again.text, "a");
        record_week_count(&case.home, first.week.as_ref().unwrap()).unwrap();
        let second = case.render(&nightly, "2026-11-20").unwrap();
        assert_eq!(second.text, "b");
        record_week_count(&case.home, second.week.as_ref().unwrap()).unwrap();
        // A build that took an older count and finished later does not lower it.
        record_week_count(&case.home, first.week.as_ref().unwrap()).unwrap();
        assert_eq!(case.text("{x}", "2026-11-22"), "c");
        // Counted per ISO week and per channel.
        assert_eq!(case.text("{x}", "2026-11-23"), "a");
        let other = SelectedChannel {
            name: "other".to_string(),
            ..nightly.clone()
        };
        assert_eq!(case.render(&other, "2026-11-22").unwrap().text, "a");
        // 26 builds in a week, then the 27th is aa.
        let count = WeekCount {
            value: 26,
            ..first.week.clone().unwrap()
        };
        record_week_count(&case.home, &count).unwrap();
        assert_eq!(case.text("{x}", "2026-11-22"), "aa");
        // The counter file the week uses.
        let path = case.home.root().join("counters/c/2026-w47");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "26\n");
        std::fs::write(&path, "many\n").unwrap();
        let err = case.render(&nightly, "2026-11-22").unwrap_err();
        assert_eq!(code(&err), "release.counter_invalid");
    }

    #[test]
    fn day_number_from_tags() {
        let tags = |list: &[&str]| -> Vec<String> { list.iter().map(|t| t.to_string()).collect() };
        assert_eq!(next_day_number(&[], "lunar-nova-261122.", "-g"), 1);
        assert_eq!(
            next_day_number(
                &tags(&["lunar-nova-261122.1-gaaaa", "lunar-nova-261122.10-gbbbb"]),
                "lunar-nova-261122.",
                "-g"
            ),
            11
        );
        // A number not followed by the template's next text does not count.
        assert_eq!(
            next_day_number(&tags(&["lunar-nova-261122.4x"]), "lunar-nova-261122.", "-g"),
            1
        );
        // The tags of every source count, named `<uname part>/<source id>`;
        // a tag that only holds the text elsewhere does not.
        assert_eq!(
            next_day_number(
                &tags(&[
                    "lunar-nova-261122.4-g1/android16-6.12",
                    "lunar-nova-261122.2-g2/android17-6.18",
                    "android17-6.18/lunar-nova-261122.9-g3",
                    "v/lunar-nova-261122.8",
                ]),
                "lunar-nova-261122.",
                "-g"
            ),
            5
        );
        assert_eq!(
            next_day_number(&tags(&["lunar-nova-261122.4"]), "lunar-nova-261122.", ""),
            5
        );
    }

    #[test]
    fn unreachable_tags_are_an_error() {
        let case = Case::new("tags-unreachable");
        let err = case
            .render(&channel("{name}-{n}", true), "2026-11-22")
            .unwrap_err();
        let report = error_report(&err);
        assert_eq!(report.code, "release.tags_unreachable");
        assert_eq!(report.exit_code, EXIT_FAILURE);
        assert!(
            report.next[0].contains("https://github.com/o/gki"),
            "{report:?}"
        );
    }

    use crate::infra::error::FetchError;
    use crate::infra::remote::{GitRef, TreeEntry};

    /// A fetcher that fails the test when anything reads the network.
    struct OfflineFetcher;

    impl Fetcher for OfflineFetcher {
        fn fetch(&self, repo: &str, _: &GitRef, _: &str) -> Result<String, FetchError> {
            panic!("fetch {repo}")
        }
        fn tags(&self, repo: &str, _: &str) -> Result<Vec<String>, FetchError> {
            panic!("tags {repo}")
        }
        fn resolve_ref(&self, repo: &str, _: &GitRef) -> Result<String, FetchError> {
            panic!("resolve_ref {repo}")
        }
        fn tree_entries(&self, repo: &str, _: &str, _: &str) -> Result<Vec<TreeEntry>, FetchError> {
            panic!("tree_entries {repo}")
        }
    }

    #[test]
    fn a_given_day_number_is_rendered_without_reading_tags() {
        let case = Case::new("day-number");
        let nova = select(&release(CHANNELS), Some("nova"), "p").unwrap();
        let rendered = render(&RenderInput {
            project_release: &case.release,
            home: &case.home,
            fetcher: &OfflineFetcher,
            profile: &case.profile,
            source: &case.source,
            channel: &nova,
            date: date("2026-11-22"),
            commit: case.commit,
            day_number: Some(3),
        })
        .unwrap();
        assert_eq!(rendered.text, "lunar-nova-261122.3-g1a2b3c4d");
        // Without it, {n} counts the tags, and an unreachable repository
        // names --day-number in the hint.
        let err = case.render(&nova, "2026-11-22").unwrap_err();
        let report = error_report(&err);
        assert_eq!(report.code, "release.tags_unreachable");
        assert!(
            report
                .hint
                .as_deref()
                .is_some_and(|hint| hint.contains("--day-number <N>")),
            "{report:?}"
        );
        assert_eq!(
            report.next,
            [
                "git ls-remote --tags https://github.com/o/gki",
                "lunar build p --plan --channel nightly",
            ]
        );
    }

    #[test]
    fn a_day_number_needs_n_in_the_template() {
        let configured = release(CHANNELS);
        let choice = |name, day_number| ReleaseChoice::Channel { name, day_number };
        let err = Target::resolve(&configured, choice(None, Some(3)), "p").unwrap_err();
        let report = error_report(&err);
        assert_eq!(report.code, "release.day_number_unused");
        assert_eq!(report.exit_code, crate::infra::report::EXIT_CONFIG);
        assert_eq!(report.next, ["lunar build p --plan --channel nightly"]);
        Target::resolve(&configured, choice(Some("nova"), Some(3)), "p").unwrap();
        Target::resolve(&configured, choice(None, None), "p").unwrap();
    }

    #[test]
    fn commit_digits_and_missing_commit() {
        let mut case = Case::new("commit");
        case.commit = Some("ABCDEF0123456789");
        assert_eq!(case.text("{commit}", "2026-11-22"), "abcdef01");
        case.commit = None;
        let err = case
            .render(&channel("{commit}", false), "2026-11-22")
            .unwrap_err();
        assert_eq!(code(&err), "release.commit_unknown");
        // A template without {commit} does not need it.
        assert_eq!(case.text("{name}", "2026-11-22"), "lunar");
    }

    #[test]
    fn stock_uname_keeps_the_stock_string() {
        let mut case = Case::new("stock");
        case.profile = profile("uname = { stock = \"android14-11-g1234\" }\n");
        // The template still gives the version of the build.
        let rendered = case
            .render(&channel("{name}-{x}", false), "2026-11-22")
            .unwrap();
        assert_eq!(rendered.text, "lunar-a");
        let source = source("gki");
        let uname = compute_uname(&UnameRequest {
            profile: &case.profile,
            source: &source,
            name: "lunar",
            version: ProductVersion::Nightly(date("2026-11-22")),
            kernel_version: Some("6.1.141"),
            build_sha: None,
            tree_generation: None,
            channel: Some(&rendered.text),
        })
        .unwrap();
        assert_eq!(uname.suffix, "-android14-11-g1234");
    }

    #[test]
    fn unknown_placeholders_and_bad_templates() {
        let err = parse_template("{name}-{foo}").unwrap_err();
        assert!(err.contains("unknown placeholder {foo}"), "{err}");
        assert!(err.contains("{commit}"), "{err}");
        for bad in [
            "",
            "{name",
            "name}",
            "{{name}}",
            "{}",
            "lunar nightly",
            "a/b",
            "{NAME}",
        ] {
            assert!(parse_template(bad).is_err(), "{bad:?} should be rejected");
        }
        assert_eq!(
            parse_template("{name}-{n}").unwrap(),
            [
                Segment::Value(Placeholder::Name),
                Segment::Text("-".to_string()),
                Segment::Value(Placeholder::N),
            ]
        );
        let release = release(
            "name = \"lu/nar\"\nchannels = { Bad = { uname = \"x\" }, ok = { uname = \"{name}-{foo}\" } }",
        );
        let problems = config_problems(&release);
        assert_eq!(problems.len(), 4, "{problems:?}");
        assert!(problems[0].starts_with("release.name"), "{problems:?}");
        assert!(problems[1].contains("\"Bad\""), "{problems:?}");
        assert!(
            problems[2].starts_with("release.channels.ok.uname: unknown placeholder {foo}"),
            "{problems:?}"
        );
        assert!(config_problems(&self::release(CHANNELS)).is_empty());
        assert!(config_problems(&self::release("channels = {}")).len() == 1);
        // A template that skipped validation is still refused when rendered.
        let case = Case::new("bad-template");
        let err = case
            .render(&channel("{name}-{foo}", false), "2026-11-22")
            .unwrap_err();
        assert_eq!(code(&err), "release.template_invalid");
    }

    #[test]
    fn invalid_characters_after_rendering() {
        let mut case = Case::new("characters");
        case.release = release("name = \"lu nar\"");
        let err = case
            .render(&channel("{name}-nightly", false), "2026-11-22")
            .unwrap_err();
        assert_eq!(code(&err), "release.uname_invalid");
        assert!(err.to_string().contains("' '"), "{err}");
    }

    #[test]
    fn uname_of_a_channel() {
        let source = source("gki");
        let request = |profile: &Profile, channel: &str| {
            compute_uname(&UnameRequest {
                profile,
                source: &source,
                name: "lunar",
                version: ProductVersion::Nightly(date("2026-11-22")),
                kernel_version: Some("6.1.141"),
                build_sha: None,
                tree_generation: None,
                channel: Some(channel),
            })
        };
        let plain = profile("");
        let uname = request(&plain, "lunar-nightly-26w47a-g1a2b3c4d").unwrap();
        assert_eq!(
            uname.release.as_deref(),
            Some("6.1.141-android14-11-lunar-nightly-26w47a-g1a2b3c4d")
        );
        assert_eq!(uname.config["CONFIG_LOCALVERSION"], "\"-android14-11\"");
        assert_eq!(
            uname.make_vars["LOCALVERSION"],
            "-lunar-nightly-26w47a-g1a2b3c4d"
        );
        let mut forced = profile("[unsafe]\nforce_module_load = true\n");
        crate::plugin::keys::check_profile_with(
            &mut forced,
            &crate::plugin::keys::tests::force_load_registry(),
        )
        .unwrap();
        assert_eq!(
            request(&forced, "lunar-nova-261122.1-g1a2b3c4d")
                .unwrap()
                .suffix,
            "-android14-11-lunar-nova-261122.1-g1a2b3c4d-forceload"
        );
        // 64 characters fit, 65 do not.
        let fits = "x".repeat(64 - "6.1.141-android14-11-".len());
        assert_eq!(request(&plain, &fits).unwrap().length, 64);
        let err = request(&plain, &format!("{fits}y")).unwrap_err();
        assert_eq!(err.details.code, Some("release.uname_invalid"));
        assert!(err.to_string().contains("65 characters"), "{err}");
    }

    #[test]
    fn channel_selection() {
        // Without --channel: nightly. Without `channels`: stable, beta, nightly.
        let built_in = release("");
        let selected = select(&built_in, None, "p").unwrap();
        assert_eq!(selected.name, DEFAULT_CHANNEL);
        assert_eq!(selected.template, "{name}-nightly-{yy}w{ww}{x}-g{commit}");
        assert!(!selected.external);
        let names: Vec<String> = built_in.channels().into_keys().collect();
        assert_eq!(names, ["beta", "nightly", "stable"]);
        for name in ["stable", "beta"] {
            let selected = select(&built_in, Some(name), "p").unwrap();
            assert_eq!(
                selected.template,
                format!("{{name}}-{name}-{{yymmdd}}.{{n}}-g{{commit}}")
            );
            assert!(selected.external, "{name}");
        }
        let configured = release(CHANNELS);
        assert!(select(&configured, Some("nova"), "p").unwrap().external);
        let err = select(&configured, Some("stable"), "p").unwrap_err();
        let report = error_report(&err);
        assert_eq!(report.code, "release.unknown_channel");
        assert!(err.to_string().contains("nightly, nova"), "{err}");
        assert_eq!(report.next, ["lunar build p --plan --channel nightly"]);
    }

    #[test]
    fn external_targets_refuse_a_tool_mismatch() {
        let tool = |mismatch| crate::tool::ToolRecord {
            identity: crate::tool::Identity::from_build("0.1.0", "", ""),
            mismatch,
        };
        let nova = Target::Channel(channel("{name}", true));
        let err = check_tool(&nova, &tool(true)).unwrap_err();
        assert_eq!(code(&err), "lock.tool_mismatch");
        assert!(err.to_string().contains("channel c is external"), "{err}");
        check_tool(&nova, &tool(false)).unwrap();
        check_tool(&Target::Channel(channel("{name}", false)), &tool(true)).unwrap();
        let release = Target::Version("2026.10.1".parse().unwrap());
        assert!(check_tool(&release, &tool(true)).is_err());
    }

    #[test]
    fn external_targets_refuse_a_system_toolchain() {
        let nova = Target::Channel(channel("{name}", true));
        let err = check_toolchain(&nova, Origin::System).unwrap_err();
        assert_eq!(code(&err), "toolchain.system_external");
        assert!(err.to_string().contains("channel c is external"), "{err}");
        check_toolchain(&nova, Origin::Lock).unwrap();
        check_toolchain(&Target::Channel(channel("{name}", false)), Origin::System).unwrap();
        let release = Target::Version("2026.10.1".parse().unwrap());
        assert!(check_toolchain(&release, Origin::System).is_err());
        let nightly = Target::Version("nightly.20261202".parse().unwrap());
        check_toolchain(&nightly, Origin::System).unwrap();
    }

    #[test]
    fn external_channels_refuse_private_features() {
        let private = [PrivateFeature {
            id: "oems/x/b".to_string(),
            vendor: "lunar-x".to_string(),
        }];
        let nova = Target::Channel(channel("{name}", true));
        let err = check_external(&nova, &private, "p").unwrap_err();
        assert_eq!(code(&err), "release.private_features");
        assert!(
            err.to_string().contains("oems/x/b (vendor lunar-x)"),
            "{err}"
        );
        check_external(&Target::Channel(channel("{name}", false)), &private, "p").unwrap();
        check_external(&nova, &[], "p").unwrap();
        // A release or beta version leaves the maintainers too; a nightly
        // version does not.
        for version in ["2026.10.1", "2026.10.1-beta.2"] {
            let target = Target::Version(version.parse().unwrap());
            assert!(target.external());
            let err = check_external(&target, &private, "p").unwrap_err();
            assert_eq!(code(&err), "release.private_features");
            assert!(err.to_string().contains(version), "{err}");
        }
        let nightly = Target::Version("nightly.20261122".parse().unwrap());
        assert!(!nightly.external());
        check_external(&nightly, &private, "p").unwrap();
    }

    /// A vendor tree whose root vendor has `visibility`, with the features
    /// `a` and `oems/x/b`, `oems/x` being a private member. `own` gives
    /// features a `manifest.toml` with a `visibility` of their own.
    fn vendor_tree(name: &str, visibility: &str, own: &[(&str, &str)]) -> VendorIndex {
        let dir = scratch(name).root().to_path_buf();
        let vendor_toml = |id: &str, namespace: &str, visibility: &str, extra: &str| {
            format!(
                "schema = 1\nid = \"{id}\"\nname = \"{id}\"\nnamespace = \"{namespace}\"\nvisibility = \"{visibility}\"\nbranches = [\"*\"]\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n{extra}"
            )
        };
        std::fs::create_dir_all(dir.join("oems/x")).unwrap();
        std::fs::write(
            dir.join("vendor.toml"),
            vendor_toml("lunar", "", visibility, "members = [\"oems/x\"]\n"),
        )
        .unwrap();
        std::fs::write(
            dir.join("oems/x/vendor.toml"),
            vendor_toml("lunar-x", "oems/x", "private", "requires = [\"lunar\"]\n"),
        )
        .unwrap();
        for (id, visibility) in own {
            std::fs::create_dir_all(dir.join(id)).unwrap();
            std::fs::write(
                dir.join(id).join("manifest.toml"),
                format!("schema = 2\nvisibility = \"{visibility}\"\n"),
            )
            .unwrap();
        }
        VendorIndex::from_dir(&dir).unwrap()
    }

    #[test]
    fn gate_goes_by_vendor_visibility() {
        let nova = Target::Channel(channel("{name}", true));
        let public = vendor_tree("gate-public", "public", &[]);
        gate(&nova, &public, ["a"], "p").unwrap();
        let err = gate(&nova, &public, ["a", "oems/x/b"], "p").unwrap_err();
        assert!(err.to_string().contains("1 private features"), "{err}");
        assert!(
            err.to_string().contains("oems/x/b (vendor lunar-x)"),
            "{err}"
        );
        let private = vendor_tree("gate-private", "private", &[]);
        let err = gate(&nova, &private, ["a"], "p").unwrap_err();
        assert!(err.to_string().contains("a (vendor lunar)"), "{err}");
        gate(
            &Target::Channel(channel("{name}", false)),
            &private,
            ["a"],
            "p",
        )
        .unwrap();
    }

    #[test]
    fn gate_goes_by_feature_visibility_first() {
        let nova = Target::Channel(channel("{name}", true));
        // A public feature kept in the private member leaves.
        let shown = vendor_tree("gate-feature-public", "public", &[("oems/x/b", "public")]);
        gate(&nova, &shown, ["a", "oems/x/b"], "p").unwrap();
        // A private feature of the public vendor stays.
        let hidden = vendor_tree("gate-feature-private", "public", &[("a", "private")]);
        let err = gate(&nova, &hidden, ["a"], "p").unwrap_err();
        assert_eq!(code(&err), "release.private_features");
        assert!(err.to_string().contains("a (vendor lunar)"), "{err}");
    }

    #[test]
    fn templates_start_with_a_name_and_n_is_followed_by_text() {
        for bad in ["-{name}", ".{yymmdd}", "{name}-{n}{commit}", "{n}{x}"] {
            assert!(check_template(bad).is_err(), "{bad:?} should be rejected");
        }
        for good in [
            "{name}-{n}",
            "v{yymmdd}.{n}-g{commit}",
            "{n}.{x}",
            "1-{name}",
        ] {
            check_template(good).unwrap();
        }
        let problems = config_problems(&release("name = \"-lunar\""));
        assert_eq!(problems.len(), 1, "{problems:?}");
        let problems = config_problems(&release(
            "channels = { nova = { uname = \"{name}-{n}{commit}\" } }",
        ));
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems[0].contains("followed by text"), "{problems:?}");
        // A table of channels must have the channel of a build without --channel.
        assert!(
            problems[1].contains("no \"nightly\" channel"),
            "{problems:?}"
        );
    }

    #[test]
    fn counter_files_must_hold_a_count_and_writes_replace_them() {
        let case = Case::new("counter-file");
        let path = case.home.root().join("counters/c/2026-w47");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // An empty or garbled file is an error, not a count of zero.
        for text in ["", "many\n"] {
            std::fs::write(&path, text).unwrap();
            let err = case
                .render(&channel("{x}", false), "2026-11-22")
                .unwrap_err();
            let report = error_report(&err);
            assert_eq!(report.code, "release.counter_invalid", "{text:?}");
            assert_eq!(report.next, [format!("rm {}", path.display())]);
        }
        std::fs::remove_file(&path).unwrap();
        let rendered = case.render(&channel("{x}", false), "2026-11-22").unwrap();
        assert_eq!(rendered.text, "a");
        // Not after a build that stopped before the Image.
        assert!(record_after_build(&case.home, &rendered, false).is_none());
        assert!(!path.exists());
        assert!(record_after_build(&case.home, &rendered, true).is_none());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "1\n");
        // Neither the temporary file nor the lock is left behind.
        let left: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, [std::ffi::OsString::from("2026-w47")]);
        // A count that cannot be recorded is a warning for the finished build.
        std::fs::write(&path, "many\n").unwrap();
        let warning = record_after_build(&case.home, &rendered, true).unwrap();
        assert!(warning.contains("not recorded"), "{warning}");
    }

    #[test]
    fn concurrent_records_keep_the_highest_count() {
        let case = Case::new("counter-race");
        let count = |value| WeekCount {
            channel: "c".to_string(),
            year: 2026,
            week: 47,
            value,
        };
        let path = case.home.root().join(count(1).path());
        for _ in 0..20 {
            let _ = std::fs::remove_file(&path);
            std::thread::scope(|scope| {
                for value in (1..=16).rev() {
                    let home = &case.home;
                    let week = count(value);
                    scope.spawn(move || record_week_count(home, &week).unwrap());
                }
            });
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "16\n");
        }
    }

    #[test]
    fn stale_count_locks_are_taken_over() {
        let case = Case::new("counter-lock");
        let week = WeekCount {
            channel: "c".to_string(),
            year: 2026,
            week: 47,
            value: 3,
        };
        let path = case.home.root().join(week.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let lock = path.with_file_name("2026-w47.lock");
        let file = std::fs::File::create(&lock).unwrap();
        let old = std::time::SystemTime::now() - CountLock::STALE * 2;
        file.set_modified(old).unwrap();
        drop(file);
        record_week_count(&case.home, &week).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "3\n");
        assert!(!lock.exists());
    }

    #[test]
    fn tag_pattern_matches_with_git_ls_remote() {
        let dir = scratch("ls-remote").root().to_path_buf();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(status.status.success(), "{status:?}");
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "x"]);
        for tag in [
            "lunar-nova-261122.1-g00000000/android17-6.18",
            "android17-6.18/lunar-nova-261122.12-g11111111",
            "lunar-nova-261121.30-g22222222",
            "lunar-plena-261122.40-g33333333",
        ] {
            git(&["tag", tag]);
        }
        git(&["tag", "-a", "-m", "m", "lunar-nova-261122.5-g44444444"]);
        let tmp = scratch("ls-remote-tmp").root().to_path_buf();
        let fetcher = crate::infra::remote::HttpFetcher::new().with_tmpdir(tmp);
        let prefix = "lunar-nova-261122.";
        let tags = fetcher
            .tags(dir.to_str().unwrap(), &tag_pattern(prefix))
            .unwrap();
        assert_eq!(tags.len(), 3, "{tags:?}");
        // The tag with the text after a slash is listed but does not count.
        assert_eq!(next_day_number(&tags, prefix, "-g"), 6);
    }
}
