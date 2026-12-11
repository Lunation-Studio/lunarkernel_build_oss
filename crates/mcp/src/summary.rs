// SPDX-License-Identifier: Apache-2.0
//! What a tool call returns of lunar's JSON document: by default a summary
//! of at most [`SUMMARY_LIMIT`] bytes; the whole document or the sections
//! the caller names, up to [`FULL_LIMIT`]. When it has a project root, the
//! server attempts to store the whole non-error document (see [`crate::store`]).
//!
//! The summary rules of each tool come first; the generic rules apply to
//! every other key, so a field that lunar adds later is summarized without
//! a change here. A rule that does not find the fields it expects (an
//! older pinned lunar, a higher `schema_version`) falls back to the generic
//! rules instead of failing. When a summary is too big, the rules run again
//! with smaller samples, pages and strings, and at last only counts.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

/// The most bytes of a summary (compact JSON, `mcp` key included).
pub const SUMMARY_LIMIT: usize = 16 * 1024;
/// The most bytes of a whole document or of the named sections.
pub const FULL_LIMIT: usize = 64 * 1024;

/// An array up to this size is kept whole by the generic rules.
const ARRAY_KEEP: usize = 2 * 1024;
/// An object up to this size is kept whole by the generic rules.
const OBJECT_KEEP: usize = 4 * 1024;

/// How much of a document one try of the rules keeps.
#[derive(Debug, Clone, Copy)]
struct Level {
    /// The items an array cut to a count keeps as `first`.
    sample: usize,
    /// The characters a string keeps.
    text: usize,
    /// A page holds `limit / page_divisor` items (at least one).
    page_divisor: usize,
    /// Lists that a tool rule picks out are kept whole.
    keep: bool,
    /// Every big array and object becomes its count.
    counts: bool,
}

const LEVELS: [Level; 9] = [
    Level {
        sample: 10,
        text: 500,
        page_divisor: 1,
        keep: true,
        counts: false,
    },
    Level {
        sample: 3,
        text: 500,
        page_divisor: 1,
        keep: false,
        counts: false,
    },
    Level {
        sample: 0,
        text: 500,
        page_divisor: 1,
        keep: false,
        counts: false,
    },
    Level {
        sample: 0,
        text: 500,
        page_divisor: 2,
        keep: false,
        counts: false,
    },
    Level {
        sample: 0,
        text: 500,
        page_divisor: 4,
        keep: false,
        counts: false,
    },
    Level {
        sample: 0,
        text: 200,
        page_divisor: 8,
        keep: false,
        counts: false,
    },
    Level {
        sample: 0,
        text: 200,
        page_divisor: 16,
        keep: false,
        counts: false,
    },
    Level {
        sample: 0,
        text: 200,
        page_divisor: 64,
        keep: false,
        counts: false,
    },
    Level {
        sample: 0,
        text: 200,
        page_divisor: 64,
        keep: false,
        counts: true,
    },
];

/// The server-side filter of the `features` tool.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FeatureFilter {
    pub query: Option<String>,
    pub prefix: Option<String>,
    pub branch: Option<String>,
    pub mode: Option<String>,
    pub vendor: Option<String>,
}

/// A page of a list: the items from `offset`, at most `limit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Page {
    pub offset: usize,
    pub limit: usize,
}

/// The summary rules of a tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rule {
    Generic,
    Plan,
    Profile,
    Features(FeatureFilter, Page),
    FeatureCheck { min_level: String, page: Page },
    DeviceGaps { include_ok: bool, page: Page },
    Render { paths: Vec<String> },
    Check,
    Build,
}

/// What the caller asked to see.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Shape {
    pub full: bool,
    /// Key paths, dotted (`preflight.findings`), given verbatim.
    pub sections: Vec<String>,
    /// The page of an array that a section names.
    pub offset: usize,
    pub limit: Option<usize>,
}

/// The compact JSON size of `value`.
pub fn size(value: &Value) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |v| v.len())
}

/// The document a call returns: `doc` (an object whose first key is
/// `schema_version`) shaped as `shape` asks, with `mcp` as its last key.
pub fn shape(doc: &Value, rule: &Rule, shape: &Shape, mcp: Value) -> Value {
    let Some(map) = doc.as_object() else {
        return doc.clone();
    };
    // An error document is given as it is, its strings cut to fit.
    if map.contains_key("error") {
        return crate::error::with_mcp(map.clone(), mcp);
    }
    if !shape.sections.is_empty() {
        return sections(map, shape, mcp);
    }
    if shape.full {
        let mut out = map.clone();
        out.insert("mcp".into(), mcp.clone());
        let out = Value::Object(out);
        let bytes = size(&out);
        if bytes <= FULL_LIMIT {
            return out;
        }
        return too_big(map, "full", bytes, mcp);
    }
    summary(map, rule, mcp)
}

