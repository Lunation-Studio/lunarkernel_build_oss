// SPDX-License-Identifier: Apache-2.0
use super::{rewritten, rules};

#[test]
fn merged_table_header_comments_follow_their_assignments() {
    for (input, expected) in [
        (
            "[a.b]\nx = 1\n# about c\n[a.c]\ny = 2\n",
            "[a]\nb = {\n  x = 1,\n}\n# about c\nc = {\n  y = 2,\n}\n",
        ),
        (
            "[a]\nx = 1\n[a.b]\ny = 2\n# about c\n[a.c]\nz = 3\n",
            "[a]\nb = {\n  y = 2,\n}\n# about c\nc = {\n  z = 3,\n}\nx = 1\n",
        ),
        (
            "[a.z]\nx = 1\n# about b\n# more about b\n[a.b]\ny = 2\n",
            "[a]\n# about b\n# more about b\nb = {\n  y = 2,\n}\nz = {\n  x = 1,\n}\n",
        ),
        (
            "# about c\n[a.b.c]\nx = 1\n# about d\n[a.b.d]\ny = 2\n",
            "[a]\nb = {\n  # about c\n  c = {\n    x = 1,\n  },\n  # about d\n  d = {\n    y = 2,\n  },\n}\n",
        ),
        (
            "a.b = 1\n# about a.c\n[a.c]\nx = 2\n",
            "[a]\nb = 1\n# about a.c\nc = {\n  x = 2,\n}\n",
        ),
        (
            "[a.b]\n# same comment\n[a.c]\n# same comment\n[a.d]\n",
            "[a]\nb = {}\n# same comment\nc = {}\n# same comment\nd = {}\n",
        ),
    ] {
        assert_eq!(rewritten(input), expected, "{input}");
    }
}

#[test]
fn array_header_comments_follow_each_element_including_empty_elements() {
    for (input, expected) in [
        (
            "# first a\n[[a]]\nx = 1\n# second a\n[[a]]\nx = 2\n",
            "a = [\n  # first a\n  {\n    x = 1,\n  },\n  # second a\n  {\n    x = 2,\n  },\n]\n",
        ),
        (
            "# first a\n[[a]]\n# second a\n[[a]]\n",
            "a = [\n  # first a\n  {},\n  # second a\n  {},\n]\n",
        ),
        (
            "[[a]]\nx = 1\n# about nested b\n[[a.b]]\ny = 2\n# about second b\n[[a.b]]\ny = 3\n",
            "a = [\n  {\n    b = [\n      # about nested b\n      {\n        y = 2,\n      },\n      # about second b\n      {\n        y = 3,\n      },\n    ],\n    x = 1,\n  },\n]\n",
        ),
        (
            "[[a]]\n# first x\nx = 1\n[[a]]\n# second x\nx = 2\n",
            "a = [\n  {\n    # first x\n    x = 1,\n  },\n  {\n    # second x\n    x = 2,\n  },\n]\n",
        ),
    ] {
        assert_eq!(rewritten(input), expected, "{input}");
    }
}

#[test]
fn moved_root_array_comments_leave_the_previous_table() {
    let input = "[other]\nx = 1\n# about a\n[[a]]\ny = 2\n";
    assert_eq!(
        rewritten(input),
        "a = [\n  # about a\n  {\n    y = 2,\n  },\n]\n\n[other]\nx = 1\n"
    );
}

#[test]
fn retained_header_comments_stay_with_their_headers() {
    for (input, expected) in [
        (
            "[a]\nx = 1\n# about z\n[z]\nx = 2\n[a.b]\ny = 3\n",
            "[a]\nb = {\n  y = 3,\n}\nx = 1\n\n# about z\n[z]\nx = 2\n",
        ),
        (
            "[a.b]\ny = 2\n# about a\n[a]\nx = 1\n",
            "# about a\n[a]\nb = {\n  y = 2,\n}\nx = 1\n",
        ),
        (
            "[a.b]\nx = 1\n# about c\n[c]\nx = 2\n",
            "[a]\nb = {\n  x = 1,\n}\n\n# about c\n[c]\nx = 2\n",
        ),
        (
            "[[a.b]]\nx = 1\n# about a\n[a]\ny = 2\n",
            "# about a\n[a]\nb = [\n  {\n    x = 1,\n  },\n]\ny = 2\n",
        ),
    ] {
        assert_eq!(rewritten(input), expected, "{input}");
    }
}

