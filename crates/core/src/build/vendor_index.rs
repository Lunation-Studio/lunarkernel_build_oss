// SPDX-License-Identifier: Apache-2.0
//! What the cached indexes say about the vendors of lunar.toml that name a
//! release `tag`: `lunar vendor lock`, `lunar vendor show` and the `index`
//! section of `lunar check --all` read it from the cache of lunar's user
//! only ([`crate::index::cache`]), never from the network. A cache that
//! cannot be read, or an index that does not list the vendor or its tag,
//! leaves the tag unchecked: it is not an error.

use std::path::Path;

use crate::config::{Project, VendorEntry};
use crate::index::cache::Cache;
use crate::index::catalog::{self, Catalog, Mode, Release, Vendor};

/// The indexes of `project` as the cache holds them, or why they cannot be
/// read.
pub(crate) fn cached(project: &Project, tmp: &Path) -> Result<Catalog, String> {
    let cache = open(project)?;
    let catalog = catalog::load(
        &catalog::sources(&project.config.indexes),
        &cache,
        Mode::Offline,
        tmp,
    )
    .map_err(|err| format!("{err:#}"))?;
    if catalog.is_read() {
        Ok(catalog)
    } else {
        Err("no index is in the cache (run `lunar index update`)".to_string())
    }
}

#[cfg(not(test))]
fn open(project: &Project) -> Result<Cache, String> {
    Cache::open(Some(&project.root)).map_err(|err| format!("{err:#}"))
}

/// In tests only the cache that [`with_cache`] names is read: the cache of
/// the user who runs them is never.
#[cfg(test)]
fn open(_project: &Project) -> Result<Cache, String> {
    TEST_CACHE.with(|dir| {
        dir.borrow()
            .clone()
            .map(Cache::at)
            .ok_or_else(|| "the tests read no index cache".to_string())
    })
}

#[cfg(test)]
thread_local! {
    static TEST_CACHE: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs `f` with the index cache at `dir` (`.../lunar/index`).
#[cfg(test)]
pub(crate) fn with_cache<T>(dir: &Path, f: impl FnOnce() -> T) -> T {
    TEST_CACHE.with(|cache| *cache.borrow_mut() = Some(dir.to_path_buf()));
    let out = f();
    TEST_CACHE.with(|cache| *cache.borrow_mut() = None);
    out
}

/// What the cached indexes pin a vendor's tag to.
#[derive(Debug)]
pub(crate) enum Pinned<'a> {
    /// No index of the cache lists the URL with this tag; why.
    Unlisted(String),
    /// The first index that lists the URL has the release.
    Listed {
        vendor: &'a Vendor,
        release: &'a Release,
    },
}

/// The release `tag` of the repository `url` in `catalog`.
pub(crate) fn pinned<'a>(catalog: &'a Result<Catalog, String>, url: &str, tag: &str) -> Pinned<'a> {
    let catalog = match catalog {
        Ok(catalog) => catalog,
        Err(why) => return Pinned::Unlisted(why.clone()),
    };
    let Some(vendor) = catalog.by_url(url) else {
        return Pinned::Unlisted(format!("no index in the cache lists {url}"));
    };
    match vendor.releases.iter().find(|r| r.tag == tag) {
        Some(release) => Pinned::Listed { vendor, release },
        None => Pinned::Unlisted(format!(
            "{} has no release {tag} in the cache",
            vendor.listing()
        )),
    }
}

/// Why the commit `commit` of the tag of a vendor is not the release that
/// the indexes checked: another commit, or indexes that disagree on it.
pub(crate) fn disagreement(vendor: &Vendor, release: &Release, commit: &str) -> Option<String> {
    if let Some(conflict) = &release.conflict {
        return Some(format!(
            "index {} pins release {} of {} to commit {}, and index {} to commit {}",
            vendor.index,
            release.tag,
            vendor.listing(),
            release.commit,
            conflict.index,
            conflict.commit
        ));
    }
    (release.commit != commit).then(|| {
        format!(
            "index {} pins release {} of {} to commit {}, not {commit}",
            vendor.index,
            release.tag,
            vendor.listing(),
            release.commit
        )
    })
}

/// How to get the release `tag` of `entry` into its local clone `dir`,
/// which lacks the tag or whose tag is not the release: the hint and the
/// commands to run.
pub(crate) struct TagWay {
    pub hint: String,
    pub next: Vec<String>,
}

/// Who asks [`tag_way`] the way to a release, which decides what is left
/// to do once the tag is in the clone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TagAsker {
    /// `lunar vendor lock`, which stopped because the tag is missing: it
    /// runs again once the tag is there.
    Lock,
    /// `lunar vendor show` or `lunar check --all`: the lock row already
    /// names the release, so the tag is all that is missing (`lunar vendor
    /// lock` would also move every vendor without a tag).
    Locked,
}

