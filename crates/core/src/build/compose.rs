// SPDX-License-Identifier: Apache-2.0
//! Rules across the repositories with features of one project.
//!
//! Each repository with features is indexed on its own; before the indexes
//! are merged into one project view, these rules must hold: vendor IDs,
//! root namespaces, aliases and Kconfig prefixes do not collide, and every
//! repository but lunar's keeps its definitions and headers below its root
//! namespace. The functions here are pure: they take summaries of the
//! indexed repositories and return the problems.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};

use crate::build::feature::LUNAR_ABI_HEADER;
use crate::build::manifest::options::vendor_symbol_prefix;
use crate::build::problem::{Problem, codes};
use crate::build::vendor_manifest::{AbsentVendor, IndexedVendor, VENDOR_FILE};

/// What the cross-repository rules read of one indexed repository.
pub(crate) struct RepoSummary<'a> {
    /// The lunar.toml entry ID of the repository.
    pub repo: &'a str,
    /// The root namespace: `""` for lunar's repository, one name otherwise.
    pub namespace: &'a str,
    /// The vendors of the repository, the root first, then its members.
    pub vendors: &'a [IndexedVendor],
    /// The feature IDs (paths from the repository root).
    pub features: Vec<&'a str>,
    /// Alias to the IDs that list it (as `VendorIndex::aliases`).
    pub aliases: &'a BTreeMap<String, Vec<String>>,
    /// The names of the top-level entries of the repository tree, skipped
    /// ones included.
    pub top_names: BTreeSet<&'a str>,
    /// Every path below the top-level `include/` (`include/acme/x.h`).
    pub include_paths: Vec<&'a str>,
}

impl RepoSummary<'_> {
    fn is_lunar(&self) -> bool {
        self.namespace.is_empty()
    }

    /// The include directory of a repository other than lunar's.
    fn include_dir(&self) -> String {
        format!("include/{}", self.namespace)
    }
}

/// A header that a feature installs into the kernel tree.
pub(crate) struct HeaderDest<'a> {
    /// The lunar.toml entry ID of the feature's repository.
    pub repo: &'a str,
    pub feature: &'a str,
    /// The file that declares the header.
    pub file: &'a str,
    /// The kernel tree path (`include/...`).
    pub tree_path: &'a str,
}

/// The problems of the repositories `repos` (lunar's first) taken together,
/// with `absent` the optional vendors that the project does not load.
pub(crate) fn problems(repos: &[RepoSummary], absent: &[AbsentVendor]) -> Vec<Problem> {
    let mut problems = root_problems(repos);
    problems.extend(vendor_id_problems(repos));
    problems.extend(namespace_problems(repos));
    problems.extend(alias_problems(repos));
    problems.extend(absent_region_problems(repos, absent));
    problems.extend(prefix_problems(repos, absent));
    problems.extend(include_problems(repos));
    problems
}

/// The definition directories `definition_dirs` (feature IDs, subsystem and
/// group directories) of `repo` that do not lie below its root namespace;
/// none for lunar's repository.
pub(crate) fn layout_problems(repo: &RepoSummary, definition_dirs: &[&str]) -> Vec<Problem> {
    if repo.is_lunar() {
        return Vec::new();
    }
    let (name, namespace) = (repo.repo, repo.namespace);
    definition_dirs
        .iter()
        .filter(|dir| !below(dir, namespace))
        .map(|dir| {
            Problem::new(
                codes::E_VENDOR_NS,
                None,
                *dir,
                format!(
                    "definition directory {dir} of repository {name} is not below its root namespace {namespace}/; every feature, subsystem and group of a repository other than lunar's lies below its namespace"
                ),
            )
        })
        .collect()
}

/// The header destinations `dests` that write outside the include directory
/// of their repository.
pub(crate) fn header_problems(repos: &[RepoSummary], dests: &[HeaderDest]) -> Vec<Problem> {
    dests
        .iter()
        .filter_map(|dest| {
            let repo = repos.iter().find(|repo| repo.repo == dest.repo)?;
            let message = header_message(repos, repo, dest.tree_path)?;
            Some(Problem::new(
                codes::E_VENDOR_NS,
                Some(dest.feature),
                dest.file,
                message,
            ))
        })
        .collect()
}