#[test]
fn r4_moved_header_comments_keep_the_same_attachments() {
    for (input, expected) in [
        (
            "[a.b] # about b\nx = 1\n[a.c] # about c\ny = 2\n",
            "[a]\n# about b\nb = {\n  x = 1,\n}\n# about c\nc = {\n  y = 2,\n}\n",
        ),
        (
            "[[a]] # first a\nx = 1\n[[a]] # second a\nx = 2\n",
            "a = [\n  # first a\n  {\n    x = 1,\n  },\n  # second a\n  {\n    x = 2,\n  },\n]\n",
        ),
        (
            "[other]\nx = 1\n[[a]] # about a\ny = 2\n",
            "a = [\n  # about a\n  {\n    y = 2,\n  },\n]\n\n[other]\nx = 1\n",
        ),
        (
            "[a]\nx = 1\n[z] # about z\nx = 2\n[a.b]\ny = 3\n",
            "[a]\nb = {\n  y = 3,\n}\nx = 1\n\n# about z\n[z]\nx = 2\n",
        ),
    ] {
        for nl in ["\n", "\r\n"] {
            assert_eq!(
                rewritten(&input.replace('\n', nl)),
                expected.replace('\n', nl),
                "{input}"
            );
        }
    }
}

#[test]
fn empty_parent_headers_have_a_newline_before_appended_children() {
    assert_eq!(rewritten("[a]\n[a.b]\n"), "[a]\nb = {}\n");
    assert_eq!(rewritten("[a.b]\n[a]"), "[a]\nb = {}\n");
    assert_eq!(rewritten("  [a]\n[a.b]"), "  [a]\nb = {}\n");

    for child in [
        "[a.b]\n",
        "[a.b]\nx = 1\n",
        "[[a.b]]\n",
        "[[a.b]]\nx = 1\n",
        "[a.b.c]\n",
        "[a.b.c]\nx = 1\n",
    ] {
        for gap in ["", "\n", " \t\n\t \n"] {
            for input in [format!("[a]\n{gap}{child}"), format!("{child}{gap}[a]\n")] {
                for nl in ["\n", "\r\n"] {
                    for final_newline in [false, true] {
                        let input = if final_newline {
                            input.as_str()
                        } else {
                            input.trim_end_matches('\n')
                        };
                        let input = input.replace('\n', nl);
                        for bom in ["", "\u{feff}"] {
                            let output = rewritten(&format!("{bom}{input}"));
                            let content = output.strip_prefix(bom).unwrap();
                            assert!(
                                content
                                    .trim_start_matches(['\r', '\n'])
                                    .starts_with(&format!("[a]{nl}")),
                                "{output}"
                            );
                            assert!(!content.contains("[a.b"), "{output}");
                            assert!(!content.contains('\u{feff}'), "{output}");
                            if nl == "\r\n" {
                                assert!(!output.replace(nl, "").contains('\n'), "{output}");
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn merged_table_separators_preserve_r7_groups_without_trailing_inline_gaps() {
    for gap in ["\n", "\n\n", "\n\n\n", " \t\n\t \n"] {
        let blank_lines = "\n".repeat(gap.bytes().filter(|byte| *byte == b'\n').count());
        for (z_body, b_body, z_value, b_value) in [
            ("x = 1\n", "y = 2\n", "{\n  x = 1,\n}", "{\n  y = 2,\n}"),
            ("", "", "{}", "{}"),
        ] {
            for parent in ["", "[a]\n"] {
                let input = format!("{parent}[a.z]\n{z_body}{gap}[a.b]\n{b_body}");
                let expected = format!("[a]\nz = {z_value}\n{blank_lines}b = {b_value}\n");
                for nl in ["\n", "\r\n"] {
                    assert_eq!(
                        rewritten(&input.replace('\n', nl)),
                        expected.replace('\n', nl)
                    );
                }
            }
        }
    }
}

#[test]
fn root_array_separators_preserve_r7_groups() {
    for gap in ["\n", "\n\n", "\n\n\n", " \t\n\t \n"] {
        let blank_lines = "\n".repeat(gap.bytes().filter(|byte| *byte == b'\n').count());
        for (body, value) in [("x = 1\n", "{\n    x = 1,\n  }"), ("", "{}")] {
            let input = format!("[[z]]\n{body}{gap}[[a]]\n{body}");
            let expected = format!("z = [\n  {value},\n]\n{blank_lines}a = [\n  {value},\n]\n");
            assert_eq!(rewritten(&input), expected);
        }
    }
}

#[test]
fn header_comments_and_blank_boundaries_remain_distinct() {
    let input = "[a.z]\nx = 1\n# stays with z\n\n\n# about b\n[a.b]\ny = 2\n";
    assert_eq!(
        rewritten(input),
        "[a]\nz = {\n  x = 1,\n  # stays with z\n}\n\n\n# about b\nb = {\n  y = 2,\n}\n"
    );
}

#[test]
fn array_element_separators_stay_between_elements() {
    let input = "[[a]]\nx = 1\n\n\n# second element\n[[a]]\nx = 2\n";
    assert_eq!(
        rewritten(input),
        "a = [\n  {\n    x = 1,\n  },\n\n\n  # second element\n  {\n    x = 2,\n  },\n]\n"
    );
}

#[test]
fn separators_next_to_retained_headers_are_emitted_once() {
    for (input, expected) in [
        (
            "[[z]]\nx = 1\n\n\n[other]\ny = 2\n",
            "z = [\n  {\n    x = 1,\n  },\n]\n\n\n[other]\ny = 2\n",
        ),
        (
            "[a.b]\nx = 1\n\n\n[other]\ny = 2\n",
            "[a]\nb = {\n  x = 1,\n}\n\n\n[other]\ny = 2\n",
        ),
        (
            "[other]\ny = 2\n\n\n[[a]]\nx = 1\n",
            "\n\na = [\n  {\n    x = 1,\n  },\n]\n\n[other]\ny = 2\n",
        ),
        (
            "[other]\ny = 2\n\n\n[a.b.c]\nx = 1\n",
            "[other]\ny = 2\n\n\n[a]\nb = {\n  c = {\n    x = 1,\n  },\n}\n",
        ),
    ] {
        assert_eq!(rewritten(input), expected, "{input}");
    }
}

#[test]
fn final_blank_lines_stay_outside_generated_inline_tables() {
    for (input, expected) in [
        ("[a.b]\nx = 1\n\n\n", "[a]\nb = {\n  x = 1,\n}\n\n\n"),
        (
            "[[a]]\nx = 1\n\n\n",
            "a = [\n  {\n    x = 1,\n  },\n]\n\n\n",
        ),
        ("[a.b]\n\n\n", "[a]\nb = {}\n\n\n"),
    ] {
        assert_eq!(rewritten(input), expected);
    }
}

#[test]
fn r10_separates_tables_with_a_blank_line() {
    let input = "a = 1\n[one]\nb = 2\n# about two\n[two]\nc = 3\n";
    assert_eq!(rules(input), ["R10", "R10"]);
    assert_eq!(
        rewritten(input),
        "a = 1\n\n[one]\nb = 2\n\n# about two\n[two]\nc = 3\n"
    );
    assert!(rules("# top\n[one]\nb = 2\n\n[two]\n").is_empty());
}