/// The way to the release `tag` of `entry` (never its latest release):
/// `lunar vendor update <id> --tag <tag>` when a cached index lists the
/// tag, which fetches the release and checks it against the index (with
/// `--allow-yanked` when it is yanked; for a release that needs a newer
/// lunar, only what it needs, since the update would fail); the
/// indexes to ask when they disagree on it; else a fetch of just that tag
/// from the clone's origin, to check by hand, then `lunar vendor lock`
/// again when `asker` is [`TagAsker::Lock`].
pub(crate) fn tag_way(
    catalog: &Result<Catalog, String>,
    entry: &VendorEntry,
    dir: &Path,
    tag: &str,
    asker: TagAsker,
) -> TagWay {
    match pinned(catalog, &entry.url, tag) {
        Pinned::Listed { vendor, release } => match &release.conflict {
            Some(conflict) => TagWay {
                hint: format!(
                    "the indexes disagree on release {tag} (commit {} in index {}, commit {} in index {}): ask the maintainers of the indexes which commit is the release; until they agree, neither is taken",
                    release.commit, vendor.index, conflict.commit, conflict.index
                ),
                next: vec![format!("lunar vendor info {}", vendor.listing())],
            },
            None => match update_to(vendor, release, &entry.id) {
                Ok(update) => TagWay {
                    hint: format!(
                        "{} lists release {tag}: `{}` fetches it and checks it against index {}{}",
                        vendor.listing(),
                        update.command,
                        vendor.index,
                        update.yanked
                    ),
                    next: vec![update.command],
                },
                Err(needs) => TagWay {
                    hint: format!(
                        "{} lists release {tag}, but it {needs}, so this lunar cannot fetch it: update lunar, or choose another release",
                        vendor.listing()
                    ),
                    next: vec![format!("lunar vendor info {}", vendor.listing())],
                },
            },
        },
        Pinned::Unlisted(why) => {
            let fetch = format!(
                "git -C {} fetch origin tag {tag}",
                crate::config::trust::shell_quote(&dir.display().to_string())
            );
            match asker {
                TagAsker::Lock => TagWay {
                    hint: format!(
                        "the tag is not checked by an index ({why}): fetch just that tag from the clone's origin, check it yourself, then lock again"
                    ),
                    next: vec![fetch, "lunar vendor lock".to_string()],
                },
                TagAsker::Locked => TagWay {
                    hint: format!(
                        "the tag is not checked by an index ({why}): lunar.lock already locks it, so fetching just that tag from the clone's origin is enough; check that it is the locked commit"
                    ),
                    next: vec![fetch],
                },
            }
        }
    }
}

/// `lunar vendor update <id> --tag <tag>` to the release `release` of
/// `vendor`, as it can succeed.
pub(crate) struct UpdateTo {
    /// The command, with `--allow-yanked` for a yanked release.
    pub command: String,
    /// Empty, or why `--allow-yanked` is there, to end a sentence with.
    pub yanked: String,
}

/// The command that moves the entry `id` to `release`: with
/// `--allow-yanked` (and why) when an index yanks it. A release that
/// needs a newer lunar cannot be fetched by this one: what it needs, as
/// the error.
pub(crate) fn update_to(vendor: &Vendor, release: &Release, id: &str) -> Result<UpdateTo, String> {
    if let Some(needs) = &release.needs {
        return Err(format!(
            "needs lunar {needs} or newer (this is lunar {})",
            crate::build::vendor_manifest::LUNAR_VERSION
        ));
    }
    let command = format!("lunar vendor update {id} --tag {}", release.tag);
    Ok(match &release.yanked {
        Some(yank) => UpdateTo {
            command: format!("{command} --allow-yanked"),
            yanked: format!(
                " (index {} yanks the release: {}; `lunar vendor info {}` lists the others)",
                yank.index,
                yank.reason,
                vendor.listing()
            ),
        },
        None => UpdateTo {
            command,
            yanked: String::new(),
        },
    })
}

/// The latest available release of `vendor` when it comes after the
/// release `tag`; `None` when `tag` is not one of its releases.
pub(crate) fn newer<'a>(vendor: &'a Vendor, tag: &str) -> Option<&'a Release> {
    let latest = vendor.latest()?;
    let at = |t: &str| vendor.releases.iter().position(|r| r.tag == t);
    match at(tag) {
        Some(current) => (at(&latest.tag)? > current).then_some(latest),
        None => None,
    }
}

#[cfg(test)]
#[path = "vendor_index_tests.rs"]
mod tests;
