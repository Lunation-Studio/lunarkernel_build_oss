// SPDX-License-Identifier: Apache-2.0
use quick_xml::XmlVersion;
use quick_xml::events::{BytesStart, Event};
use quick_xml::reader::Reader;
use serde::Serialize;
use thiserror::Error;

use crate::config::normalize;

#[derive(Debug, Error)]
#[error("invalid repo manifest: {0}")]
pub struct ManifestError(String);

#[derive(Debug, Clone, Default, Serialize)]
pub struct Manifest {
    pub remotes: Vec<Remote>,
    pub default: ManifestDefault,
    pub projects: Vec<ManifestProject>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Remote {
    pub name: String,
    pub fetch: String,
    pub revision: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ManifestDefault {
    pub remote: Option<String>,
    pub revision: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ManifestProject {
    pub name: String,
    pub path: String,
    pub remote: Option<String>,
    pub revision: Option<String>,
    pub upstream: Option<String>,
    pub linkfiles: Vec<FileLink>,
    pub copyfiles: Vec<FileLink>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileLink {
    pub src: String,
    pub dest: String,
}

impl Manifest {
    pub fn parse(xml: &str) -> Result<Self, ManifestError> {
        let mut reader = Reader::from_str(xml);
        let mut manifest = Manifest::default();
        let mut saw_root = false;
        let mut open_project: Option<usize> = None;

        loop {
            let event = reader
                .read_event()
                .map_err(|e| ManifestError(format!("at byte {}: {e}", reader.error_position())))?;
            match event {
                Event::Start(e) => {
                    saw_root |= e.name().as_ref() == b"manifest";
                    if let Some(index) = manifest.element(&e)? {
                        open_project = Some(index);
                    } else {
                        manifest.child(&e, open_project)?;
                    }
                }
                Event::Empty(e) => {
                    if manifest.element(&e)?.is_none() {
                        manifest.child(&e, open_project)?;
                    }
                }
                Event::End(e) if e.name().as_ref() == b"project" => open_project = None,
                Event::Eof => break,
                _ => {}
            }
        }
        if !saw_root {
            return Err(ManifestError("missing <manifest> root element".into()));
        }
        Ok(manifest)
    }

    fn element(&mut self, e: &BytesStart) -> Result<Option<usize>, ManifestError> {
        match e.name().as_ref() {
            b"remote" => {
                self.remotes.push(Remote {
                    name: required(e, "name")?,
                    fetch: required(e, "fetch")?,
                    revision: attr(e, "revision")?,
                });
                Ok(None)
            }
            b"default" => {
                self.default = ManifestDefault {
                    remote: attr(e, "remote")?,
                    revision: attr(e, "revision")?,
                };
                Ok(None)
            }
            b"project" => {
                let name = required(e, "name")?;
                let path = attr(e, "path")?.unwrap_or_else(|| name.clone());
                self.projects.push(ManifestProject {
                    path: normalize(&path),
                    name,
                    remote: attr(e, "remote")?,
                    revision: attr(e, "revision")?,
                    upstream: attr(e, "upstream")?,
                    linkfiles: Vec::new(),
                    copyfiles: Vec::new(),
                });
                Ok(Some(self.projects.len() - 1))
            }
            _ => Ok(None),
        }
    }

    fn child(&mut self, e: &BytesStart, project: Option<usize>) -> Result<(), ManifestError> {
        let Some(index) = project else {
            return Ok(());
        };
        let link = || -> Result<FileLink, ManifestError> {
            Ok(FileLink {
                src: required(e, "src")?,
                dest: required(e, "dest")?,
            })
        };
        match e.name().as_ref() {
            b"linkfile" => self.projects[index].linkfiles.push(link()?),
            b"copyfile" => self.projects[index].copyfiles.push(link()?),
            _ => {}
        }
        Ok(())
    }

    pub fn project(&self, name: &str) -> Option<&ManifestProject> {
        self.projects.iter().find(|p| p.name == name)
    }

    pub fn remote_for(&self, project: &ManifestProject) -> Option<&Remote> {
        let name = project.remote.as_ref().or(self.default.remote.as_ref())?;
        self.remotes.iter().find(|r| &r.name == name)
    }

    pub fn revision_for<'a>(&'a self, project: &'a ManifestProject) -> Option<&'a str> {
        project
            .revision
            .as_deref()
            .or_else(|| self.remote_for(project).and_then(|r| r.revision.as_deref()))
            .or(self.default.revision.as_deref())
    }

    pub fn url_for(&self, project: &ManifestProject, manifest_url: &str) -> Option<String> {
        let remote = self.remote_for(project)?;
        let base = resolve_fetch(manifest_url, &remote.fetch);
        Some(format!("{}/{}", base.trim_end_matches('/'), project.name))
    }
}

pub fn resolve_fetch(manifest_url: &str, fetch: &str) -> String {
    if fetch.contains("://") {
        return fetch.trim_end_matches('/').to_string();
    }
    let (prefix, path) = match manifest_url.find("://") {
        Some(scheme_end) => {
            let host_start = scheme_end + 3;
            match manifest_url[host_start..].find('/') {
                Some(slash) => manifest_url.split_at(host_start + slash),
                None => (manifest_url, ""),
            }
        }
        None => ("", manifest_url),
    };
    let mut segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if !path.ends_with('/') {
        segments.pop();
    }
    for part in fetch.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            name => segments.push(name),
        }
    }
    if segments.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}/{}", segments.join("/"))
    }
}

