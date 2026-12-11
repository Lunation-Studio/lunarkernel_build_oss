// SPDX-License-Identifier: Apache-2.0
use super::{rewritten, rules};
use crate::{Options, check, check_with_options, fix_with_options};

#[test]
fn r1c_expands_array_values_in_array_inline_tables() {
    let input = "cond = [ { config = \"X\", on = [ \"a.c\", \"b.c\" ] } ]\n";
    assert_eq!(rules(input), ["R1b", "R1", "R1c"]);
    let finding = check(input).unwrap().pop().unwrap();
    assert_eq!(finding.line, 1);
    assert_eq!(finding.column, input.find("[ \"a.c\"").unwrap() + 1);
    assert_eq!(
        rewritten(input),
        "cond = [\n  {\n    config = \"X\",\n    on = [\n      \"a.c\",\n      \"b.c\",\n    ],\n  },\n]\n"
    );
}

#[test]
fn r1c_requires_complete_layout_even_for_one_element() {
    for (array, closing_gap) in [
        ("[ \"one\" ]", ""),
        ("[ \"one\", ]", ""),
        ("[\n      \"one\"\n    ]", ""),
        ("[\"one\",\n    ]", ""),
        ("[\n      \"one\", ]", ""),
        ("[\n      \"one\"\n      ,\n    ]", "\n"),
    ] {
        let input = format!("cond = [\n  {{\n    on = {array},\n  }},\n]\n");
        assert_eq!(rules(&input), ["R1c"], "{input}");
        assert_eq!(
            rewritten(&input),
            format!("cond = [\n  {{\n    on = [\n      \"one\",\n{closing_gap}    ],\n  }},\n]\n")
        );
    }
}

#[test]
fn r1c_applies_through_nested_tables_and_nested_arrays() {
    let input = "x = [[{ nested = { matrix = [[1], [2, 3]], values = [4] } }]]\n";
    assert_eq!(
        rules(input).iter().filter(|rule| **rule == "R1c").count(),
        4
    );
    assert_eq!(
        rewritten(input),
        "x = [\n  [\n    {\n      nested = {\n        matrix = [\n          [\n            1,\n          ],\n          [\n            2,\n            3,\n          ],\n        ],\n        values = [\n          4,\n        ],\n      },\n    },\n  ],\n]\n"
    );
}

#[test]
fn r1c_leaves_empty_arrays_and_arrays_outside_array_inline_tables_alone() {
    for input in [
        "[plain]\nx = [1]\n",
        "[t]\nx = {\n  nested = {\n    values = [2],\n  },\n  values = [1],\n}\n",
        "x = [\n  {\n    empty = [],\n    values = [\n      1,\n    ],\n  },\n]\n",
    ] {
        assert!(rules(input).is_empty(), "{input}");
        assert_eq!(rewritten(input), input);
    }
    assert_eq!(rules("x = [1, [2, 3], []]\n"), ["R9", "R9"]);
    assert_eq!(
        rewritten("x = [1, [2, 3], []]\n"),
        "x = [\n  1,\n  [\n    2,\n    3,\n  ],\n  [],\n]\n"
    );
    assert_eq!(
        rewritten("[t]\nx = { children = [{ on = [1] }], on = [2] }\n"),
        "[t]\nx = {\n  children = [\n    {\n      on = [\n        1,\n      ],\n    },\n  ],\n  on = [2],\n}\n"
    );
    assert_eq!(
        rewritten("x = [{ on = [1] }, [2]]\n"),
        "x = [\n  {\n    on = [\n      1,\n    ],\n  },\n  [2],\n]\n"
    );
}

#[test]
fn r1c_preserves_comment_attachments_bom_crlf_and_final_newlines() {
    let input = "x = [\n  {\n    # About z.\n    z = [\"last\"], # More about z.\n    # About a.\n    a = [\"first\", # About first.\n      # About second.\n      \"second\"],\n  },\n]\n";
    let expected = "x = [\n  {\n    # About a.\n    a = [\n      # About first.\n      \"first\",\n      # About second.\n      \"second\",\n    ],\n    # About z.\n    # More about z.\n    z = [\n      \"last\",\n    ],\n  },\n]\n";
    for nl in ["\n", "\r\n"] {
        for bom in ["", "\u{feff}"] {
            for final_newline in [false, true] {
                let input = if final_newline {
                    input
                } else {
                    input.trim_end()
                };
                let expected = if final_newline {
                    expected
                } else {
                    expected.trim_end()
                };
                assert_eq!(
                    rewritten(&format!("{bom}{}", input.replace('\n', nl))),
                    format!("{bom}{}", expected.replace('\n', nl))
                );
            }
        }
    }
}

#[test]
fn r1c_expands_arrays_in_tables_generated_from_headers() {
    let output = rewritten("[[cond]]\non = [\"a\"]\n[cond.child]\nmore = [[1]]\n");
    assert!(output.contains("on = [\n      \"a\",\n    ],"), "{output}");
    assert!(
        output.contains("more = [\n        [\n          1,\n        ],\n      ],"),
        "{output}"
    );
}

#[test]
fn r1c_still_applies_under_default_custom_and_file_order_exceptions() {
    let defaults = Options::default();
    let custom = Options {
        keep_order_keys: vec!["steps".into()],
        ..Options::default()
    };
    let file = Options {
        keep_order: true,
        ..Options::default()
    };
    for (key, options) in [
        ("preset", &defaults),
        ("defconfig", &defaults),
        ("vendor_slots", &defaults),
        ("steps", &custom),
        ("ordinary", &file),
    ] {
        let input = format!("{key} = [{{ z = [1], pattern = \"p\", a = [2] }}]\n");
        let findings = check_with_options(&input, options).unwrap();
        assert!(findings.iter().all(|finding| finding.rule != "R7"));
        assert_eq!(
            findings
                .iter()
                .filter(|finding| finding.rule == "R1c")
                .count(),
            2
        );
        let output = fix_with_options(&input, options).unwrap();
        assert_eq!(
            output,
            format!(
                "{key} = [\n  {{\n    z = [\n      1,\n    ],\n    pattern = \"p\",\n    a = [\n      2,\n    ],\n  }},\n]\n"
            )
        );
        assert!(check_with_options(&output, options).unwrap().is_empty());
        assert_eq!(fix_with_options(&output, options).unwrap(), output);
        assert_eq!(
            input.parse::<toml::Table>().unwrap(),
            output.parse::<toml::Table>().unwrap()
        );
    }
}

#[test]
fn r7_prioritizes_pattern_in_nested_inline_tables_with_attached_comments() {
    let input = "x = [{ a = 1, pattern = \"outer\", nested = {\n  a = 2,\n  # About pattern.\n  'pattern' = \"inner\",\n  name = \"n\",\n  kernels = [],\n  kind = \"k\",\n} }]\n";
    assert_eq!(
        rewritten(input),
        "x = [\n  {\n    pattern = \"outer\",\n    a = 1,\n    nested = {\n      name = \"n\",\n      kind = \"k\",\n      kernels = [],\n      # About pattern.\n      'pattern' = \"inner\",\n      a = 2,\n    },\n  },\n]\n"
    );
}