fn too_big(map: &Map<String, Value>, view: &str, bytes: usize, mcp: Value) -> Value {
    json!({
        "schema_version": map.get("schema_version").cloned().unwrap_or(Value::Null),
        "view": view,
        "truncated": true,
        "bytes": bytes,
        "mcp": mcp,
    })
}

/// The value at the dotted `path` of `map`: object keys, and indexes of
/// arrays.
fn lookup<'a>(map: &'a Map<String, Value>, path: &str) -> Option<&'a Value> {
    let mut parts = path.split('.');
    let mut value = map.get(parts.next()?)?;
    for part in parts {
        value = match value {
            Value::Object(o) => o.get(part)?,
            Value::Array(a) => a.get(part.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(value)
}

fn sections(map: &Map<String, Value>, shape: &Shape, mcp: Value) -> Value {
    let mut found = Map::new();
    let mut missing = Vec::new();
    for path in &shape.sections {
        match lookup(map, path) {
            Some(Value::Array(items)) if shape.offset > 0 || shape.limit.is_some() => {
                let end = shape
                    .limit
                    .map_or(items.len(), |l| (shape.offset + l).min(items.len()));
                let start = shape.offset.min(items.len());
                let mut page = Map::new();
                page.insert("count".into(), json!(items.len()));
                page.insert("offset".into(), json!(start));
                page.insert("items".into(), Value::Array(items[start..end].to_vec()));
                if end < items.len() {
                    page.insert("next_offset".into(), json!(end));
                }
                found.insert(path.clone(), Value::Object(page));
            }
            Some(value) => {
                found.insert(path.clone(), value.clone());
            }
            None => missing.push(Value::String(path.clone())),
        }
    }
    let mut out = Map::new();
    out.insert(
        "schema_version".into(),
        map.get("schema_version").cloned().unwrap_or(Value::Null),
    );
    out.insert("view".into(), json!("sections"));
    out.insert("sections".into(), Value::Object(found));
    if !missing.is_empty() {
        out.insert("missing".into(), Value::Array(missing));
    }
    out.insert("mcp".into(), mcp.clone());
    let out = Value::Object(out);
    let bytes = size(&out);
    if bytes <= FULL_LIMIT {
        out
    } else {
        too_big(map, "sections", bytes, mcp)
    }
}

fn summary(map: &Map<String, Value>, rule: &Rule, mcp: Value) -> Value {
    for level in LEVELS {
        let mut s = Summarizer {
            level,
            omitted: Map::new(),
        };
        let body = s.rule(rule, map);
        let out = s.finish(map, body, &mcp);
        if size(&out) <= SUMMARY_LIMIT {
            return out;
        }
    }
    // Only the counts of the top-level keys: always small.
    let mut s = Summarizer {
        level: LEVELS[LEVELS.len() - 1],
        omitted: Map::new(),
    };
    let mut body = Map::new();
    for (key, value) in map {
        if key == "schema_version" {
            continue;
        }
        let count = match value {
            Value::Array(a) => a.len(),
            Value::Object(o) => o.len(),
            _ => {
                body.insert(key.clone(), s.text_of(value));
                continue;
            }
        };
        s.omitted.insert(key.clone(), json!(count));
        body.insert(key.clone(), json!({ "count": count }));
    }
    let out = s.finish(map, body, &mcp);
    if size(&out) <= SUMMARY_LIMIT {
        return out;
    }
    // Too many keys even for counts: only how big the document is.
    too_big(map, "summary", size(&Value::Object(map.clone())), mcp)
}

struct Summarizer {
    level: Level,
    /// The key path of each list cut to a count, with its length.
    omitted: Map<String, Value>,
}

fn join(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

fn str_of<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

impl Summarizer {
    fn finish(&mut self, map: &Map<String, Value>, body: Map<String, Value>, mcp: &Value) -> Value {
        let mut out = Map::new();
        out.insert(
            "schema_version".into(),
            map.get("schema_version").cloned().unwrap_or(Value::Null),
        );
        out.insert("view".into(), json!("summary"));
        if !self.omitted.is_empty() {
            out.insert(
                "omitted".into(),
                Value::Object(std::mem::take(&mut self.omitted)),
            );
        }
        out.extend(body);
        out.insert("mcp".into(), mcp.clone());
        Value::Object(out)
    }

    /// A scalar, with a long string cut.
    fn text_of(&self, value: &Value) -> Value {
        match value {
            Value::String(s) if s.chars().count() > self.level.text => {
                let mut cut: String = s.chars().take(self.level.text).collect();
                cut.push('…');
                Value::String(cut)
            }
            other => other.clone(),
        }
    }

    /// The generic rules for `value` at `path`.
    fn generic(&mut self, path: &str, value: &Value) -> Value {
        match value {
            Value::Array(items) => {
                if size(value) <= ARRAY_KEEP {
                    return value.clone();
                }
                self.omitted.insert(path.to_string(), json!(items.len()));
                if self.level.counts || self.level.sample == 0 {
                    return json!({ "count": items.len() });
                }
                let first: Vec<Value> = items
                    .iter()
                    .take(self.level.sample)
                    .enumerate()
                    .map(|(i, item)| self.generic(&join(path, &i.to_string()), item))
                    .collect();
                json!({ "count": items.len(), "first": first })
            }
            Value::Object(fields) => {
                if size(value) <= OBJECT_KEEP {
                    return value.clone();
                }
                if self.level.counts {
                    self.omitted.insert(path.to_string(), json!(fields.len()));
                    return json!({ "count": fields.len() });
                }
                Value::Object(
                    fields
                        .iter()
                        .map(|(k, v)| (k.clone(), self.generic(&join(path, k), v)))
                        .collect(),
                )
            }
            other => self.text_of(other),
        }
    }

    /// A list a tool rule picked out: whole at the first level, then by
    /// the generic rules.
    fn picked(&mut self, path: &str, items: Vec<Value>) -> Value {
        let value = Value::Array(items);
        if self.level.keep {
            value
        } else {
            self.generic(path, &value)
        }
    }

    /// `items` paged as `page` asks, smaller at the later levels; the
    /// result's fields go into `out`, the page under `key`.
    fn page(&mut self, out: &mut Map<String, Value>, key: &str, items: Vec<Value>, page: Page) {
        let limit = (page.limit / self.level.page_divisor).max(1);
        let start = page.offset.min(items.len());
        let end = (start + limit).min(items.len());
        let total = items.len();
        let slice: Vec<Value> = items
            .into_iter()
            .skip(start)
            .take(end - start)
            .map(|item| self.generic(key, &item))
            .collect();
        out.insert("offset".into(), json!(start));
        out.insert(key.to_string(), Value::Array(slice));
        if end < total {
            out.insert("next_offset".into(), json!(end));
        }
    }

    fn count(&mut self, path: &str, value: &Value) -> Value {
        match value {
            Value::Array(items) => {
                self.omitted.insert(path.to_string(), json!(items.len()));
                json!({ "count": items.len() })
            }
            other => self.generic(path, other),
        }
    }

    fn rule(&mut self, rule: &Rule, map: &Map<String, Value>) -> Map<String, Value> {
        let mut body = Map::new();
        match rule {
            Rule::Generic => {}
            Rule::Plan => self.plan(map, &mut body),
            Rule::Profile => self.profile(map, &mut body),
            Rule::Features(filter, page) => self.features(map, filter, *page, &mut body),
            Rule::FeatureCheck { min_level, page } => {
                self.feature_check(map, min_level, *page, &mut body);
            }
            Rule::DeviceGaps { include_ok, page } => {
                self.device_gaps(map, *include_ok, *page, &mut body);
            }
            Rule::Render { paths } => self.render(map, paths, &mut body),
            Rule::Check => self.check(map, &mut body),
            Rule::Build => self.build(map, &mut body),
        }
        // Keep lunar's key order: the rules' keys where lunar has them.
        let mut ordered = Map::new();
        for key in map.keys() {
            if let Some(value) = body.remove(key) {
                ordered.insert(key.clone(), value);
            } else if key != "schema_version" {
                let summarized = self.generic(key, &map[key]);
                ordered.insert(key.clone(), summarized);
            }
        }
        // Keys the rules add (counts, pages) go after lunar's.
        ordered.extend(body);
        ordered
    }

    fn plan(&mut self, map: &Map<String, Value>, body: &mut Map<String, Value>) {
        if let Some(Value::Array(features)) = map.get("features")
            && features.iter().all(|f| f.get("id").is_some())
        {
            let mut by_layer: BTreeMap<String, usize> = BTreeMap::new();
            for feature in features {
                *by_layer
                    .entry(str_of(feature, "layer").unwrap_or("-").to_string())
                    .or_default() += 1;
            }
            let ids: Vec<Value> = features
                .iter()
                .filter_map(|f| f.get("id").cloned())
                .collect();
            let ids = self.picked("features.ids", ids);
            body.insert(
                "features".into(),
                json!({ "count": features.len(), "by_layer": by_layer, "ids": ids }),
            );
        }
        if let Some(patches) = map.get("patches") {
            let counted = self.count("patches", patches);
            body.insert("patches".into(), counted);
        }
        if let Some(Value::Array(overlaps)) = map.get("patch_overlaps") {
            let files: Vec<Value> = overlaps
                .iter()
                .take(self.level.sample)
                .map(|o| {
                    o.get("file")
                        .cloned()
                        .unwrap_or_else(|| self.generic("", o))
                })
                .collect();
            body.insert(
                "patch_overlaps".into(),
                json!({ "count": overlaps.len(), "first": files }),
            );
        }
        if let Some(Value::Object(preflight)) = map.get("preflight")
            && let Some(Value::Array(findings)) = preflight.get("findings")
        {
            let mut out = Map::new();
            out.insert("findings".into(), self.findings(findings));
            for (key, value) in preflight {
                if key != "findings" {
                    let summarized = self.generic(&join("preflight", key), value);
                    out.insert(key.clone(), summarized);
                }
            }
            body.insert("preflight".into(), Value::Object(out));
        }
        if let Some(warnings) = map.get("warnings") {
            let counted = self.count("warnings", warnings);
            body.insert("warnings".into(), counted);
        }
    }

    /// Findings by code, and the first ones (errors, then warnings, then
    /// the rest) with their code, level, place and message.
    fn findings(&mut self, findings: &[Value]) -> Value {
        let mut by_code: BTreeMap<String, usize> = BTreeMap::new();
        for finding in findings {
            *by_code
                .entry(str_of(finding, "code").unwrap_or("-").to_string())
                .or_default() += 1;
        }
        let mut sorted: Vec<&Value> = findings.iter().collect();
        sorted.sort_by_key(|f| level_rank(str_of(f, "level")));
        let first: Vec<Value> = sorted
            .into_iter()
            .take(self.level.sample)
            .map(|f| {
                let mut kept = Map::new();
                for key in ["code", "level", "at", "file", "line", "message"] {
                    if let Some(value) = f.get(key)
                        && !value.is_null()
                    {
                        kept.insert(key.into(), self.text_of(value));
                    }
                }
                Value::Object(kept)
            })
            .collect();
        json!({ "count": findings.len(), "by_code": by_code, "first": first })
    }

    fn profile(&mut self, map: &Map<String, Value>, body: &mut Map<String, Value>) {
        if let Some(Value::Array(features)) = map.get("features") {
            let kept: Vec<Value> = features
                .iter()
                .map(|f| {
                    let mut kept = Map::new();
                    for key in ["id", "mode", "layer"] {
                        if let Some(value) = f.get(key) {
                            kept.insert(key.into(), value.clone());
                        }
                    }
                    Value::Object(kept)
                })
                .collect();
            let kept = self.picked("features", kept);
            body.insert("features".into(), kept);
        }
        for key in ["config", "values", "cmdline"] {
            if let Some(value) = map.get(key) {
                let counted = self.count(key, value);
                body.insert(key.into(), counted);
            }
        }
    }

    fn features(
        &mut self,
        map: &Map<String, Value>,
        filter: &FeatureFilter,
        page: Page,
        body: &mut Map<String, Value>,
    ) {
        let Some(Value::Array(features)) = map.get("features") else {
            return;
        };
        let query = filter.query.as_deref().map(str::to_lowercase);
        let prefix = filter.prefix.as_deref().map(|p| p.trim_end_matches('/'));
        let has = |feature: &Value, key: &str, wanted: &str| {
            feature
                .get(key)
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(wanted)))
        };
        let matched: Vec<Value> = features
            .iter()
            .filter(|f| {
                let id = str_of(f, "id").unwrap_or("");
                let query_ok = query.as_deref().is_none_or(|q| {
                    id.to_lowercase().contains(q)
                        || f.get("aliases").and_then(Value::as_array).is_some_and(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .any(|alias| alias.to_lowercase().contains(q))
                        })
                });
                let prefix_ok = prefix
                    .is_none_or(|p| p.is_empty() || id == p || id.starts_with(&format!("{p}/")));
                query_ok
                    && prefix_ok
                    && filter
                        .branch
                        .as_deref()
                        .is_none_or(|b| has(f, "branches", b))
                    && filter.mode.as_deref().is_none_or(|m| has(f, "modes", m))
                    && filter
                        .vendor
                        .as_deref()
                        .is_none_or(|v| str_of(f, "vendor") == Some(v))
            })
            .cloned()
            .collect();
        body.insert("total".into(), json!(features.len()));
        body.insert("matched".into(), json!(matched.len()));
        self.page(body, "features", matched, page);
        match (prefix, map.get("subsystems")) {
            (Some(p), Some(Value::Array(subsystems))) => {
                let kept: Vec<Value> = subsystems
                    .iter()
                    .filter(|s| {
                        str_of(s, "dir").is_some_and(|d| {
                            p.is_empty() || d == p || d.starts_with(&format!("{p}/"))
                        })
                    })
                    .cloned()
                    .collect();
                let kept = self.picked("subsystems", kept);
                body.insert("subsystems".into(), kept);
            }
            (_, Some(subsystems)) => {
                let counted = self.count("subsystems", subsystems);
                body.insert("subsystems".into(), counted);
            }
            _ => {}
        }
    }

    fn feature_check(
        &mut self,
        map: &Map<String, Value>,
        min_level: &str,
        page: Page,
        body: &mut Map<String, Value>,
    ) {
        let Some(Value::Array(features)) = map.get("features") else {
            return;
        };
        let floor = level_rank(Some(min_level));
        let mut by_level: BTreeMap<String, usize> = BTreeMap::new();
        let mut by_code: BTreeMap<String, usize> = BTreeMap::new();
        let mut listed = Vec::new();
        for feature in features {
            let problems = feature
                .get("problems")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let mut kept = Vec::new();
            for problem in problems {
                let level = str_of(problem, "level");
                *by_level
                    .entry(level.unwrap_or("-").to_string())
                    .or_default() += 1;
                *by_code
                    .entry(str_of(problem, "code").unwrap_or("-").to_string())
                    .or_default() += 1;
                if level_rank(level) <= floor {
                    let mut problem_kept = Map::new();
                    for key in ["code", "level", "file", "line", "message"] {
                        if let Some(value) = problem.get(key)
                            && !value.is_null()
                        {
                            problem_kept.insert(key.into(), value.clone());
                        }
                    }
                    kept.push(Value::Object(problem_kept));
                }
            }
            if !kept.is_empty() {
                listed.push(json!({
                    "id": feature.get("id").cloned().unwrap_or(Value::Null),
                    "vendor": feature.get("vendor").cloned().unwrap_or(Value::Null),
                    "problems": kept,
                }));
            }
        }
        body.insert(
            "counts".into(),
            json!({ "by_level": by_level, "by_code": by_code }),
        );
        body.insert("total".into(), json!(features.len()));
        body.insert("matched".into(), json!(listed.len()));
        self.page(body, "features", listed, page);
    }

    fn device_gaps(
        &mut self,
        map: &Map<String, Value>,
        include_ok: bool,
        page: Page,
        body: &mut Map<String, Value>,
    ) {
        let Some(Value::Array(items)) = map.get("items") else {
            return;
        };
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for item in items {
            *counts
                .entry(str_of(item, "status").unwrap_or("-").to_string())
                .or_default() += 1;
        }
        let listed: Vec<Value> = items
            .iter()
            .filter(|item| include_ok || str_of(item, "status") != Some("ok"))
            .cloned()
            .collect();
        body.insert("counts".into(), json!(counts));
        body.insert("matched".into(), json!(listed.len()));
        self.page(body, "items", listed, page);
    }

    fn render(
        &mut self,
        map: &Map<String, Value>,
        paths: &[String],
        body: &mut Map<String, Value>,
    ) {
        let Some(Value::Array(files)) = map.get("files") else {
            return;
        };
        let listed: Vec<Value> = files
            .iter()
            .map(|file| {
                let mut kept = Map::new();
                let path = str_of(file, "path").unwrap_or("");
                kept.insert("path".into(), json!(path));
                let text = str_of(file, "text").unwrap_or("");
                kept.insert("bytes".into(), json!(text.len()));
                if let Some(appended) = file.get("appended") {
                    kept.insert("appended".into(), appended.clone());
                }
                if paths.iter().any(|p| p == path) {
                    // A named file is given whole or not at all: only the
                    // first level has room for whole texts.
                    if self.level.keep {
                        kept.insert("text".into(), json!(text));
                    } else {
                        kept.insert(
                            "text".into(),
                            json!({ "truncated": true, "bytes": text.len() }),
                        );
                    }
                }
                Value::Object(kept)
            })
            .collect();
        let listed = if self.level.keep || listed.len() <= 50 {
            Value::Array(listed)
        } else {
            self.generic("files", &Value::Array(listed))
        };
        body.insert("files".into(), listed);
    }

    fn check(&mut self, map: &Map<String, Value>, body: &mut Map<String, Value>) {
        let Some(Value::Array(sections)) = map.get("sections") else {
            return;
        };
        let mut problems: Vec<Value> = Vec::new();
        let mut notes = 0;
        let mut kept_sections = Vec::new();
        for section in sections {
            let mut kept = Map::new();
            for key in ["name", "status", "errors", "warnings", "reason"] {
                if let Some(value) = section.get(key) {
                    kept.insert(key.into(), self.text_of(value));
                }
            }
            kept_sections.push(Value::Object(kept));
            let name = section.get("name").cloned().unwrap_or(Value::Null);
            for problem in section
                .get("problems")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default()
            {
                if level_rank(str_of(problem, "level")) > 1 {
                    notes += 1;
                    continue;
                }
                let mut p = Map::new();
                p.insert("section".into(), name.clone());
                for key in [
                    "code", "level", "vendor", "subject", "file", "line", "message",
                ] {
                    if let Some(value) = problem.get(key)
                        && !value.is_null()
                    {
                        p.insert(key.into(), self.text_of(value));
                    }
                }
                problems.push(Value::Object(p));
            }
        }
        problems.sort_by_key(|p| level_rank(str_of(p, "level")));
        let sample = if self.level.keep {
            30
        } else {
            self.level.sample.min(30)
        };
        body.insert("sections".into(), Value::Array(kept_sections));
        body.insert(
            "problems".into(),
            json!({
                "count": problems.len(),
                "notes": notes,
                "first": problems.into_iter().take(sample).collect::<Vec<_>>(),
            }),
        );
        if let Some(Value::Object(allow)) = map.get("allow") {
            let len = |key: &str| allow.get(key).and_then(Value::as_array).map(Vec::len);
            body.insert(
                "allow".into(),
                json!({
                    "total": allow.get("total").cloned().unwrap_or(Value::Null),
                    "permanent": len("permanent"),
                    "expiring": len("expiring"),
                }),
            );
        }
    }
}