/// Why `repo` may not install the header `path`, judged by the path as
/// the filesystem resolves it ([`normal`]).
fn header_message(repos: &[RepoSummary], repo: &RepoSummary, path: &str) -> Option<String> {
    let name = repo.repo;
    let resolved = normal(path);
    if !repo.is_lunar() && resolved == LUNAR_ABI_HEADER {
        return Some(format!(
            "repository {name} installs {LUNAR_ABI_HEADER}; only lunar's repository may write that header"
        ));
    }
    if !repo.is_lunar() && !below(&resolved, &repo.include_dir()) {
        let dir = repo.include_dir();
        return Some(format!(
            "repository {name} installs header {path} outside {dir}/; a repository other than lunar's installs headers only below its own include directory"
        ));
    }
    let other = other_include_owner(repos, &resolved).filter(|_| repo.is_lunar())?;
    Some(format!(
        "repository {name} installs header {path} into the include directory of repository {}; lunar's repository leaves include/<namespace>/ of every other repository alone",
        other.repo
    ))
}

/// A second repository with features at the repository root.
fn root_problems(repos: &[RepoSummary]) -> Vec<Problem> {
    let mut roots = repos.iter().filter(|repo| repo.is_lunar());
    let Some(first) = roots.next() else {
        return Vec::new();
    };
    roots
        .map(|repo| {
            Problem::new(
                codes::E_VENDOR_NS,
                None,
                VENDOR_FILE,
                format!(
                    "repository {} has the empty root namespace of repository {}; only lunar's repository has features at the repository root",
                    repo.repo, first.repo
                ),
            )
        })
        .collect()
}

/// A vendor whose ID a vendor of an earlier repository has.
fn vendor_id_problems(repos: &[RepoSummary]) -> Vec<Problem> {
    let mut problems = Vec::new();
    for (index, repo) in repos.iter().enumerate() {
        for vendor in repo.vendors {
            let Some(other) = repos[..index]
                .iter()
                .find(|other| other.vendors.iter().any(|v| v.id() == vendor.id()))
            else {
                continue;
            };
            problems.push(Problem::new(
                codes::E_VENDOR,
                None,
                vendor.file(),
                format!(
                    "vendor {} of repository {} has the ID of a vendor of repository {}; vendor IDs are unique across every repository with features",
                    vendor.id(),
                    repo.repo,
                    other.repo
                ),
            ));
        }
    }
    problems
}

/// Root namespaces that another repository has, or that name a top-level
/// entry of lunar's repository.
fn namespace_problems(repos: &[RepoSummary]) -> Vec<Problem> {
    let lunar = repos.iter().find(|repo| repo.is_lunar());
    let mut problems = Vec::new();
    for (index, repo) in repos.iter().enumerate() {
        if repo.is_lunar() {
            continue;
        }
        let (name, namespace) = (repo.repo, repo.namespace);
        if let Some(other) = repos[..index].iter().find(|o| o.namespace == namespace) {
            problems.push(Problem::new(
                codes::E_VENDOR_NS,
                None,
                VENDOR_FILE,
                format!(
                    "repository {name} has the root namespace {namespace} of repository {}; root namespaces of repositories with features are distinct",
                    other.repo
                ),
            ));
        }
        if let Some(lunar) = lunar.filter(|lunar| lunar.top_names.contains(namespace)) {
            problems.push(Problem::new(
                codes::E_VENDOR_NS,
                None,
                VENDOR_FILE,
                format!(
                    "repository {name} has the root namespace {namespace}, a top-level entry of repository {lunar}; reads of {namespace}/... are routed to repository {name}, so repository {lunar} cannot have a top-level entry of that name",
                    lunar = lunar.repo
                ),
            ));
        }
    }
    problems
}

/// Aliases that are a feature ID of another repository or that an earlier
/// repository has too. An alias equal to a feature ID of its own repository
/// is the repository index's problem.
fn alias_problems(repos: &[RepoSummary]) -> Vec<Problem> {
    let mut problems = Vec::new();
    for (index, repo) in repos.iter().enumerate() {
        for (alias, ids) in repo.aliases {
            let Some(id) = ids.first() else {
                continue;
            };
            let problem = |message: String| {
                Problem::new(
                    codes::E_REL,
                    Some(id),
                    format!("{id}/manifest.toml"),
                    message,
                )
            };
            let others = || repos.iter().enumerate().filter(move |(i, _)| *i != index);
            if let Some((_, owner)) = others().find(|(_, o)| o.features.contains(&alias.as_str())) {
                problems.push(problem(format!(
                    "alias {alias} of repository {} is the ID of a feature of repository {}; an alias never names a feature of another repository",
                    repo.repo, owner.repo
                )));
            }
            if let Some(other) = repos[..index]
                .iter()
                .find(|o| o.aliases.contains_key(alias))
            {
                problems.push(problem(format!(
                    "alias {alias} of repository {} is an alias of repository {} too; one alias stands for several features only inside one repository",
                    repo.repo, other.repo
                )));
            }
        }
    }
    problems
}

