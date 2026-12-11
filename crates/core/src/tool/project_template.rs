// SPDX-License-Identifier: Apache-2.0
//! The files of a new project (`templates/project/` in the build
//! repository), compiled into the binary so that `lunar init` works offline
//! from a single file: `lunar.toml`, `trust.toml`, `toolchains.toml` and one
//! source per GKI kernel branch, each pointing to AOSP kernel/common.
//!
//! Only three things read them: `lunar init`, which writes them into a
//! project; `lunar sources diff`, which compares a project's files with
//! them; and the trust rules, under which a project source or toolchain
//! that names the URL of a template in the same role needs no trust
//! ([`crate::config::trust`]). Loading a project never falls back to them:
//! what the project writes is all there is.

/// The directory of the templates in the build repository, as messages
/// name it.
pub const DIR: &str = "templates/project";

/// `templates/project/lunar.toml`: a project with no vendor yet.
pub const LUNAR_TOML: &str = include_str!("../../../../templates/project/lunar.toml");

/// `templates/project/trust.toml`: an empty list.
pub const TRUST_TOML: &str = include_str!("../../../../templates/project/trust.toml");

/// `templates/project/toolchains.toml`.
pub const TOOLCHAINS: &str = include_str!("../../../../templates/project/toolchains.toml");

/// `templates/project/sources/<id>.toml`, by id.
pub const SOURCES: &[(&str, &str)] = &[
    (
        "android12-5.10",
        include_str!("../../../../templates/project/sources/android12-5.10.toml"),
    ),
    (
        "android13-5.15",
        include_str!("../../../../templates/project/sources/android13-5.15.toml"),
    ),
    (
        "android14-6.1",
        include_str!("../../../../templates/project/sources/android14-6.1.toml"),
    ),
    (
        "android15-6.6",
        include_str!("../../../../templates/project/sources/android15-6.6.toml"),
    ),
    (
        "android16-6.12",
        include_str!("../../../../templates/project/sources/android16-6.12.toml"),
    ),
    (
        "android17-6.18",
        include_str!("../../../../templates/project/sources/android17-6.18.toml"),
    ),
];

/// The template of source `id`, if lunar has one.
pub fn source(id: &str) -> Option<&'static str> {
    SOURCES
        .iter()
        .find(|(name, _)| *name == id)
        .map(|(_, text)| *text)
}

/// The ids of the source templates, comma-separated, for messages.
pub fn source_ids() -> String {
    SOURCES
        .iter()
        .map(|(id, _)| *id)
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../templates/project")
    }

    #[test]
    fn every_source_template_is_compiled_in() {
        let mut files: Vec<String> = std::fs::read_dir(dir().join("sources"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        files.sort();
        let listed: Vec<String> = SOURCES.iter().map(|(id, _)| format!("{id}.toml")).collect();
        assert_eq!(files, listed);
    }

    #[test]
    fn every_template_follows_the_toml_style() {
        let mut texts = vec![
            ("lunar.toml", LUNAR_TOML),
            ("trust.toml", TRUST_TOML),
            ("toolchains.toml", TOOLCHAINS),
        ];
        texts.extend(SOURCES.iter().map(|(id, text)| (*id, *text)));
        for (name, text) in texts {
            assert_eq!(
                lunar_style::check(text).unwrap(),
                Vec::new(),
                "{name} does not follow the TOML style"
            );
        }
    }

    #[test]
    fn the_trust_template_is_what_lunar_writes_for_an_empty_list() {
        let empty = crate::config::trust::Trust::default().to_toml().unwrap();
        assert_eq!(TRUST_TOML, empty);
    }

    #[test]
    fn every_source_template_names_only_the_generic_symbol_list() {
        for (id, text) in SOURCES {
            let source: crate::config::Source = toml::from_str(text).unwrap();
            assert_eq!(source.id, *id);
            for list in &source.kmi.symbol_lists {
                assert!(
                    list == "android/abi_gki_aarch64" || list == "gki/aarch64/symbols",
                    "{id}: {list} is not a generic symbol list"
                );
            }
        }
    }
}