impl Summarizer {
    /// A finished build: what it made, how long each phase took, the
    /// ccache hits, the warnings, and the outcome of the KMI checks and
    /// the QEMU boot. The rest of build.json is in the stored document.
    fn build(&mut self, map: &Map<String, Value>, body: &mut Map<String, Value>) {
        if let Some(Value::Object(record)) = map.get("build")
            && record.contains_key("build_id")
        {
            let mut kept = Map::new();
            for key in [
                "build_id",
                "profile",
                "version",
                "kernel_release",
                "runner",
                "jobs_used",
                "total_seconds",
                "image_bytes",
            ] {
                if let Some(value) = record.get(key) {
                    kept.insert(key.into(), self.text_of(value));
                }
            }
            if let Some(Value::Array(phases)) = record.get("phases") {
                let phases: Vec<Value> = phases
                    .iter()
                    .map(|phase| json!({ "name": phase.get("name"), "seconds": phase.get("seconds") }))
                    .collect();
                kept.insert("phases".into(), self.picked("build.phases", phases));
            }
            if let Some(Value::Object(ccache)) = record.get("ccache") {
                let pick = |key: &str| ccache.get(key).cloned().unwrap_or(Value::Null);
                kept.insert(
                    "ccache".into(),
                    json!({ "hits": pick("hits"), "misses": pick("misses"), "hit_rate": pick("hit_rate") }),
                );
            }
            for key in ["warnings", "features", "modules"] {
                if let Some(Value::Array(items)) = record.get(key) {
                    let value = if key == "warnings" {
                        self.sample(&format!("build.{key}"), items, 10)
                    } else {
                        self.count(&format!("build.{key}"), &Value::Array(items.clone()))
                    };
                    kept.insert(key.into(), value);
                }
            }
            if let Some(value) = record.get("suppressed") {
                kept.insert("suppressed".into(), self.generic("build.suppressed", value));
            }
            body.insert("build".into(), Value::Object(kept));
        }
        if let Some(Value::Object(kmi)) = map.get("kmi")
            && kmi.contains_key("passed")
        {
            let mut kept = Map::new();
            kept.insert("passed".into(), kmi["passed"].clone());
            for key in ["failures", "warnings"] {
                if let Some(Value::Array(items)) = kmi.get(key) {
                    kept.insert(key.into(), self.sample(&format!("kmi.{key}"), items, 10));
                }
            }
            body.insert("kmi".into(), Value::Object(kept));
        }
    }