/// A vendor that owns a range of Kconfig symbols: a loaded vendor, or an
/// absent one, once for each repository whose vendors declare it.
struct Claim<'a> {
    repo: usize,
    id: &'a str,
    file: String,
    what: String,
    absent: bool,
}

/// The positions in `repos` of the repositories whose vendors declare the
/// absent vendor `vendor`, each once, with the file of the first such
/// vendor of each.
fn declarers(repos: &[RepoSummary], vendor: &AbsentVendor) -> Vec<(usize, String)> {
    repos
        .iter()
        .enumerate()
        .filter_map(|(index, repo)| {
            repo.vendors
                .iter()
                .find(|v| vendor.declared_by.iter().any(|id| id == v.id()))
                .map(|v| (index, v.file()))
        })
        .collect()
}

/// Absent vendors that a repository declares outside its own namespace:
/// lunar's repository declares none inside the root namespace of another
/// repository, and another repository declares them only below its own.
/// Otherwise a declaration could take a range of another repository's
/// symbols and paths and defer their checks.
fn absent_region_problems(repos: &[RepoSummary], absent: &[AbsentVendor]) -> Vec<Problem> {
    let mut problems = Vec::new();
    for vendor in absent {
        let (id, namespace) = (&vendor.id, &vendor.namespace);
        for (index, file) in declarers(repos, vendor) {
            let repo = &repos[index];
            let message = if repo.is_lunar() {
                let Some(other) = repos
                    .iter()
                    .find(|o| !o.is_lunar() && within(namespace, o.namespace))
                else {
                    continue;
                };
                format!(
                    "optional vendor {id} that repository {} declares has the namespace {namespace}, which lies in the root namespace {}/ of repository {}; lunar's repository declares optional vendors outside the namespaces of other repositories",
                    repo.repo, other.namespace, other.repo
                )
            } else if !below(namespace, repo.namespace) {
                format!(
                    "optional vendor {id} that repository {} declares has the namespace {namespace}, outside its root namespace {}/; a repository other than lunar's declares optional vendors only below its own namespace",
                    repo.repo, repo.namespace
                )
            } else {
                continue;
            };
            problems.push(Problem::new(codes::E_VENDOR_NS, None, file, message));
        }
    }
    problems
}

/// Kconfig prefixes of vendors of different repositories that are equal or
/// nest.
fn prefix_problems(repos: &[RepoSummary], absent: &[AbsentVendor]) -> Vec<Problem> {
    let claims = claims(repos, absent);
    let mut problems = Vec::new();
    for (index, later) in claims.iter().enumerate() {
        let later_prefix = vendor_symbol_prefix(later.id);
        // The same absent vendor declared in two repositories is one
        // range: the region rule judges where it may be declared.
        let others = claims[..index]
            .iter()
            .filter(|c| c.repo != later.repo && !(c.absent && later.absent && c.id == later.id));
        for earlier in others {
            let prefix = vendor_symbol_prefix(earlier.id);
            if later_prefix.starts_with(&prefix) || prefix.starts_with(&later_prefix) {
                problems.push(Problem::new(
                    codes::E_VENDOR_NS,
                    None,
                    later.file.clone(),
                    format!(
                        "{} has the Kconfig prefix {later_prefix}, which is or nests with the prefix {prefix} of {}; vendors of different repositories have Kconfig prefixes that neither equal nor contain each other",
                        later.what, earlier.what
                    ),
                ));
            }
        }
    }
    problems
}

