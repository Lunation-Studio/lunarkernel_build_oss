// SPDX-License-Identifier: Apache-2.0
use std::collections::BTreeMap;

pub fn parse(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let (key, value) = line.split_once('=')?;
            Some((key.trim().to_string(), value.trim().to_string()))
        })
        .collect()
}

pub fn device(metadata: &BTreeMap<String, String>) -> Option<String> {
    let value = metadata.get("pre-device")?;
    let first = value.split(',').next()?.trim();
    (!first.is_empty()).then(|| first.to_string())
}

pub fn firmware(metadata: &BTreeMap<String, String>) -> Option<String> {
    if let Some(incremental) = metadata
        .get("post-build-incremental")
        .filter(|value| !value.is_empty())
    {
        return Some(incremental.clone());
    }
    let build = metadata.get("post-build")?;
    let field = build.split('/').nth(4)?;
    let incremental = field.split(':').next()?;
    (!incremental.is_empty()).then(|| incremental.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "ota-type=AB\npost-build=Xiaomi/aurora_cn/aurora:16/BP2A.250605.031.A3/OS3.0.305.0.WNACNXM:user/release-keys\npost-build-incremental=OS3.0.305.0.WNACNXM\npost-timestamp=1760000000\npre-device=aurora\n# comment\n\nbroken line\nwipe=0\n";

    #[test]
    fn parses_key_values() {
        let map = parse(SAMPLE);
        assert_eq!(map.get("ota-type").map(String::as_str), Some("AB"));
        assert_eq!(
            map.get("post-timestamp").map(String::as_str),
            Some("1760000000")
        );
        assert_eq!(map.len(), 6);
        assert_eq!(device(&map).as_deref(), Some("aurora"));
        assert_eq!(firmware(&map).as_deref(), Some("OS3.0.305.0.WNACNXM"));
    }

    #[test]
    fn falls_back_to_post_build_and_first_device() {
        let map = parse("pre-device=a,b\npost-build=X/p/d:16/ID/INC.1:user/keys\n");
        assert_eq!(device(&map).as_deref(), Some("a"));
        assert_eq!(firmware(&map).as_deref(), Some("INC.1"));
        assert_eq!(device(&parse("")), None);
        assert_eq!(firmware(&parse("post-build=short")), None);
    }
}