fn attr(e: &BytesStart, name: &str) -> Result<Option<String>, ManifestError> {
    for attribute in e.attributes() {
        let attribute = attribute.map_err(|err| ManifestError(err.to_string()))?;
        if attribute.key.as_ref() == name.as_bytes() {
            let value = attribute
                .normalized_value(XmlVersion::Implicit1_0)
                .map_err(|err| ManifestError(err.to_string()))?;
            return Ok(Some(value.into_owned()));
        }
    }
    Ok(None)
}

fn required(e: &BytesStart, name: &str) -> Result<String, ManifestError> {
    attr(e, name)?.ok_or_else(|| {
        ManifestError(format!(
            "<{}> is missing the {name:?} attribute",
            String::from_utf8_lossy(e.name().as_ref())
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACK: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<manifest>
  <remote  name="aosp" fetch=".." review="https://android-review.googlesource.com/" />
  <default revision="main-kernel-build-2023" remote="aosp" sync-j="4" />
  <superproject name="kernel/superproject" remote="aosp" revision="common-android14-6.1" />
  <project path="build/kernel" name="kernel/build" >
    <linkfile src="kleaf/bazel.sh" dest="tools/bazel" />
    <copyfile src="a" dest="b" />
  </project>
  <project path="common" name="kernel/common" revision="android14-6.1" />
  <!-- <project path="x" name="commented/out" /> -->
  <project name="platform/prebuilts/build-tools" clone-depth="1" />
</manifest>
"#;

    #[test]
    fn parses_ack_manifest() {
        let manifest = Manifest::parse(ACK).unwrap();
        assert_eq!(
            manifest.default.revision.as_deref(),
            Some("main-kernel-build-2023")
        );
        assert_eq!(manifest.projects.len(), 3);
        let build = manifest.project("kernel/build").unwrap();
        assert_eq!(
            build.linkfiles,
            vec![FileLink {
                src: "kleaf/bazel.sh".into(),
                dest: "tools/bazel".into()
            }]
        );
        assert_eq!(build.copyfiles.len(), 1);
        assert_eq!(manifest.revision_for(build), Some("main-kernel-build-2023"));
        let common = manifest.project("kernel/common").unwrap();
        assert_eq!(manifest.revision_for(common), Some("android14-6.1"));
        assert!(common.linkfiles.is_empty());
        assert_eq!(
            manifest
                .url_for(common, "https://android.googlesource.com/kernel/manifest")
                .unwrap(),
            "https://android.googlesource.com/kernel/common"
        );
        let tools = manifest.project("platform/prebuilts/build-tools").unwrap();
        assert_eq!(tools.path, "platform/prebuilts/build-tools");
        assert!(manifest.project("commented/out").is_none());
    }

    #[test]
    fn parses_remotes_and_paths() {
        let xml = r#"<manifest>
  <remote fetch="https://git.codelinaro.org/clo/la" name="clo-la"/>
  <remote fetch="https://github.com/OnePlusOSS" name="origin" revision="fallback"/>
  <default remote="clo-la" revision="dummy_revision"/>
  <project remote="origin" name="android_kernel_common_oneplus_sm8650" path="kernel_platform/common" revision="oneplus/sm8650_b_16.0.0_oneplus12">
    <linkfile dest="kernel_platform/.source_date_epoch_dir" src="."/>
  </project>
  <project remote="origin" name="modules" path="./"/>
  <project name="kernel/prebuilts/build-tools" path="kernel_platform/prebuilts/kernel-build-tools" revision="d153b7ab4a4956198957e258d4f370e875c53059"/>
</manifest>"#;
        let manifest = Manifest::parse(xml).unwrap();
        let common = manifest
            .project("android_kernel_common_oneplus_sm8650")
            .unwrap();
        assert_eq!(common.path, "kernel_platform/common");
        assert_eq!(common.linkfiles[0].src, ".");
        assert_eq!(
            manifest
                .url_for(common, "https://github.com/OnePlusOSS/kernel_manifest")
                .unwrap(),
            "https://github.com/OnePlusOSS/android_kernel_common_oneplus_sm8650"
        );
        let modules = manifest.project("modules").unwrap();
        assert_eq!(modules.path, ".");
        assert_eq!(manifest.revision_for(modules), Some("fallback"));
        let tools = manifest.project("kernel/prebuilts/build-tools").unwrap();
        assert_eq!(
            manifest.url_for(tools, "x").unwrap(),
            "https://git.codelinaro.org/clo/la/kernel/prebuilts/build-tools"
        );
    }

    #[test]
    fn relative_fetch_urls() {
        assert_eq!(
            resolve_fetch("https://android.googlesource.com/kernel/manifest", ".."),
            "https://android.googlesource.com"
        );
        assert_eq!(
            resolve_fetch("https://android.googlesource.com/platform/manifest/", ".."),
            "https://android.googlesource.com/platform"
        );
        assert_eq!(
            resolve_fetch("https://example.com/a/manifest", "../mirror"),
            "https://example.com/mirror"
        );
    }

    #[test]
    fn rejects_broken_xml() {
        assert!(Manifest::parse("<manifest><project path=\"x\"/></manifest>").is_err());
        assert!(Manifest::parse("not xml").is_err());
    }
}