/// The loaded vendors in repository order, then the absent ones.
fn claims<'a>(repos: &'a [RepoSummary], absent: &'a [AbsentVendor]) -> Vec<Claim<'a>> {
    let mut claims: Vec<Claim> = repos
        .iter()
        .enumerate()
        .flat_map(|(index, repo)| {
            repo.vendors.iter().map(move |vendor| Claim {
                repo: index,
                id: vendor.id(),
                file: vendor.file(),
                what: format!("vendor {} of repository {}", vendor.id(), repo.repo),
                absent: false,
            })
        })
        .collect();
    for vendor in absent {
        let mut owners = declarers(repos, vendor);
        if owners.is_empty() {
            // Declared by no vendor of these repositories: the repository
            // whose namespace it lies in.
            let owner = repos
                .iter()
                .position(|repo| !repo.is_lunar() && within(&vendor.namespace, repo.namespace))
                .or_else(|| repos.iter().position(RepoSummary::is_lunar));
            owners.extend(owner.map(|owner| (owner, VENDOR_FILE.to_string())));
        }
        for (owner, file) in owners {
            claims.push(Claim {
                repo: owner,
                id: &vendor.id,
                file,
                what: format!(
                    "optional vendor {} that the project does not load (declared in repository {})",
                    vendor.id, repos[owner].repo
                ),
                absent: true,
            });
        }
    }
    claims
}

/// Include paths outside the repository's own include directory, or, for
/// lunar's repository, inside another repository's.
fn include_problems(repos: &[RepoSummary]) -> Vec<Problem> {
    let mut problems = Vec::new();
    for repo in repos {
        let name = repo.repo;
        for path in &repo.include_paths {
            let message = if !plain_path(path) {
                format!(
                    "include path {path} of repository {name} has a backslash or a name that is empty, . or ..; the headers are installed by these names"
                )
            } else if !repo.is_lunar() && !within(path, &repo.include_dir()) {
                format!(
                    "include path {path} of repository {name} lies outside {}/; a repository other than lunar's keeps its headers below its own include directory",
                    repo.include_dir()
                )
            } else if let Some(other) = other_include_owner(repos, path).filter(|_| repo.is_lunar())
            {
                format!(
                    "include path {path} of repository {name} lies in the include directory of repository {}; lunar's repository leaves include/<namespace>/ of every other repository alone",
                    other.repo
                )
            } else {
                continue;
            };
            problems.push(Problem::new(codes::E_VENDOR_NS, None, *path, message));
        }
    }
    problems
}

/// The repository other than lunar's whose include directory holds `path`.
fn other_include_owner<'r, 'a>(
    repos: &'r [RepoSummary<'a>],
    path: &str,
) -> Option<&'r RepoSummary<'a>> {
    repos
        .iter()
        .find(|repo| !repo.is_lunar() && within(path, &repo.include_dir()))
}

/// Whether `path` names a file by `/`-separated names alone: none of
/// them empty, `.` or `..`, and no backslash, which another system takes
/// as a separator. A header is installed by this path, so a path that is
/// checked is also the one that is written.
pub(crate) fn plain_path(path: &str) -> bool {
    !path.contains('\\') && path.split('/').all(|name| !matches!(name, "" | "." | ".."))
}

/// Whether `path` lies strictly below directory `dir`.
fn below(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir)
        .is_some_and(|rest| rest.len() > 1 && rest.starts_with('/'))
}

/// Whether `path` is `dir` or lies below it.
pub(crate) fn within(path: &str, dir: &str) -> bool {
    path == dir || below(path, dir)
}

