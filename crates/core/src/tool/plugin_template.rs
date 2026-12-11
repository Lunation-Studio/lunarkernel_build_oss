// SPDX-License-Identifier: Apache-2.0
//! The files of a new plugin (`templates/plugin/` in the build repository),
//! compiled into the binary for `lunar plugin new`: a shell entry, or with
//! `--rust` a Cargo package on the protocol types of `lunar-plugin-api`.
//! [`NAME`] in a file is replaced with the plugin's name.

/// The placeholder for the plugin's name.
pub const NAME: &str = "@NAME@";

/// One file of a template: its path in the plugin directory, its text and
/// whether it is executable.
pub struct File {
    pub path: &'static str,
    pub text: &'static str,
    pub executable: bool,
}

/// `templates/plugin/shell/`: a sandboxed plugin whose entry is `run.sh`.
pub const SHELL: &[File] = &[
    File {
        path: "plugin.toml",
        text: include_str!("../../../../templates/plugin/shell/plugin.toml"),
        executable: false,
    },
    File {
        path: "run.sh",
        text: include_str!("../../../../templates/plugin/shell/run.sh"),
        executable: true,
    },
];

/// `templates/plugin/rust/`: a sandboxed plugin whose entry is the binary
/// that `cargo build --release` makes in its directory. `gitignore` there
/// is written as `.gitignore`, which in the build repository would apply
/// to the template itself.
pub const RUST: &[File] = &[
    File {
        path: "plugin.toml",
        text: include_str!("../../../../templates/plugin/rust/plugin.toml"),
        executable: false,
    },
    File {
        path: "Cargo.toml",
        text: include_str!("../../../../templates/plugin/rust/Cargo.toml"),
        executable: false,
    },
    File {
        path: ".gitignore",
        text: include_str!("../../../../templates/plugin/rust/gitignore"),
        executable: false,
    },
    File {
        path: "src/main.rs",
        text: include_str!("../../../../templates/plugin/rust/src/main.rs"),
        executable: false,
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../templates/plugin")
    }

    /// The files below `dir`, relative to it.
    fn files(dir: &std::path::Path, base: &std::path::Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files(&path, base, out);
            } else {
                let relative = path.strip_prefix(base).unwrap();
                out.push(relative.to_string_lossy().into_owned());
            }
        }
    }

    #[test]
    fn every_template_file_is_compiled_in() {
        for (kind, template) in [("shell", SHELL), ("rust", RUST)] {
            let base = dir().join(kind);
            let mut found = Vec::new();
            files(&base, &base, &mut found);
            found.sort();
            let mut listed: Vec<String> = template
                .iter()
                .map(|file| file.path.replace(".gitignore", "gitignore"))
                .collect();
            listed.sort();
            assert_eq!(found, listed, "{kind}");
            for file in template {
                let on_disk = std::fs::read_to_string(
                    base.join(file.path.replace(".gitignore", "gitignore")),
                )
                .unwrap();
                assert_eq!(on_disk, file.text, "{kind}/{}", file.path);
            }
        }
    }

    #[test]
    fn every_plugin_toml_template_is_valid_and_follows_the_toml_style() {
        for template in [SHELL, RUST] {
            let text = template[0].text;
            assert_eq!(lunar_style::check(text).unwrap(), Vec::new());
            let named = text.replace(NAME, "demo");
            let manifest =
                crate::plugin::discover::check(std::path::Path::new("/p/demo"), &named).unwrap();
            assert_eq!(manifest.permission, crate::plugin::Permission::Sandbox);
        }
    }

    #[test]
    fn the_shell_entry_reads_an_image_path_with_quotes_and_backslashes() {
        use std::io::Write as _;
        let root = std::env::temp_dir().join(format!("lunar-template-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let images = root.join("a\"b\\c");
        std::fs::create_dir_all(&images).unwrap();
        let image = images.join("Image");
        let entry = root.join("run.sh");
        std::fs::write(&entry, SHELL[1].text.replace(NAME, "demo")).unwrap();
        // As lunar writes it: pretty-printed, one key per line.
        let context = serde_json::to_string_pretty(&serde_json::json!({
            "schema_version": 1,
            "build": {"id": "b1", "image": image, "config": "/x"},
            "jobs": 1,
        }))
        .unwrap();
        for (present, code, status) in [(true, 0, "passed"), (false, 3, "failed")] {
            if present {
                std::fs::write(&image, "").unwrap();
            } else {
                std::fs::remove_file(&image).unwrap();
            }
            let mut child = std::process::Command::new("sh")
                .arg(&entry)
                .env("LUNAR_PLUGIN_OUT", &root)
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(context.as_bytes())
                .unwrap();
            assert_eq!(child.wait().unwrap().code(), Some(code), "{status}");
            let result: crate::plugin::api::PluginResult =
                serde_json::from_slice(&std::fs::read(root.join("result.json")).unwrap()).unwrap();
            assert_eq!(result.build_id, "b1");
            assert_eq!(
                serde_json::to_value(result.status).unwrap(),
                serde_json::json!(status)
            );
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}
