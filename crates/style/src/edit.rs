// SPDX-License-Identifier: Apache-2.0
//! Edits of a document by key: replace a value, add a key, append items to
//! an array, or change or remove the inline table of an array that a key
//! picks out, in place. Everything else in the document stays as written:
//! the other values, their spellings and the comments. The result is laid out
//! with [`fix_with_options`](crate::fix_with_options), so it follows the style.

use anyhow::{Context, Result, bail, ensure};

use crate::rewrite::newline;
use crate::syntax::{Container, Document, Member, Section, indentation, starts_line};
use crate::{Options, comment_texts, fix_with_options};

/// One change to a document. A path is the decoded keys from the root, as
/// `toml` reports them (`["build", "make_vars", "LLVM"]`); a value or an item
/// is TOML value text (`"r547379"`, `["Image"]`, `{ file = "a" }`).
///
/// [`Edit::SetInItem`] and [`Edit::RemoveItem`] pick one item of an array of
/// inline tables, such as `vendor = [{ id = "a" }, { id = "b" }]`: the item
/// whose key `key` holds the string `equals` (compared decoded, so `"a"` and
/// `'a'` both match `a`). An item without `key` does not match; an item that is
/// not an inline table, a `key` that is not a string, or a number of matching
/// items other than one is an error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Edit {
    /// Replace the value at `path`, or add the key when the document has none.
    Set { path: Vec<String>, value: String },
    /// Append `items` at the end of the array at `path`.
    Append {
        path: Vec<String>,
        items: Vec<String>,
    },
    /// In the item of the array at `path` that `key` = `equals` picks out,
    /// replace the value at `item_path` (keys from the item), or add the key
    /// when the item has none.
    SetInItem {
        path: Vec<String>,
        key: String,
        equals: String,
        item_path: Vec<String>,
        value: String,
    },
    /// Remove the item of the array at `path` that `key` = `equals` picks
    /// out. Comment lines above the item stay (the layout puts a trailing
    /// comment there too). Removing the only item leaves an empty array, `[]`.
    RemoveItem {
        path: Vec<String>,
        key: String,
        equals: String,
    },
}

/// Apply `edits` in order and lay the result out with `options`. A path that
/// goes through a value that is not a table, an [`Edit::Set`] of a whole
/// `[section]` table, an [`Edit::Append`] to a value that is not an array, an
/// item edit whose key does not pick out exactly one item, or an edit that
/// would drop a comment (one inside a replaced value, or inside a removed item
/// or after it on its last line) is an error, and nothing is returned.
pub fn edit(source: &str, edits: &[Edit], options: &Options) -> Result<String> {
    let comments: Vec<String> = comment_texts(&Document::parse(source)?)
        .into_iter()
        .map(str::to_owned)
        .collect();
    // The style's layout first: one key per member, tables as one-part
    // [section] headers or inline tables, no dotted keys.
    let mut text = fix_with_options(source, options)?;
    for edit in edits {
        let path = match edit {
            Edit::Set { path, .. }
            | Edit::Append { path, .. }
            | Edit::SetInItem { path, .. }
            | Edit::RemoveItem { path, .. } => path.join("."),
        };
        let edited = apply(&text, edit).with_context(|| format!("cannot edit {path}"))?;
        // Laid out again before the next edit, which looks for keys in the
        // style's layout (a key added as `a.b = 1` is nested here).
        text = fix_with_options(&edited, options).with_context(|| {
            format!("the edit of {path} leaves a document that cannot be laid out")
        })?;
    }
    let output = text;
    let kept: Vec<String> = comment_texts(&Document::parse(&output)?)
        .into_iter()
        .map(str::to_owned)
        .collect();
    ensure!(
        kept == comments,
        "the edit would drop a comment inside a replaced value or a removed item; \
         edit the file by hand"
    );
    Ok(output)
}