    /// `{count, first}` with at most `most` items (fewer at the later
    /// levels), the items cut like any text.
    fn sample(&mut self, path: &str, items: &[Value], most: usize) -> Value {
        let sample = if self.level.keep {
            most
        } else {
            self.level.sample.min(most)
        };
        if items.len() > sample {
            self.omitted.insert(path.to_string(), json!(items.len()));
        }
        json!({
            "count": items.len(),
            "first": items.iter().take(sample).map(|item| self.text_of(item)).collect::<Vec<_>>(),
        })
    }
}

/// Errors first, then warnings, then the rest.
fn level_rank(level: Option<&str>) -> u8 {
    match level {
        Some("error") => 0,
        Some("warning") => 1,
        Some("note") => 2,
        _ => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mcp() -> Value {
        json!({ "exit_code": 0, "stderr": [] })
    }

    fn big_array(n: usize) -> Value {
        Value::Array(
            (0..n)
                .map(|i| json!({ "id": format!("dir/feature_{i}"), "layer": "profile", "text": "x".repeat(100) }))
                .collect(),
        )
    }

    #[test]
    fn small_documents_stay_whole() {
        let doc = json!({ "schema_version": 1, "a": [1, 2], "b": "short" });
        let out = shape(&doc, &Rule::Generic, &Shape::default(), mcp());
        assert_eq!(out["a"], json!([1, 2]));
        assert_eq!(out["view"], "summary");
        assert!(out.get("omitted").is_none());
        assert_eq!(
            out.as_object().unwrap().keys().next().unwrap(),
            "schema_version"
        );
        assert_eq!(out.as_object().unwrap().keys().next_back().unwrap(), "mcp");
    }

    #[test]
    fn big_arrays_become_counts_with_a_sample() {
        let doc = json!({ "schema_version": 2, "items": big_array(100), "s": "y".repeat(600) });
        let out = shape(&doc, &Rule::Generic, &Shape::default(), mcp());
        assert_eq!(out["schema_version"], 2);
        assert_eq!(out["items"]["count"], 100);
        assert_eq!(out["items"]["first"].as_array().unwrap().len(), 10);
        assert_eq!(out["omitted"]["items"], 100);
        assert_eq!(out["s"].as_str().unwrap().chars().count(), 501);
    }

    #[test]
    fn every_summary_fits_the_limit() {
        // A document far over the limit in many keys at once.
        let mut doc = Map::new();
        doc.insert("schema_version".into(), json!(1));
        for i in 0..200 {
            doc.insert(format!("key_{i}"), big_array(50));
            doc.insert(format!("text_{i}"), json!("z".repeat(600)));
        }
        let doc = Value::Object(doc);
        for rule in [
            Rule::Generic,
            Rule::Plan,
            Rule::Profile,
            Rule::Check,
            Rule::Build,
            Rule::Render { paths: vec![] },
        ] {
            let out = shape(&doc, &rule, &Shape::default(), mcp());
            assert!(size(&out) <= SUMMARY_LIMIT, "{rule:?}: {}", size(&out));
            assert_eq!(out["mcp"], mcp());
        }
    }

    #[test]
    fn pages_shrink_and_say_where_to_go_on() {
        let features = Value::Array(
            (0..400)
                .map(|i| json!({ "id": format!("sched/f{i}"), "vendor": "lunar", "modes": ["builtin"], "branches": ["android16-6.12"], "aliases": [format!("alias{i}"), "x".repeat(200)] }))
                .collect(),
        );
        let doc =
            json!({ "schema_version": 1, "root": "/r", "features": features, "subsystems": [] });
        let page = Page {
            offset: 0,
            limit: 400,
        };
        let out = shape(
            &doc,
            &Rule::Features(FeatureFilter::default(), page),
            &Shape::default(),
            mcp(),
        );
        assert!(size(&out) <= SUMMARY_LIMIT);
        let shown = out["features"].as_array().unwrap().len();
        assert!(shown < 400 && shown > 0);
        assert_eq!(out["next_offset"], shown);
        assert_eq!(out["matched"], 400);
        let filter = FeatureFilter {
            query: Some("ALIAS39".into()),
            ..FeatureFilter::default()
        };
        let out = shape(
            &doc,
            &Rule::Features(
                filter,
                Page {
                    offset: 0,
                    limit: 50,
                },
            ),
            &Shape::default(),
            mcp(),
        );
        // alias39 and alias390..399
        assert_eq!(out["matched"], 11);
    }

    #[test]
    fn full_and_sections() {
        let doc = json!({ "schema_version": 1, "a": { "b": [1, 2, 3, 4] }, "c": 1 });
        let full = Shape {
            full: true,
            ..Shape::default()
        };
        let out = shape(&doc, &Rule::Generic, &full, mcp());
        assert_eq!(out["a"]["b"], json!([1, 2, 3, 4]));
        let sections = Shape {
            sections: vec!["a.b".into(), "nope".into()],
            offset: 1,
            limit: Some(2),
            ..Shape::default()
        };
        let out = shape(&doc, &Rule::Generic, &sections, mcp());
        assert_eq!(out["sections"]["a.b"]["items"], json!([2, 3]));
        assert_eq!(out["sections"]["a.b"]["next_offset"], 3);
        assert_eq!(out["missing"], json!(["nope"]));
        let huge = json!({ "schema_version": 1, "x": "q".repeat(70_000) });
        let out = shape(&huge, &Rule::Generic, &full, mcp());
        assert_eq!(out["truncated"], true);
    }

    #[test]
    fn errors_pass_through() {
        let doc = json!({ "schema_version": 1, "error": { "code": "profile.unknown" } });
        let out = shape(&doc, &Rule::Plan, &Shape::default(), mcp());
        assert_eq!(out["error"]["code"], "profile.unknown");
        assert_eq!(out["mcp"], mcp());
    }

    #[test]
    fn a_huge_error_still_fits() {
        let long = "\"".repeat(100_000);
        let next: Vec<_> = (0..100).map(|_| long.clone()).collect();
        let doc = json!({ "schema_version": 1, "error": {
            "code": "x", "message": long, "at": long, "why": long, "hint": long, "next": next, "exit_code": 4,
        } });
        let out = shape(&doc, &Rule::Generic, &Shape::default(), mcp());
        assert!(size(&out) <= SUMMARY_LIMIT, "{}", size(&out));
        assert_eq!(out["error"]["code"], "x");
        assert_eq!(out["error"]["exit_code"], 4);
    }

    #[test]
    fn rules_fall_back_on_unknown_shapes() {
        // `features` is not a list of objects with an id: generic.
        let doc = json!({ "schema_version": 9, "features": "renamed", "preflight": [1] });
        let out = shape(&doc, &Rule::Plan, &Shape::default(), mcp());
        assert_eq!(out["features"], "renamed");
        assert_eq!(out["preflight"], json!([1]));
    }

    #[test]
    fn check_keeps_errors_first() {
        let doc = json!({
            "schema_version": 1, "strict": false, "status": "fail",
            "sections": [
                { "name": "vendor", "status": "fail", "errors": 1, "warnings": 0, "reason": null, "input": "workdir",
                  "problems": [
                    { "code": "N-X", "level": "note", "message": "n" },
                    { "code": "W-X", "level": "warning", "message": "w" },
                    { "code": "E-X", "level": "error", "message": "e" }
                  ] }
            ],
            "allow": { "total": 3, "permanent": [1], "expiring": [] },
            "suppressed": {}
        });
        let out = shape(&doc, &Rule::Check, &Shape::default(), mcp());
        assert_eq!(out["problems"]["count"], 2);
        assert_eq!(out["problems"]["notes"], 1);
        assert_eq!(out["problems"]["first"][0]["code"], "E-X");
        assert_eq!(
            out["allow"],
            json!({ "total": 3, "permanent": 1, "expiring": 0 })
        );
        assert!(out["sections"][0].get("problems").is_none());
    }
}