/// `path` without current-directory components and redundant separators,
/// as the filesystem resolves it: `./include//acme/x.h` is
/// `include/acme/x.h`.
fn normal(path: &str) -> String {
    let parts: Vec<&str> = Path::new(path)
        .components()
        .filter(|part| !matches!(part, Component::CurDir))
        .filter_map(|part| part.as_os_str().to_str())
        .collect();
    parts.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::vendor_manifest::VendorManifest;

    fn vendor(id: &str, namespace: &str, dir: &str) -> IndexedVendor {
        let text = format!(
            "schema = 1\nid = {id:?}\nname = {id:?}\nnamespace = {namespace:?}\nvisibility = \"public\"\nbranches = [\"*\"]\nlicense = {{ spdx = \"GPL-2.0-only\" }}\n"
        );
        IndexedVendor {
            dir: dir.to_string(),
            member_of: None,
            manifest: VendorManifest::parse(&text).unwrap(),
        }
    }

    struct Fixture {
        lunar_vendors: Vec<IndexedVendor>,
        acme_vendors: Vec<IndexedVendor>,
        lunar_aliases: BTreeMap<String, Vec<String>>,
        acme_aliases: BTreeMap<String, Vec<String>>,
    }

    impl Fixture {
        /// lunar with the nested member lunar-oem, acme with its root
        /// `acme` and the member acme-x.
        fn new() -> Self {
            Self {
                lunar_vendors: vec![
                    vendor("lunar", "", ""),
                    vendor("lunar-oem", "oems/oem", "oems/oem"),
                ],
                acme_vendors: vec![
                    vendor("acme", "acme", ""),
                    vendor("acme-x", "acme/x", "acme/x"),
                ],
                lunar_aliases: BTreeMap::from([("core/old".into(), vec!["core/new".into()])]),
                acme_aliases: BTreeMap::from([("acme/old".into(), vec!["acme/sched/x".into()])]),
            }
        }

        fn repos(&self) -> Vec<RepoSummary<'_>> {
            vec![
                RepoSummary {
                    repo: "lunar",
                    namespace: "",
                    vendors: &self.lunar_vendors,
                    features: vec!["core/new", "oems/oem/thing"],
                    aliases: &self.lunar_aliases,
                    top_names: BTreeSet::from(["core", "oems", "include", "vendor.toml"]),
                    include_paths: vec!["include/lunar", "include/lunar/optional_abi.h"],
                },
                RepoSummary {
                    repo: "acme",
                    namespace: "acme",
                    vendors: &self.acme_vendors,
                    features: vec!["acme/sched/x"],
                    aliases: &self.acme_aliases,
                    top_names: BTreeSet::from(["acme", "include", "vendor.toml"]),
                    include_paths: vec!["include/acme", "include/acme/x.h"],
                },
            ]
        }
    }

    /// The single problem of `problems`, with its code and a part of its
    /// message checked.
    fn one(problems: Vec<Problem>, code: &str, part: &str) -> Problem {
        assert_eq!(problems.len(), 1, "{problems:#?}");
        let problem = problems.into_iter().next().unwrap();
        assert_eq!(problem.code, code);
        assert!(problem.message.contains(part), "{}", problem.message);
        problem
    }

    #[test]
    fn accepts_two_repositories_without_conflicts() {
        let fixture = Fixture::new();
        let repos = fixture.repos();
        let absent = [AbsentVendor {
            id: "acme-y".into(),
            namespace: "acme/y".into(),
            declared_by: vec!["acme".into()],
        }];
        assert!(problems(&repos, &absent).is_empty());
        assert!(layout_problems(&repos[1], &["acme/sched", "acme/sched/x"]).is_empty());
        assert!(layout_problems(&repos[0], &["core/new"]).is_empty());
        let dests = [
            HeaderDest {
                repo: "lunar",
                feature: "core/new",
                file: "core/new/manifest.toml",
                tree_path: LUNAR_ABI_HEADER,
            },
            HeaderDest {
                repo: "acme",
                feature: "acme/sched/x",
                file: "acme/sched/x/manifest.toml",
                tree_path: "include/acme/x.h",
            },
        ];
        assert!(header_problems(&repos, &dests).is_empty());
    }

    #[test]
    fn refuses_a_second_repository_without_namespace() {
        let fixture = Fixture::new();
        let mut repos = fixture.repos();
        repos[1].namespace = "";
        repos[1].vendors = &[];
        repos[1].include_paths.clear();
        let problems = problems(&repos, &[])
            .into_iter()
            .filter(|p| p.code == codes::E_VENDOR_NS)
            .collect();
        one(
            problems,
            codes::E_VENDOR_NS,
            "repository acme has the empty root namespace of repository lunar",
        );
    }

    #[test]
    fn refuses_a_vendor_id_of_another_repository() {
        let mut fixture = Fixture::new();
        fixture.acme_vendors[1] = vendor("lunar-oem", "acme/x", "acme/x");
        // The equal Kconfig prefixes are a problem of their own.
        let problems = problems(&fixture.repos(), &[])
            .into_iter()
            .filter(|p| p.code == codes::E_VENDOR)
            .collect();
        let problem = one(
            problems,
            codes::E_VENDOR,
            "vendor lunar-oem of repository acme has the ID of a vendor of repository lunar",
        );
        assert_eq!(problem.file, "acme/x/vendor.toml");
    }

    #[test]
    fn refuses_a_namespace_of_another_repository() {
        let fixture = Fixture::new();
        let no_aliases = BTreeMap::new();
        let mut repos = fixture.repos();
        let mut second = fixture.repos().remove(1);
        second.repo = "acme2";
        second.vendors = &[];
        second.aliases = &no_aliases;
        second.features.clear();
        second.include_paths.clear();
        repos.push(second);
        one(
            problems(&repos, &[]),
            codes::E_VENDOR_NS,
            "repository acme2 has the root namespace acme of repository acme",
        );
    }

    #[test]
    fn refuses_a_namespace_that_is_a_top_level_entry_of_lunar() {
        let fixture = Fixture::new();
        let mut repos = fixture.repos();
        repos[0].top_names.insert("acme");
        one(
            problems(&repos, &[]),
            codes::E_VENDOR_NS,
            "reads of acme/... are routed to repository acme",
        );
    }

    #[test]
    fn refuses_an_alias_that_is_a_feature_of_another_repository() {
        let mut fixture = Fixture::new();
        fixture.acme_aliases = BTreeMap::from([("core/new".into(), vec!["acme/sched/x".into()])]);
        let problem = one(
            problems(&fixture.repos(), &[]),
            codes::E_REL,
            "alias core/new of repository acme is the ID of a feature of repository lunar",
        );
        assert_eq!(problem.file, "acme/sched/x/manifest.toml");
        assert_eq!(problem.feature.as_deref(), Some("acme/sched/x"));
    }

    #[test]
    fn refuses_an_alias_of_two_repositories() {
        let mut fixture = Fixture::new();
        fixture.acme_aliases = BTreeMap::from([("core/old".into(), vec!["acme/sched/x".into()])]);
        one(
            problems(&fixture.repos(), &[]),
            codes::E_REL,
            "alias core/old of repository acme is an alias of repository lunar too",
        );
    }

    #[test]
    fn refuses_kconfig_prefixes_that_nest_across_repositories() {
        let mut fixture = Fixture::new();
        fixture.acme_vendors[0] = vendor("lunar-acme", "acme", "");
        let problem = one(
            problems(&fixture.repos(), &[]),
            codes::E_VENDOR_NS,
            "vendor lunar-acme of repository acme has the Kconfig prefix LUNAR_ACME_, which is or nests with the prefix LUNAR_ of vendor lunar of repository lunar",
        );
        assert_eq!(problem.file, "vendor.toml");
    }

    #[test]
    fn refuses_an_absent_vendor_whose_prefix_lies_under_another_repository() {
        let fixture = Fixture::new();
        let absent = [AbsentVendor {
            id: "acme-z".into(),
            namespace: "oems/z".into(),
            declared_by: vec!["lunar-oem".into()],
        }];
        let problem = one(
            problems(&fixture.repos(), &absent),
            codes::E_VENDOR_NS,
            "optional vendor acme-z that the project does not load (declared in repository lunar) has the Kconfig prefix ACME_Z_, which is or nests with the prefix ACME_ of vendor acme",
        );
        assert_eq!(problem.file, "oems/oem/vendor.toml");
    }

    #[test]
    fn an_absent_vendor_is_judged_by_the_repository_that_declares_it() {
        let fixture = Fixture::new();
        // acme declares an optional vendor in lunar's namespace with a
        // prefix below lunar's.
        let absent = [AbsentVendor {
            id: "lunar-zz".into(),
            namespace: "oems/zz".into(),
            declared_by: vec!["acme".into()],
        }];
        let found = problems(&fixture.repos(), &absent);
        assert_eq!(found.len(), 2, "{found:#?}");
        assert!(found.iter().all(|p| p.code == codes::E_VENDOR_NS));
        assert!(found[0].message.contains(
            "optional vendor lunar-zz that repository acme declares has the namespace oems/zz, outside its root namespace acme/"
        ));
        assert!(found[1].message.contains(
            "optional vendor lunar-zz that the project does not load (declared in repository acme) has the Kconfig prefix LUNAR_ZZ_, which is or nests with the prefix LUNAR_ of vendor lunar"
        ));
        assert_eq!(found[0].file, "vendor.toml");
        // lunar declares one in acme's namespace.
        let absent = [AbsentVendor {
            id: "other-y".into(),
            namespace: "acme/y".into(),
            declared_by: vec!["lunar-oem".into()],
        }];
        let problem = one(
            problems(&fixture.repos(), &absent),
            codes::E_VENDOR_NS,
            "optional vendor other-y that repository lunar declares has the namespace acme/y, which lies in the root namespace acme/ of repository acme",
        );
        assert_eq!(problem.file, "oems/oem/vendor.toml");
    }

    #[test]
    fn refuses_an_include_path_outside_the_own_include_directory() {
        let fixture = Fixture::new();
        let mut repos = fixture.repos();
        repos[1].include_paths.push("include/linux/x.h");
        let problem = one(
            problems(&repos, &[]),
            codes::E_VENDOR_NS,
            "include path include/linux/x.h of repository acme lies outside include/acme/",
        );
        assert_eq!(problem.file, "include/linux/x.h");
    }

    #[test]
    fn refuses_an_include_path_with_a_backslash_or_a_dot_name() {
        let fixture = Fixture::new();
        let mut repos = fixture.repos();
        repos[1].include_paths.push("include/acme/..\\..\\x.h");
        one(
            problems(&repos, &[]),
            codes::E_VENDOR_NS,
            "include path include/acme/..\\..\\x.h of repository acme has a backslash or a name that is empty, . or ..",
        );
        let mut repos = fixture.repos();
        repos[0].include_paths.push("include/lunar/./y.h");
        one(
            problems(&repos, &[]),
            codes::E_VENDOR_NS,
            "include path include/lunar/./y.h of repository lunar has a backslash",
        );
    }

    #[test]
    fn refuses_a_lunar_include_path_inside_another_repository() {
        let fixture = Fixture::new();
        let mut repos = fixture.repos();
        repos[0].include_paths.push("include/acme/y.h");
        one(
            problems(&repos, &[]),
            codes::E_VENDOR_NS,
            "include path include/acme/y.h of repository lunar lies in the include directory of repository acme",
        );
    }

    #[test]
    fn refuses_definition_directories_outside_the_namespace() {
        let fixture = Fixture::new();
        let repos = fixture.repos();
        let problems = layout_problems(&repos[1], &["acme", "acme/sched", "sched/y"]);
        let files: Vec<&str> = problems.iter().map(|p| p.file.as_str()).collect();
        assert_eq!(files, ["acme", "sched/y"]);
        assert!(problems.iter().all(|p| p.code == codes::E_VENDOR_NS));
        assert!(
            problems[1]
                .message
                .contains("is not below its root namespace acme/")
        );
    }

    fn header(repo: &'static str, tree_path: &'static str) -> HeaderDest<'static> {
        HeaderDest {
            repo,
            feature: "f/x",
            file: "f/x/manifest.toml",
            tree_path,
        }
    }

    #[test]
    fn refuses_a_header_outside_the_own_include_directory() {
        let fixture = Fixture::new();
        let problem = one(
            header_problems(&fixture.repos(), &[header("acme", "include/linux/x.h")]),
            codes::E_VENDOR_NS,
            "repository acme installs header include/linux/x.h outside include/acme/",
        );
        assert_eq!(problem.feature.as_deref(), Some("f/x"));
        assert_eq!(problem.file, "f/x/manifest.toml");
    }

    #[test]
    fn refuses_a_lunar_header_inside_another_repository() {
        let fixture = Fixture::new();
        one(
            header_problems(&fixture.repos(), &[header("lunar", "include/acme/x.h")]),
            codes::E_VENDOR_NS,
            "into the include directory of repository acme",
        );
    }

    #[test]
    fn spellings_of_one_header_path_are_judged_alike() {
        let fixture = Fixture::new();
        let repos = fixture.repos();
        for path in ["./include/acme/x.h", "include//acme/x.h"] {
            one(
                header_problems(&repos, &[header("lunar", path)]),
                codes::E_VENDOR_NS,
                "into the include directory of repository acme",
            );
        }
        one(
            header_problems(&repos, &[header("acme", "./include/lunar/optional_abi.h")]),
            codes::E_VENDOR_NS,
            "only lunar's repository may write that header",
        );
        let dests = [header("acme", "./include//acme/x.h")];
        assert!(header_problems(&repos, &dests).is_empty());
    }

    #[test]
    fn a_header_of_another_repository_lies_below_its_include_directory() {
        let fixture = Fixture::new();
        let repos = fixture.repos();
        for path in ["include/acme", "include/acme/", "./include/acme/."] {
            one(
                header_problems(&repos, &[header("acme", path)]),
                codes::E_VENDOR_NS,
                "outside include/acme/",
            );
        }
    }

    #[test]
    fn refuses_the_abi_header_from_another_repository() {
        let fixture = Fixture::new();
        one(
            header_problems(&fixture.repos(), &[header("acme", LUNAR_ABI_HEADER)]),
            codes::E_VENDOR_NS,
            "only lunar's repository may write that header",
        );
    }
}