/// Where a path leads in a document laid out by the style.
enum Place<'d> {
    /// The member whose value the path names.
    Found(&'d Member),
    /// The path names a whole `[section]` table.
    Section,
    /// The document has the keys up to `at` (exclusive) only; the next key is
    /// missing from `parent`.
    Missing { parent: Parent<'d>, at: usize },
}

enum Parent<'d> {
    Root(&'d Section),
    Section(&'d Section),
    Inline(&'d Member),
}

fn apply(text: &str, edit: &Edit) -> Result<String> {
    let document = Document::parse(text)?;
    match edit {
        Edit::Set { path, value } => match locate(&document, path)? {
            Place::Found(member) => Ok(splice(text, member.value.span.clone(), value)),
            Place::Section => bail!("it is a [section] table"),
            Place::Missing { parent, at } => {
                let entry = format!("{} = {value}", key_text(&path[at..]));
                Ok(insert(text, &parent, &entry))
            }
        },
        Edit::Append { path, items } => {
            let Place::Found(member) = locate(&document, path)? else {
                bail!("the document has no array there");
            };
            let Some(container) = member.value.container.as_ref().filter(|c| !c.inline) else {
                bail!("the value is not an array");
            };
            Ok(add_members(text, container, items))
        }
        Edit::SetInItem {
            path,
            key,
            equals,
            item_path,
            value,
        } => {
            ensure!(!item_path.is_empty(), "the path in the item is empty");
            let (container, index) = pick(text, &document, path, key, equals)?;
            match descend(&container.members[index], item_path, 0)? {
                Place::Found(member) => Ok(splice(text, member.value.span.clone(), value)),
                Place::Missing { parent, at } => {
                    let entry = format!("{} = {value}", key_text(&item_path[at..]));
                    Ok(insert(text, &parent, &entry))
                }
                Place::Section => unreachable!("an item holds no [section] table"),
            }
        }
        Edit::RemoveItem { path, key, equals } => {
            let (container, index) = pick(text, &document, path, key, equals)?;
            Ok(splice(text, item_range(text, container, index), ""))
        }
    }
}

/// The array at `path` and the index of its one item whose `key` holds the
/// string `equals`.
fn pick<'d>(
    text: &str,
    document: &'d Document<'_>,
    path: &[String],
    key: &str,
    equals: &str,
) -> Result<(&'d Container, usize)> {
    let Place::Found(member) = locate(document, path)? else {
        bail!("the document has no array there");
    };
    let Some(container) = member.value.container.as_ref().filter(|c| !c.inline) else {
        bail!("the value is not an array");
    };
    let mut matching = Vec::new();
    for (index, item) in container.members.iter().enumerate() {
        let Some(table) = item.value.container.as_ref().filter(|c| c.inline) else {
            bail!("item {} is not an inline table", index + 1);
        };
        let Some(found) = find(&table.members, key)? else {
            continue;
        };
        let raw = &text[found.value.span.clone()];
        let Some(decoded) = decode_string(raw) else {
            bail!("{key} = {raw} in item {} is not a string", index + 1);
        };
        if decoded == equals {
            matching.push(index);
        }
    }
    ensure!(!matching.is_empty(), "no item has {key} = {equals:?}");
    ensure!(
        matching.len() == 1,
        "{} items have {key} = {equals:?}",
        matching.len()
    );
    Ok((container, matching[0]))
}

/// The string that TOML value text `raw` spells, or `None` when it is not a
/// string.
fn decode_string(raw: &str) -> Option<String> {
    let table: toml::Table = format!("v = {raw}").parse().ok()?;
    match table.get("v")? {
        toml::Value::String(string) => Some(string.clone()),
        _ => None,
    }
}

/// The text to remove with item `index` of `container`: the item and its
/// comma. An item that starts its line goes with its whole lines, up to the
/// end of the line that holds its comma, a comment there included (the final
/// comment check then refuses the edit). The last item without a comma takes
/// the comma before it instead.
fn item_range(text: &str, container: &Container, index: usize) -> std::ops::Range<usize> {
    let item = &container.members[index];
    let (start, end) = (item.start(), item.value.span.end);
    // The parser records the comma after each item, so item `index` has
    // comma `index` when it has one.
    let comma = container.commas.get(index).copied();
    let after = comma.map_or(end, |comma| comma + 1);
    let rest = &text[after..line_end(text, after)];
    let rest_is_free = rest.trim().is_empty() || rest.trim_start().starts_with('#');
    if starts_line(text, start) && rest_is_free && line_end(text, after) <= container.close {
        return crate::syntax::line_start(text, start)..line_end(text, after);
    }
    if comma.is_none() && index > 0 {
        let before = container.commas[index - 1];
        return before..end;
    }
    let spaces = text[after..].len() - text[after..].trim_start_matches([' ', '\t']).len();
    start..after + spaces
}

fn locate<'d>(document: &'d Document<'_>, path: &[String]) -> Result<Place<'d>> {
    ensure!(!path.is_empty(), "the path is empty");
    let root = &document.sections[0];
    if let Some(member) = find(&root.members, &path[0])? {
        return descend(member, path, 1);
    }
    let section = document.sections[1..].iter().find(|section| {
        section
            .header
            .as_ref()
            .is_some_and(|h| !h.array && h.key.len() == 1 && h.key[0].name == path[0])
    });
    let Some(section) = section else {
        return Ok(Place::Missing {
            parent: Parent::Root(root),
            at: 0,
        });
    };
    if path.len() == 1 {
        return Ok(Place::Section);
    }
    match find(&section.members, &path[1])? {
        Some(member) => descend(member, path, 2),
        None => Ok(Place::Missing {
            parent: Parent::Section(section),
            at: 1,
        }),
    }
}

fn descend<'d>(member: &'d Member, path: &[String], at: usize) -> Result<Place<'d>> {
    if at == path.len() {
        return Ok(Place::Found(member));
    }
    let Some(container) = member.value.container.as_ref().filter(|c| c.inline) else {
        bail!("{} is not a table", path[..at].join("."));
    };
    match find(&container.members, &path[at])? {
        Some(next) => descend(next, path, at + 1),
        None => Ok(Place::Missing {
            parent: Parent::Inline(member),
            at,
        }),
    }
}

