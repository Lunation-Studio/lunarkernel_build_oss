// SPDX-License-Identifier: Apache-2.0
use super::rewritten_with_options;
use crate::{Options, check, check_with_options, fix_with_options};

pub(super) fn aligned() -> Options {
    Options {
        align_max_padding: 8,
        ..Options::default()
    }
}

fn rewritten(source: &str) -> String {
    rewritten_with_options(source, &aligned())
}

fn findings(source: &str, options: &Options) -> Vec<(usize, usize)> {
    check_with_options(source, options)
        .unwrap()
        .into_iter()
        .filter(|finding| finding.rule == "R8")
        .map(|finding| (finding.line, finding.column))
        .collect()
}

#[test]
fn r8_aligns_close_widths_and_reports_the_first_key_of_a_bad_run() {
    let input = "a = 1\nbbbb = 2\nccccccc = 3\n";
    assert_eq!(findings(input, &aligned()), [(1, 1)]);
    assert_eq!(rewritten(input), "a       = 1\nbbbb    = 2\nccccccc = 3\n");
    // The first key is already correct; the run is still reported there.
    assert_eq!(findings("a    = 1\nbbbb=2\n", &aligned()), [(1, 1)]);
}

#[test]
fn r8_a_long_middle_key_stands_alone_and_the_rest_still_align() {
    let long = "c".repeat(27);
    let input = format!(
        "aaaa                        = 1\nbbbb                        = 2\n{long} = 3\ndddd                        = 4\neeee                        = 5\n"
    );
    // Clusters are by width, not position: the four short keys form one run.
    assert_eq!(findings(&input, &aligned()), [(1, 1)]);
    assert_eq!(
        rewritten(&input),
        format!("aaaa = 1\nbbbb = 2\n{long} = 3\ndddd = 4\neeee = 5\n")
    );
}

#[test]
fn r8_a_lone_outlier_does_not_split_its_neighbours() {
    let input = "kind = 1\nbranch = 2\nkernel_project = 3\nprojects = 4\nurl = 5\n";
    assert_eq!(
        rewritten(input),
        "kind     = 1\nbranch   = 2\nkernel_project = 3\nprojects = 4\nurl      = 5\n"
    );
}

#[test]
fn r8_threshold_is_inclusive_and_uses_the_entire_run_range() {
    let input = "a=1\nbbbbbbbbb=2\ncccccccccc=3\ndddddddddddd=4\n";
    assert_eq!(findings(input, &aligned()), [(1, 1), (3, 1)]);
    assert_eq!(
        rewritten(input),
        "a         = 1\nbbbbbbbbb = 2\ncccccccccc   = 3\ndddddddddddd = 4\n"
    );
    // Differences from the previous key alone would incorrectly join all three.
    let input = "a = 1\nbbbbbb = 2\nccccccccccc = 3\n";
    assert_eq!(
        rewritten(input),
        "a      = 1\nbbbbbb = 2\nccccccccccc = 3\n"
    );
    let options = Options {
        align_max_padding: 2,
        ..Options::default()
    };
    assert_eq!(
        fix_with_options("a = 1\nbbb = 2\ncccc = 3\n", &options).unwrap(),
        "a   = 1\nbbb = 2\ncccc = 3\n"
    );
}

#[test]
fn r8_comments_continue_groups_but_blanks_and_headers_end_them() {
    let input = "a=1\n# About bbbb.\n# Still attached.\nbbbb = 2\n# Detached.\n \t\nc = 3\ndd = 4\n[next]\na = 5\n";
    assert_eq!(findings(input, &aligned()), [(1, 1), (7, 1)]);
    assert_eq!(
        rewritten(input),
        "a    = 1\n# About bbbb.\n# Still attached.\nbbbb = 2\n# Detached.\n \t\nc  = 3\ndd = 4\n\n[next]\na = 5\n"
    );
}

#[test]
fn r8_multiline_values_continue_the_parent_group_and_keep_value_bytes() {
    let input = "a=\"\"\"first\n\n# String content.\n  = stays here\nlast\"\"\"\nbbbb = [\n  1,\n\n  # An element.\n  2,\n]\ncc=0x1_abc\n";
    let expected = "a    = \"\"\"first\n\n# String content.\n  = stays here\nlast\"\"\"\nbbbb = [\n  1,\n\n  # An element.\n  2,\n]\ncc   = 0x1_abc\n";
    assert_eq!(findings(input, &aligned()), [(1, 1)]);
    assert_eq!(rewritten(input), expected);
}

