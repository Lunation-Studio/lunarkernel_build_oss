// SPDX-License-Identifier: Apache-2.0
//! The staged view of a build: each repository with features of its index
//! staged in a directory of its own, read by repository-relative paths.

use std::path::{Path, PathBuf};

use crate::allow::VendorAllow;
use crate::build::index::{VendorIndex, routes};

/// One repository of a [`StagedView`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedRepo {
    /// Its lunar.toml entry ID.
    pub id: String,
    /// Its root namespace: `""` for lunar's repository.
    pub namespace: String,
    /// The directory it is staged in.
    pub dir: PathBuf,
    /// Its vendors, whose `allow/` the directory holds.
    pub vendors: Vec<VendorAllow>,
}

/// The repositories a build staged, lunar's first: a path from a
/// repository root (a feature ID, `include/...`) is read from the
/// repository that owns it, by the rule of the index
/// ([`VendorIndex::repository_of`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StagedView {
    repos: Vec<StagedRepo>,
}

impl StagedView {
    /// The view of `index` with each repository staged in the directory
    /// `dir` gives for its entry ID; an index built in memory is lunar's
    /// repository alone.
    pub fn of(index: &VendorIndex, dir: impl Fn(&str) -> PathBuf) -> Self {
        let parts = index.parts();
        if parts.is_empty() {
            return Self::single(
                dir(crate::config::LUNAR_VENDOR),
                crate::allow::vendors_of(index),
            );
        }
        let repos = parts
            .iter()
            .map(|part| StagedRepo {
                id: part.repo.clone(),
                namespace: part.namespace.clone(),
                dir: dir(&part.repo),
                vendors: crate::allow::part_vendors(index, part),
            })
            .collect();
        Self { repos }
    }

    /// The view of the staged repositories `repos`, lunar's first.
    pub fn new(repos: Vec<StagedRepo>) -> Self {
        Self { repos }
    }

    /// lunar's repository alone, staged in `dir` with the vendors
    /// `vendors`.
    pub fn single(dir: impl Into<PathBuf>, vendors: Vec<VendorAllow>) -> Self {
        Self {
            repos: vec![StagedRepo {
                id: crate::config::LUNAR_VENDOR.to_string(),
                namespace: String::new(),
                dir: dir.into(),
                vendors,
            }],
        }
    }

    /// The repositories, lunar's first.
    pub fn repos(&self) -> &[StagedRepo] {
        &self.repos
    }

    /// The repository that owns path `path` (from a repository root): the
    /// one other than lunar's whose namespace is its first name, or that
    /// `include/<namespace>/` it lies in; lunar's otherwise.
    pub fn repo_of(&self, path: &str) -> &StagedRepo {
        self.repos
            .iter()
            .find(|repo| routes(&repo.namespace, path))
            .or_else(|| self.repos.iter().find(|repo| repo.namespace.is_empty()))
            .or_else(|| self.repos.first())
            .expect("a staged view holds a repository")
    }

    /// Where path `path` (from a repository root) is staged: below the
    /// directory of the repository that owns it.
    pub fn join(&self, path: &str) -> PathBuf {
        self.repo_of(path).dir.join(path)
    }

    /// The directory of lunar's repository (or of the first one).
    pub fn main(&self) -> &Path {
        &self.repo_of("").dir
    }
}