fn find<'d>(members: &'d [Member], name: &str) -> Result<Option<&'d Member>> {
    ensure!(
        members.iter().all(|member| member.key.len() == 1),
        "the document has dotted keys after the layout"
    );
    Ok(members.iter().find(|member| member.key[0].name == name))
}

/// `entry` (`key = value`) added to `parent`: as the last line of the root
/// or of a section, or as the last member of an inline table.
fn insert(text: &str, parent: &Parent<'_>, entry: &str) -> String {
    match parent {
        Parent::Root(section) | Parent::Section(section) => {
            let offset = match (section.members.last(), &section.header) {
                (Some(last), _) => line_end(text, last.value.span.end),
                (None, Some(header)) => line_end(text, header.span.end),
                (None, None) => section.body.end,
            };
            let nl = newline(text);
            let lead = if text[..offset].is_empty() || text[..offset].ends_with('\n') {
                ""
            } else {
                nl
            };
            splice(text, offset..offset, &format!("{lead}{entry}{nl}"))
        }
        Parent::Inline(member) => {
            let container = member
                .value
                .container
                .as_ref()
                .expect("an inline table has a container");
            add_members(text, container, &[entry.to_owned()])
        }
    }
}

/// `entries` (array items or `key = value` members) added after the last
/// member of `container`. When the last member and the closing bracket are on
/// lines of their own, each entry gets a line after the last member's line,
/// at its indentation, so that a comment between it and the bracket stays
/// below; otherwise they follow the last member after a comma and the layout
/// pass lays the container out.
fn add_members(text: &str, container: &Container, entries: &[String]) -> String {
    if entries.is_empty() {
        return text.to_owned();
    }
    let Some(last) = container.members.last() else {
        return splice(text, container.close..container.close, &entries.join(", "));
    };
    let end = last.value.span.end;
    let comma = container
        .commas
        .last()
        .copied()
        .filter(|comma| *comma >= end);
    let after = comma.map_or(end, |comma| comma + 1);
    let own_lines = starts_line(text, last.start()) && text[after..container.close].contains('\n');
    if !own_lines {
        return splice(text, end..end, &format!(", {}", entries.join(", ")));
    }
    let indent = indentation(text, last.start());
    let nl = newline(text);
    let at = line_end(text, after);
    let lines: String = entries
        .iter()
        .map(|entry| format!("{indent}{entry},{nl}"))
        .collect();
    let mut out = String::with_capacity(text.len() + lines.len() + 1);
    out.push_str(&text[..end]);
    if comma.is_none() {
        out.push(',');
    }
    out.push_str(&text[end..at]);
    out.push_str(&lines);
    out.push_str(&text[at..]);
    out
}

