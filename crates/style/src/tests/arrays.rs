// SPDX-License-Identifier: Apache-2.0
use super::{rewritten, rules};
use crate::check;

#[test]
fn r9_expands_multiple_elements_at_each_depth() {
    let input = "root = [1, 2]\n\n[table]\nitem = { nested = [[3, 4], [5]] }\n";
    let findings: Vec<_> = check(input)
        .unwrap()
        .into_iter()
        .filter(|finding| finding.rule == "R9")
        .map(|finding| (finding.line, finding.column))
        .collect();
    assert_eq!(findings, [(1, 8), (4, 19), (4, 20)]);
    assert_eq!(
        rewritten(input),
        "root = [\n  1,\n  2,\n]\n\n[table]\nitem = {\n  nested = [\n    [\n      3,\n      4,\n    ],\n    [5],\n  ],\n}\n"
    );
}

#[test]
fn r9_compacts_short_singletons_and_expands_multiple_authors() {
    let input = "authors = [\n  \"A\",\n  \"B\",\n]\nextern = [\n  \"lunar\",\n]\n\"r\\u0061nge\" = [1,2,]\n";
    assert_eq!(rules(input), ["R9", "R9"]);
    assert_eq!(
        rewritten(input),
        "authors = [\n  \"A\",\n  \"B\",\n]\nextern = [\"lunar\"]\n\"r\\u0061nge\" = [1, 2]\n"
    );
    assert_eq!(rewritten("x = [\n  [\n    1,\n  ],\n]\n"), "x = [[1]]\n");
    assert_eq!(
        rewritten("x = [[1, 2]]\n"),
        "x = [\n  [\n    1,\n    2,\n  ],\n]\n"
    );
    assert_eq!(
        rewritten("x = [{ authors = [1, 2], extern = [3], empty = [] }]\n"),
        "x = [\n  {\n    authors = [\n      1,\n      2,\n    ],\n    empty = [],\n    extern = [\n      3,\n    ],\n  },\n]\n"
    );
}

#[test]
fn r9_keeps_empty_arrays_compact() {
    assert_eq!(rewritten("x = [\n]\ny = [ [ ] ]\n"), "x = []\ny = [[]]\n");
}

#[test]
fn r9_counts_line_prefix_and_nested_trailing_comma_toward_width() {
    let fits = "a".repeat(91);
    let long = "a".repeat(92);
    let source = format!("x = [\"{fits}\"]\n");
    assert_eq!(source.trim_end().chars().count(), 99);
    assert_eq!(rewritten(&source), source);
    let source = format!("x = [\"{long}\"]\n");
    assert_eq!(source.trim_end().chars().count(), 100);
    assert_eq!(rewritten(&source), source);
    assert_eq!(
        rewritten(&format!("[t]\nx = {{ z = [\"{long}\"] }}\n")),
        format!("[t]\nx = {{\n  z = [\n    \"{long}\",\n  ],\n}}\n")
    );
    let source = format!("range = [\"{long}\", 2]\n");
    assert_eq!(rules(&source), ["R9"]);
    assert_eq!(
        rewritten(&source),
        format!("range = [\n  \"{long}\",\n  2,\n]\n")
    );
}

#[test]
fn r9_never_collapses_comments_or_multiline_string_contents() {
    for (input, expected) in [
        (
            "x = [ # Opening.\n  1,\n]\n",
            "x = [\n  # Opening.\n  1,\n]\n",
        ),
        (
            "range = [\n  1, # Inner.\n  2\n]\n",
            "range = [\n  # Inner.\n  1,\n  2,\n]\n",
        ),
        ("x = [\n  # Empty.\n]\n", "x = [\n  # Empty.\n]\n"),
        (
            "x = [\"\"\"a\n  b\"\"\"]\n",
            "x = [\n  \"\"\"a\n  b\"\"\",\n]\n",
        ),
        (
            "x = [\n  \"# Not a comment\",\n]\n",
            "x = [\"# Not a comment\"]\n",
        ),
    ] {
        assert_eq!(rewritten(input), expected);
    }
}