#[test]
fn r8_nested_inline_table_groups_are_independent_even_inside_arrays() {
    let input = "[t]\na = {\n  a = 1,\n  bbb = 2,\n\n  cc = 3,\n  ddddddddddddddddddddddddddd = {\n    x=4,\n    yyyyy=5,\n  },\n}\nbbbbb = [\n  {\n    a=6,\n    bb=7,\n  },\n]\nccccc = 8\n";
    let expected = "[t]\na     = {\n  a   = 1,\n  bbb = 2,\n\n  cc = 3,\n  ddddddddddddddddddddddddddd = {\n    x     = 4,\n    yyyyy = 5,\n  },\n}\nbbbbb = [\n  {\n    a  = 6,\n    bb = 7,\n  },\n]\nccccc = 8\n";
    assert_eq!(rewritten(input), expected);
}

#[test]
fn r8_counts_written_unicode_keys_quotes_dots_and_escapes() {
    let input = "\"é\"=1\nzzzz = 2\n";
    // Three characters in the quoted key, even though its UTF-8 uses four bytes.
    assert_eq!(rewritten(input), "zzzz = 2\n\"é\"  = 1\n");
    let options = Options {
        keep_order: true,
        ..aligned()
    };
    assert_eq!(
        fix_with_options("\"a . b\"=1\n\"x\\u0079\"=2\n", &options).unwrap(),
        "\"a . b\"   = 1\n\"x\\u0079\" = 2\n"
    );
}

#[test]
fn r8_zero_never_aligns_and_normalizes_both_separator_gaps() {
    let options = Options {
        align_max_padding: 0,
        ..Options::default()
    };
    let input = "[t]\na\t=\t1\nbbb   =   {\n  a=1,\n  bb\t=  2,\n}\n";
    let expected = "[t]\na = 1\nbbb = {\n  a = 1,\n  bb = 2,\n}\n";
    assert_eq!(findings(input, &options), [(2, 1), (3, 1), (4, 3), (5, 3)]);
    assert_eq!(fix_with_options(input, &options).unwrap(), expected);
    assert!(check_with_options(expected, &options).unwrap().is_empty());
    assert_eq!(fix_with_options(expected, &options).unwrap(), expected);
}

#[test]
fn r8_idempotence_after_sorting_with_crlf_bom_and_no_final_newline() {
    let input = "# About z.\nz=1\n# About b.\nbbbbbbbbbbb=2\n# About a.\na=3\n";
    let expected = "# About a.\na = 3\n# About b.\nbbbbbbbbbbb = 2\n# About z.\nz = 1\n";
    for nl in ["\n", "\r\n"] {
        for bom in ["", "\u{feff}"] {
            for final_newline in [false, true] {
                let source = format!("{bom}{}", input.replace('\n', nl));
                let target = format!("{bom}{}", expected.replace('\n', nl));
                let source = if final_newline {
                    &source
                } else {
                    source.trim_end()
                };
                let target = if final_newline {
                    &target
                } else {
                    target.trim_end()
                };
                assert_eq!(rewritten(source), target);
            }
        }
    }
}

#[test]
fn r8_runs_under_all_ordering_exceptions() {
    let options = Options {
        keep_order: true,
        ..aligned()
    };
    assert_eq!(
        fix_with_options("zzzz=1\na=2\n", &options).unwrap(),
        "zzzz = 1\na    = 2\n"
    );
    for key in ["preset", "defconfig", "vendor_slots"] {
        let source = format!("[{key}]\nzzzz=1\na=2\n");
        assert_eq!(rewritten(&source), format!("[{key}]\nzzzz = 1\na    = 2\n"));
    }
    assert!(check("a = 1\n\nb = 2\n").unwrap().is_empty());
}

#[test]
fn r8_padding_does_not_wrap_an_otherwise_short_array() {
    let value = "x".repeat(92);
    let source = format!("a = [\"{value}\"]\nbbbbbbbbb = 2\n");
    assert!(source.lines().all(|line| line.chars().count() <= 100));
    let output = rewritten(&source);
    assert_eq!(
        output,
        format!("a         = [\"{value}\"]\nbbbbbbbbb = 2\n")
    );
    assert!(output.lines().next().unwrap().chars().count() > 100);
}