/// The offset after the line break that ends the line holding `offset`, or
/// the end of `text`.
fn line_end(text: &str, offset: usize) -> usize {
    text[offset..]
        .find('\n')
        .map_or(text.len(), |index| offset + index + 1)
}

fn splice(text: &str, range: std::ops::Range<usize>, with: &str) -> String {
    let mut out = String::with_capacity(text.len() + with.len());
    out.push_str(&text[..range.start]);
    out.push_str(with);
    out.push_str(&text[range.end..]);
    out
}

/// `path` (decoded keys) as a dotted TOML key on one line: bare keys where
/// TOML allows them, otherwise basic strings with `"`, `\\` and control
/// characters escaped.
pub fn key_text(path: &[String]) -> String {
    path.iter()
        .map(|name| {
            if !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                name.clone()
            } else {
                quoted_key(name)
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

fn quoted_key(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 2);
    out.push('"');
    for ch in name.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            ch if ch.is_control() => out.push_str(&format!("\\u{:04X}", u32::from(ch))),
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(path: &[&str], value: &str) -> Edit {
        Edit::Set {
            path: path.iter().map(|s| (*s).to_owned()).collect(),
            value: value.to_owned(),
        }
    }

    fn append(path: &[&str], items: &[&str]) -> Edit {
        Edit::Append {
            path: path.iter().map(|s| (*s).to_owned()).collect(),
            items: items.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    fn set_in(path: &[&str], id: &str, item_path: &[&str], value: &str) -> Edit {
        Edit::SetInItem {
            path: path.iter().map(|s| (*s).to_owned()).collect(),
            key: "id".to_owned(),
            equals: id.to_owned(),
            item_path: item_path.iter().map(|s| (*s).to_owned()).collect(),
            value: value.to_owned(),
        }
    }

    fn remove(path: &[&str], id: &str) -> Edit {
        Edit::RemoveItem {
            path: path.iter().map(|s| (*s).to_owned()).collect(),
            key: "id".to_owned(),
            equals: id.to_owned(),
        }
    }

    const SOURCE: &str = "\
arch = \"arm64\"
id = \"android16-6.12\"

[kmi]
# The vendor lists of the project.
symbol_lists = [
  \"gki/aarch64/symbols\",
  \"android/abi_gki_aarch64_qcom\",
]

[toolchain]
# Pinned on purpose.
clang = \"r536225\"
manifest = {
  branch = \"common-android16-6.12\",
  url = \"https://android.googlesource.com/kernel/manifest\",
}

[build]
make_vars = {
  LLVM = \"1\",
}
";

    fn run(edits: &[Edit]) -> String {
        edit(SOURCE, edits, &Options::default()).unwrap()
    }

    #[test]
    fn a_value_is_replaced_and_its_comment_stays() {
        let out = run(&[set(&["toolchain", "clang"], "\"r547379\"")]);
        assert_eq!(out, SOURCE.replace("r536225", "r547379"));
    }

    #[test]
    fn a_nested_value_is_replaced() {
        let out = run(&[set(&["toolchain", "manifest", "branch"], "\"main\"")]);
        assert_eq!(out, SOURCE.replace("\"common-android16-6.12\"", "\"main\""));
    }

    #[test]
    fn missing_keys_are_added_where_they_belong() {
        let out = run(&[
            set(&["kernel"], "\"6.12\""),
            set(&["build", "make_vars", "LLVM_IAS"], "\"1\""),
            set(&["build", "targets"], "[\"Image\"]"),
            set(&["expect", "rust"], "true"),
            set(&["toolchain", "manifest", "a.b"], "1"),
        ]);
        let table: toml::Table = out.parse().unwrap();
        assert_eq!(table["kernel"].as_str(), Some("6.12"));
        assert_eq!(table["build"]["make_vars"]["LLVM_IAS"].as_str(), Some("1"));
        assert_eq!(table["build"]["make_vars"]["LLVM"].as_str(), Some("1"));
        assert_eq!(table["build"]["targets"][0].as_str(), Some("Image"));
        assert_eq!(table["expect"]["rust"].as_bool(), Some(true));
        assert_eq!(table["toolchain"]["manifest"]["a.b"].as_integer(), Some(1));
        assert!(out.contains("[expect]\nrust = true\n"), "{out}");
        assert!(
            out.contains("# Pinned on purpose.\nclang = \"r536225\""),
            "{out}"
        );
        assert_eq!(crate::check(&out).unwrap(), Vec::new());
    }

    #[test]
    fn items_are_appended_to_an_array() {
        let out = run(&[append(&["kmi", "symbol_lists"], &["\"x\"", "\"y\""])]);
        assert!(
            out.contains(
                "symbol_lists = [\n  \"gki/aarch64/symbols\",\n  \"android/abi_gki_aarch64_qcom\",\n  \"x\",\n  \"y\",\n]"
            ),
            "{out}"
        );
        let one_line = "a = [\"x\"]\nb = []\n";
        let out = edit(
            one_line,
            &[append(&["a"], &["\"y\""]), append(&["b"], &["1"])],
            &Options::default(),
        )
        .unwrap();
        assert_eq!(out, "a = [\n  \"x\",\n  \"y\",\n]\nb = [1]\n");
    }

    #[test]
    fn new_members_take_the_indentation_and_stay_above_a_closing_comment() {
        let source = "a = [\n  \"x\",\n  # End of the project's items.\n]\n";
        let out = edit(source, &[append(&["a"], &["\"y\""])], &Options::default()).unwrap();
        assert_eq!(
            out,
            "a = [\n  \"x\",\n  \"y\",\n  # End of the project's items.\n]\n"
        );
        // A member of an inline table, which the layout then sorts.
        let source = "[build]\nmake_vars = {\n  A = \"1\",\n  C = \"1\",\n}\n";
        let out = edit(
            source,
            &[set(&["build", "make_vars", "B"], "\"1\"")],
            &Options::default(),
        )
        .unwrap();
        assert_eq!(
            out,
            "[build]\nmake_vars = {\n  A = \"1\",\n  B = \"1\",\n  C = \"1\",\n}\n"
        );
    }

    #[test]
    fn a_document_with_crlf_line_ends_keeps_them() {
        let source = "a = [\r\n  \"x\",\r\n  \"z\",\r\n]\r\n\r\n[t]\r\nm = {\r\n  a = 1,\r\n  c = 3,\r\n}\r\n";
        let out = edit(
            source,
            &[
                append(&["a"], &["\"y\""]),
                set(&["t", "m", "b"], "2"),
                set(&["t", "n"], "1"),
            ],
            &Options::default(),
        )
        .unwrap();
        assert!(!out.replace("\r\n", "").contains('\n'), "{out:?}");
        assert!(
            out.contains("  \"y\",\r\n") && out.contains("  b = 2,\r\n"),
            "{out:?}"
        );
    }

    #[test]
    fn keys_are_quoted_on_one_line() {
        let path = ["t", "own\nkey", "a\"b\\c", "", "x.y", "\u{7f}"].map(String::from);
        assert_eq!(
            key_text(&path),
            "t.\"own\\nkey\".\"a\\\"b\\\\c\".\"\".\"x.y\".\"\\u007F\""
        );
        let out = edit(
            "[t]\nx = 1\n",
            &[set(&["t", "own\nkey"], "2")],
            &Options::default(),
        )
        .unwrap();
        let table: toml::Table = out.parse().unwrap();
        assert_eq!(table["t"]["own\nkey"].as_integer(), Some(2), "{out}");
    }

    #[test]
    fn edits_that_cannot_be_placed_are_refused() {
        let options = Options::default();
        assert!(edit(SOURCE, &[set(&["kmi"], "1")], &options).is_err());
        assert!(edit(SOURCE, &[set(&["arch", "x"], "1")], &options).is_err());
        assert!(edit(SOURCE, &[append(&["arch"], &["1"])], &options).is_err());
        assert!(edit(SOURCE, &[append(&["nothing"], &["1"])], &options).is_err());
        // The comment inside the replaced array would be lost.
        let commented = "a = [\n  # one\n  1,\n]\n";
        let err = edit(commented, &[set(&["a"], "2")], &options).unwrap_err();
        assert!(format!("{err:#}").contains("drop a comment"), "{err:#}");
    }

    #[test]
    fn a_document_without_root_keys_gets_one() {
        let out = edit("[a]\nb = 1\n", &[set(&["c"], "2")], &Options::default()).unwrap();
        assert_eq!(out, "c = 2\n\n[a]\nb = 1\n");
    }

    const VENDOR: &str = "\
# Vendor trees.
vendor = [
  # The plugins.
  {
    id = \"lunar-plugins\",
    tag = \"v0.5.0\",
    url = \"https://example.com/plugins\",
  },
  {
    id = \"drivers\",
    url = \"https://example.com/drivers\",
  },
  {
    id = \"tools\",
    tag = \"v1\",
  },
]
# After the vendor trees.
";

    fn vendor(edits: &[Edit]) -> Result<String> {
        edit(VENDOR, edits, &Options::default())
    }

    #[test]
    fn a_key_of_the_picked_item_is_replaced() {
        let out = vendor(&[set_in(&["vendor"], "lunar-plugins", &["tag"], "\"v0.6.0\"")]).unwrap();
        assert_eq!(out, VENDOR.replace("v0.5.0", "v0.6.0"));
    }

    #[test]
    fn a_missing_key_is_added_to_the_picked_item_in_the_style_order() {
        // `tag` goes between `id` and `url`.
        let out = vendor(&[set_in(&["vendor"], "drivers", &["tag"], "\"v2\"")]).unwrap();
        assert_eq!(
            out,
            VENDOR.replace(
                "    id = \"drivers\",\n",
                "    id = \"drivers\",\n    tag = \"v2\",\n"
            )
        );
        // A nested key in the item.
        let out = vendor(&[set_in(&["vendor"], "tools", &["pin", "rev"], "\"abc\"")]).unwrap();
        let table: toml::Table = out.parse().unwrap();
        assert_eq!(table["vendor"][2]["pin"]["rev"].as_str(), Some("abc"));
        assert_eq!(crate::check(&out).unwrap(), Vec::new());
    }

    #[test]
    fn an_item_is_removed_and_the_comments_around_it_stay() {
        let first = vendor(&[remove(&["vendor"], "lunar-plugins")]).unwrap();
        assert_eq!(
            first,
            "# Vendor trees.\nvendor = [\n  # The plugins.\n  {\n    id = \"drivers\",\n    url = \"https://example.com/drivers\",\n  },\n  {\n    id = \"tools\",\n    tag = \"v1\",\n  },\n]\n# After the vendor trees.\n"
        );
        let middle = vendor(&[remove(&["vendor"], "drivers")]).unwrap();
        assert_eq!(
            middle,
            VENDOR.replace(
                "  {\n    id = \"drivers\",\n    url = \"https://example.com/drivers\",\n  },\n",
                ""
            )
        );
        let last = vendor(&[remove(&["vendor"], "tools")]).unwrap();
        assert_eq!(
            last,
            VENDOR.replace("  {\n    id = \"tools\",\n    tag = \"v1\",\n  },\n", "")
        );
    }

    #[test]
    fn removing_the_only_item_leaves_an_empty_array() {
        let options = Options::default();
        let multi_line = "[project]\nvendor = [\n  {\n    id = \"a\",\n  },\n]\n";
        let out = edit(multi_line, &[remove(&["project", "vendor"], "a")], &options).unwrap();
        assert_eq!(out, "[project]\nvendor = []\n");
        let one_line = "vendor = [{ id = \"a\", tag = \"v1\" }]\n";
        let out = edit(one_line, &[remove(&["vendor"], "a")], &options).unwrap();
        assert_eq!(out, "vendor = []\n");
    }

    #[test]
    fn items_written_on_one_line_are_edited_and_laid_out() {
        let options = Options::default();
        let source =
            "# Trees.\nvendor = [{ id = \"a\", tag = \"v1\" }, { id = \"b\" }] # The end.\n";
        let laid_out = "# Trees.\n# The end.\nvendor = [\n  {\n    id = \"a\",\n    tag = \"v1\",\n  },\n  {\n    id = \"b\",\n  },\n]\n";
        assert_eq!(fix_with_options(source, &options).unwrap(), laid_out);
        let out = edit(
            source,
            &[set_in(&["vendor"], "b", &["tag"], "\"v2\"")],
            &options,
        )
        .unwrap();
        assert_eq!(
            out,
            laid_out.replace("    id = \"b\",\n", "    id = \"b\",\n    tag = \"v2\",\n")
        );
        let out = edit(source, &[remove(&["vendor"], "a")], &options).unwrap();
        assert_eq!(
            out,
            "# Trees.\n# The end.\nvendor = [\n  {\n    id = \"b\",\n  },\n]\n"
        );
        let out = edit(source, &[remove(&["vendor"], "b")], &options).unwrap();
        assert_eq!(
            out,
            "# Trees.\n# The end.\nvendor = [\n  {\n    id = \"a\",\n    tag = \"v1\",\n  },\n]\n"
        );
    }

    #[test]
    fn an_item_edit_needs_exactly_one_match() {
        let err = vendor(&[remove(&["vendor"], "nothing")]).unwrap_err();
        assert!(format!("{err:#}").contains("no item has id"), "{err:#}");
        let err = vendor(&[set_in(&["vendor"], "nothing", &["tag"], "\"v\"")]).unwrap_err();
        assert!(format!("{err:#}").contains("no item has id"), "{err:#}");
    }

    #[test]
    fn an_item_edit_refuses_two_matches() {
        let twice = "vendor = [{ id = \"a\" }, { id = 'a', tag = \"v1\" }]\n";
        let options = Options::default();
        let err = edit(twice, &[remove(&["vendor"], "a")], &options).unwrap_err();
        assert!(format!("{err:#}").contains("2 items have id"), "{err:#}");
        let err = edit(
            twice,
            &[set_in(&["vendor"], "a", &["tag"], "\"v\"")],
            &options,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("2 items have id"), "{err:#}");
    }

    #[test]
    fn an_item_edit_needs_a_string_key_and_inline_tables() {
        let options = Options::default();
        let number = "vendor = [{ id = 1 }, { id = \"a\" }]\n";
        let err = edit(number, &[remove(&["vendor"], "1")], &options).unwrap_err();
        assert!(format!("{err:#}").contains("is not a string"), "{err:#}");
        let strings = "vendor = [\"a\"]\n";
        assert!(edit(strings, &[remove(&["vendor"], "a")], &options).is_err());
        assert!(vendor(&[remove(&["nothing"], "a")]).is_err());
        assert!(vendor(&[set_in(&["vendor"], "tools", &[], "1")]).is_err());
        // The key is compared decoded: a literal string and an escape.
        let spelled = "vendor = [{ id = 'C:\\a' }, { id = \"\\u0062\" }]\n";
        let out = edit(spelled, &[remove(&["vendor"], "C:\\a")], &options).unwrap();
        assert_eq!(out, "vendor = [\n  {\n    id = \"\\u0062\",\n  },\n]\n");
        let out = edit(spelled, &[remove(&["vendor"], "b")], &options).unwrap();
        assert_eq!(out, "vendor = [\n  {\n    id = 'C:\\a',\n  },\n]\n");
        // An item without the key does not match.
        let without = "vendor = [{ url = \"u\" }, { id = \"a\" }]\n";
        let out = edit(without, &[remove(&["vendor"], "a")], &options).unwrap();
        assert_eq!(out, "vendor = [\n  {\n    url = \"u\",\n  },\n]\n");
    }

    #[test]
    fn an_item_edit_that_would_drop_a_comment_is_refused() {
        let commented = "vendor = [\n  {\n    id = \"a\",\n    # Pinned for the release.\n    tag = [\n      # The old tag.\n      \"v1\",\n    ],\n  },\n  {\n    id = \"b\",\n  },\n]\n";
        let options = Options::default();
        let err = edit(commented, &[remove(&["vendor"], "a")], &options).unwrap_err();
        assert!(format!("{err:#}").contains("drop a comment"), "{err:#}");
        let err = edit(
            commented,
            &[set_in(&["vendor"], "a", &["tag"], "\"v2\"")],
            &options,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("drop a comment"), "{err:#}");
        // The comment above the replaced value stays.
        let out = edit(commented, &[remove(&["vendor"], "b")], &options).unwrap();
        assert!(
            out.contains("# Pinned for the release.") && out.contains("# The old tag."),
            "{out}"
        );
    }
}
