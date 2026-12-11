// SPDX-License-Identifier: Apache-2.0
use crate::{
    Options, check, check_with_options, dotted_key_count, fix, fix_with_options, validate_values,
};

mod alignment;
mod arrays;
mod detached;
mod headers;
mod nested_arrays;
mod sections;

fn rules(source: &str) -> Vec<&'static str> {
    check(source)
        .unwrap()
        .into_iter()
        .map(|finding| finding.rule)
        .collect()
}

fn rewritten(source: &str) -> String {
    rewritten_with_options(source, &Options::default())
}

fn rewritten_with_options(source: &str, options: &Options) -> String {
    let output = fix_with_options(source, options)
        .unwrap_or_else(|error| panic!("{error:#}\ninput:\n{source}"));
    assert!(
        check_with_options(&output, options).unwrap().is_empty(),
        "{output}"
    );
    assert_eq!(fix_with_options(&output, options).unwrap(), output);
    let before: toml::Table = source.parse().unwrap();
    let after: toml::Table = output.parse().unwrap();
    assert_eq!(before, after, "{output}");
    assert_eq!(
        crate::comment_texts(&crate::syntax::Document::parse(source).unwrap()),
        crate::comment_texts(&crate::syntax::Document::parse(&output).unwrap()),
        "{output}"
    );
    output
}

#[test]
fn r1_expands_nonempty_inline_tables_recursively() {
    let input = "[t]\nx = { z = 1, a = { b = 2 } }\n";
    assert_eq!(rules(input), ["R1", "R7", "R1"]);
    assert_eq!(
        rewritten(input),
        "[t]\nx = {\n  a = {\n    b = 2,\n  },\n  z = 1,\n}\n"
    );
}

#[test]
fn r1_accepts_empty_and_expanded_tables_and_alignment() {
    for input in [
        "[t]\nx = {}\n",
        "[t]\nx = {\n  name = 2,\n  z    = 1,\n}\n",
        "[t]\nx = {\n  # Empty but documented.\n}\n",
    ] {
        let options = alignment::aligned();
        assert!(check_with_options(input, &options).unwrap().is_empty());
        assert_eq!(fix_with_options(input, &options).unwrap(), input);
    }
}

#[test]
fn r1_rejects_each_incomplete_layout() {
    for input in [
        "x = { a = 1,\n}\n",
        "x = {\n  a = 1, b = 2,\n}\n",
        "x = {\n  a = 1\n}\n",
        "x = {\n  a = 1, }\n",
    ] {
        assert!(rules(input).contains(&"R1"));
        rewritten(input);
    }
}

#[test]
fn r1b_requires_multiline_arrays_and_trailing_commas() {
    for input in ["x = [{}, {}]\n", "x = [[{}]]\n"] {
        assert!(rules(input).contains(&"R1b"));
        rewritten(input);
    }
    for input in [
        "x = [\n  1, 2\n]\n",
        "x = [1,\n  2, ]\n",
        "x = [\n  1\n  ,\n]\n",
    ] {
        assert!(rules(input).contains(&"R9"));
        rewritten(input);
    }
    assert_eq!(rewritten("x = [\n1, 2\n]\n"), "x = [\n  1,\n  2,\n]\n");
}

#[test]
fn accepts_compact_singletons_empty_arrays_and_expanded_arrays() {
    for input in [
        "x = [1]\n",
        "range = [1, 2]\n",
        "x = []\n",
        "x = [\n  1,\n  2,\n]\n",
        "x = [\n  {},\n]\n",
    ] {
        assert!(rules(input).is_empty());
        assert_eq!(fix(input).unwrap(), input);
    }
}

#[test]
fn long_single_line_arrays_expand_with_trailing_commas() {
    let value = "a".repeat(100);
    let source = format!("x = [\"{value}\"]\n");
    assert_eq!(rules(&source), ["R9"]);
    assert_eq!(rewritten(&source), format!("x = [\n  \"{value}\",\n]\n"));
    assert_eq!(rewritten("x = [1, 2]\n"), "x = [\n  1,\n  2,\n]\n");
}

#[test]
fn r2_moves_root_array_tables_before_first_header() {
    let input =
        "version = 1\n\n[flags]\nz = 2\na = 1\n\n[[object]]\nz = 3\na = 4\n\n[[object]]\nz = 5\n";
    assert_eq!(rules(input), ["R7", "R2", "R7", "R2"]);
    let output = rewritten(input);
    assert!(output.find("object = [").unwrap() < output.find("[flags]").unwrap());
    assert!(output.contains("a = 4,\n    z = 3,"));
    assert!(output.contains("},\n\n  {\n    z = 5,"), "{output}");
    assert!(output.ends_with("\n\n[flags]\na = 1\nz = 2\n"), "{output}");
}

#[test]
fn r2_accepts_inline_table_arrays_and_ordinary_headers() {
    assert!(rules("x = [\n  {\n    a = 1,\n  },\n]\n\n[flags]\nz = 2\n").is_empty());
}

#[test]
fn r3_merges_nested_headers_before_r7_sorts_the_moved_entries() {
    let input = "[a]\nz = 1\ny = 2\n\n[a.b.c]\nz = 3\na = 4\n\n[other]\ny = 5\n\n[a.b.d]\ny = 6\n";
    assert_eq!(rules(input), ["R7", "R3", "R7", "R3"]);
    let output = rewritten(input);
    assert!(output.starts_with("[a]\ny = 2\nz = 1\n\nb = {"), "{output}");
    assert!(output.find("c = {").unwrap() < output.find("d = {").unwrap());
    assert!(output.contains("a = 4,\n    z = 3,"));
    assert!(output.contains("},\n\n  d = {"), "{output}");
    assert!(output.contains("\n\n[other]\ny = 5\n"));
}

#[test]
fn r3_creates_missing_parents_and_recognizes_quoted_dots() {
    let input = "[\"a.b\".c]\nx = 1\n";
    assert_eq!(rules(input), ["R3"]);
    let output = rewritten(input);
    assert!(output.starts_with("[\"a.b\"]\nc = {\n"));
    assert!(rules("[\"a.b\"]\nx = 1\n").is_empty());
}

#[test]
fn synthesized_parents_preserve_blank_groups_before_later_headers() {
    let input = "[a.b]\nx = 1\n\n\n[z]\ny = 2\n";
    let output = rewritten(input);
    assert!(output.contains("\n\n\n[z]\ny = 2\n"), "{output}");
}

#[test]
fn r2_r3_resolve_nested_arrays_to_the_latest_parent_element() {
    let input = "[[a]]\nname = \"first\"\n[a.meta]\nx = 1\n[[a.b]]\nz = 2\n[[a.b]]\nz = 3\n[a.b.meta]\nx = 4\n[[a]]\nname = \"second\"\n[[a.b]]\nz = 5\n";
    assert!(rules(input).contains(&"R2"));
    assert!(rules(input).contains(&"R3"));
    let output = rewritten(input);
    assert!(output.starts_with("a = [\n"));
    assert!(output.contains("meta = {\n"));
}

#[test]
fn parent_headers_can_follow_their_children() {
    let input = "[a.b]\nz = 1\n\n[other]\nx = 2\n\n[a]\nz = 3\n";
    let output = rewritten(input);
    assert!(output.find("[other]").unwrap() < output.find("[a]").unwrap());
    assert!(output.contains("[a]\nb = {"));
}

#[test]
fn dotted_keys_do_not_conflict_with_generated_inline_tables() {
    for input in [
        "a.b = 1\n[a.c]\nx = 2\n",
        "a.b.x = 1\n[a.b.c]\ny = 2\n",
        "[a]\nb.x = 1\n[a.b.c]\ny = 2\n",
        "a.b.x = 1\n[[a.b.c]]\ny = 2\n[[a.b.c]]\ny = 3\n",
    ] {
        rewritten(input);
    }
    assert_eq!(rules("a.b = 1\n"), ["R12"]);
    assert_eq!(
        dotted_key_count("a.b = { c.d = 1 }\n\"a.b\" = 2\n").unwrap(),
        2
    );
}

#[test]
fn r4_moves_comments_above_entries_headers_and_elements() {
    for input in [
        "x = 1 # Keep this.\n",
        "[a] # Header.\nx = 1\n",
        "x = [\n  1, # Element.\n]\n",
        "x = [1, 2, # Second.\n]\n",
        "x = {a = 1, # First.\nb = 2} # Whole.\n",
        "x = [ # Opening.\n  1,\n] # Closing.\n",
        "x = \"\"\"first\nlast\"\"\" # Multiline value.\n",
    ] {
        assert!(rules(input).contains(&"R4"));
        rewritten(input);
    }
    assert_eq!(
        rewritten("  x = 1 # Keep this.\n"),
        "  # Keep this.\n  x = 1\n"
    );
}

#[test]
fn r4_ignores_standalone_comments_and_hashes_in_strings() {
    let input = "# First.\nx = \"# String\"\ny = \"\"\"first\n# Still a string\nlast\"\"\"\n";
    assert!(rules(input).is_empty());
    assert_eq!(fix(input).unwrap(), input);
}

#[test]
fn r5_converts_only_safe_single_line_strings() {
    for (input, expected) in [
        ("x = 'hello'\n", "x = \"hello\"\n"),
        ("x = ''\n", "x = \"\"\n"),
        ("x = \"C:\\\\path\\\\file\"\n", "x = 'C:\\path\\file'\n"),
    ] {
        assert_eq!(rules(input), ["R5"]);
        assert_eq!(rewritten(input), expected);
    }
}

#[test]
fn r5_keeps_escapes_apostrophes_double_quotes_and_multiline_strings() {
    for input in [
        "x = \"plain\"\n",
        "x = 'C:\\path'\n",
        "x = 'say \"hi\"'\n",
        "x = \"line\\nnext\"\n",
        "x = \"\\u0041\"\n",
        "x = \"C:\\\\it's\"\n",
        "x = \"\\\\path\\t\"\n",
        "x = '''plain'''\n",
        "x = \"\"\"plain\"\"\"\n",
    ] {
        assert!(rules(input).is_empty(), "{input}");
        assert_eq!(fix(input).unwrap(), input);
    }
}

#[test]
fn r6_only_lowercases_hex_integer_digits() {
    let input = "x = 0xA_BC\ny = \"0xFF\"\nz = 0o777\n";
    assert_eq!(rules(input), ["R6"]);
    assert_eq!(rewritten(input), "x = 0xa_bc\ny = \"0xFF\"\nz = 0o777\n");
    assert!(rules("x = 0xff\ny = \"0xFF\"\n").is_empty());
}

#[test]
fn r7_sorts_root_and_header_entries_without_reordering_headers() {
    let input = "z = 1\npattern = \"x\"\nkernels = []\nkind = 2\nname = 3\nb = 4\na = 5\n\n[z_table]\nz = 6\na = 7\npattern = \"y\"\n\n[a_table]\nb = 8\na = 9\n";
    assert!(rules(input).iter().all(|rule| matches!(*rule, "R7" | "R8")));
    assert_eq!(
        rewritten(input),
        "name = 3\nkind = 2\nkernels = []\npattern = \"x\"\na = 5\nb = 4\nz = 1\n\n[z_table]\npattern = \"y\"\na = 7\nz = 6\n\n[a_table]\na = 9\nb = 8\n"
    );
    let finding = &check("z = 1\na = 2\n").unwrap()[0];
    assert_eq!((finding.rule, finding.line, finding.column), ("R7", 2, 1));
    assert_eq!(
        finding.message,
        "order keys: title, name, kind, kernels, pattern, then by key text"
    );
}

#[test]
fn r7_compares_unquoted_decoded_key_text_in_byte_order() {
    let input = "\"é\" = 1\nz = 2\na = 3\nB = 4\n\"\" = 5\n\"p\\u0061ttern\" = \"x\"\n\"kernels\" = []\n\"k\\u0069nd\" = 6\n'name' = 7\n";
    assert_eq!(
        rewritten(input),
        "'name' = 7\n\"k\\u0069nd\" = 6\n\"kernels\" = []\n\"p\\u0061ttern\" = \"x\"\n\"\" = 5\nB = 4\na = 3\nz = 2\n\"é\" = 1\n"
    );
}

#[test]
fn r7_sorts_inline_tables_at_any_depth_including_inside_arrays() {
    let input = "x = [[{ z = 1, a = { z = 2, name = 3 } }, { z = 4, a = 5 }]]\n";
    assert_eq!(rules(input).iter().filter(|rule| **rule == "R7").count(), 3);
    assert_eq!(
        rewritten(input),
        "x = [\n  [\n    {\n      a = {\n        name = 3,\n        z = 2,\n      },\n      z = 1,\n    },\n    {\n      a = 5,\n      z = 4,\n    },\n  ],\n]\n"
    );
}

#[test]
fn r7_tombi_repro_keeps_each_comment_directly_above_its_entry() {
    let input = "[s]\nt = {\n  # about z\n  z = 1,\n  # about a\n  a = 2,\n}\n";
    assert_eq!(rules(input), ["R7"]);
    assert_eq!(
        rewritten(input),
        "[s]\nt = {\n  # about a\n  a = 2,\n  # about z\n  z = 1,\n}\n"
    );
}

#[test]
fn r7_moves_consecutive_comment_lines_and_r4_comments_with_entries() {
    let input = "# About z.\n# More about z.\nz = 1\n# About a.\na = 2 # More about a.\n";
    assert_eq!(
        rewritten(input),
        "# About a.\n# More about a.\na = 2\n# About z.\n# More about z.\nz = 1\n"
    );
}

#[test]
fn r7_respects_root_blank_groups_and_unattached_comments() {
    let input = "# About z.\nz = 1\n# About y.\ny = 2\n# Standalone boundary.\n\n# About d.\nd = 3\nc = 4\n \t\nname = 5\na = 6\n";
    assert_eq!(
        rewritten(input),
        "# About y.\ny = 2\n# About z.\nz = 1\n# Standalone boundary.\n\nc = 4\n# About d.\nd = 3\n \t\nname = 5\na = 6\n"
    );
}

#[test]
fn r7_respects_inline_table_blank_groups_and_unattached_comments() {
    let input = "[s]\nt = {\n  z = 1,\n  y = 2,\n  # Standalone boundary.\n \t\n  d = 3,\n  c = 4,\n\n  name = 5,\n  a = 6,\n}\n";
    assert_eq!(
        rewritten(input),
        "[s]\nt = {\n  y = 2,\n  z = 1,\n  # Standalone boundary.\n \t\n  c = 4,\n  d = 3,\n\n  name = 5,\n  a = 6,\n}\n"
    );
}

#[test]
fn r7_accepts_sorted_groups_in_any_relative_order_and_empty_tables() {
    for input in [
        "name = 1\nkind = 2\nkernels = []\npattern = \"x\"\nA = 3\na = 4\nz = 5\n",
        "z = 1\n\na = 2\n",
        "z = 1\n# Boundary.\n\nname = 2\n",
        "[s]\nt = {\n  z = 1,\n\n  a = 2,\n}\n",
        "[s]\nt = {\n  # Empty.\n}\n",
        "[z]\nz = 1\n\n[a]\na = {}\n",
    ] {
        assert!(rules(input).is_empty(), "{input}");
        assert_eq!(fix(input).unwrap(), input);
    }
}

#[test]
fn r7_ignores_blank_lines_and_comment_text_inside_multiline_values() {
    let input = "z = \"\"\"first\n\n# This is string content.\na = 9\nlast\"\"\"\na = 1\n";
    assert_eq!(rules(input), ["R7"]);
    assert_eq!(
        rewritten(input),
        "a = 1\nz = \"\"\"first\n\n# This is string content.\na = 9\nlast\"\"\"\n"
    );
}

#[test]
fn r7_preserves_bom_crlf_comments_and_missing_final_newline() {
    let input = "\u{feff}# About z.\r\nz = 1\r\n# About a.\r\na = 2";
    assert_eq!(
        rewritten(input),
        "\u{feff}# About a.\r\na = 2\r\n# About z.\r\nz = 1"
    );
}

#[test]
fn r7_default_key_exceptions_preserve_header_tables_and_all_descendants() {
    for key in ["preset", "defconfig", "vendor_slots"] {
        let input = format!(
            "[{key}]\nz = {{ z = 1, a = 2 }}\na = [{{ z = 3, a = 4 }}]\n[{key}.nested]\nz = 5\na = 6\n[ordinary]\nz = 7\na = 8\n"
        );
        assert_eq!(
            rules(&input).iter().filter(|rule| **rule == "R7").count(),
            1
        );
        let output = rewritten(&input);
        assert!(
            output.starts_with(&format!("[{key}]\nz = {{\n  z = 1,\n  a = 2,\n}}\na = [")),
            "{output}"
        );
        assert!(output.contains("z = 3,\n    a = 4,"), "{output}");
        assert!(
            output.contains("nested = {\n  z = 5,\n  a = 6,"),
            "{output}"
        );
        assert!(output.contains("[ordinary]\na = 8\nz = 7\n"), "{output}");
    }
}

#[test]
fn r7_default_key_exceptions_apply_to_inline_tables_inside_arrays() {
    let input = "x = [{ vendor_slots = { z = 1, a = { z = 2, a = 3 } }, preset = [{ z = 4, a = 5 }], defconfig = { z = 6, a = 7 }, other = { z = 8, a = 9 } }]\n";
    let output = rewritten(input);
    assert!(
        output.contains("defconfig = {\n      z = 6,\n      a = 7,"),
        "{output}"
    );
    assert!(
        output.contains("other = {\n      a = 9,\n      z = 8,"),
        "{output}"
    );
    assert!(output.contains("z = 4,\n        a = 5,"), "{output}");
    assert!(
        output.contains(
            "vendor_slots = {\n      z = 1,\n      a = {\n        z = 2,\n        a = 3,"
        ),
        "{output}"
    );
}

#[test]
fn r7_preserves_protected_dotted_assignments_and_sorts_their_parent() {
    let input = "preset.z = 1\npreset.a = 2\na = 3\n";
    assert_eq!(rewritten(input), "a = 3\n\n[preset]\nz = 1\na = 2\n");
    let input = "[t]\nx.preset.z = 1\nx.preset.a = 2\na = 3\n";
    assert_eq!(
        rewritten(input),
        "[t]\na = 3\nx = {\n  preset = {\n    z = 1,\n    a = 2,\n  },\n}\n"
    );
}

#[test]
fn r7_whole_document_exception_still_fixes_other_rules() {
    let options = Options {
        keep_order: true,
        ..Options::default()
    };
    let input = "[t]\nz = { z = 0xFF, a = 'text' }\na = 2\n[b]\nz = 3\na = 4\n";
    assert!(
        check_with_options(input, &options)
            .unwrap()
            .iter()
            .all(|finding| finding.rule != "R7")
    );
    let output = fix_with_options(input, &options).unwrap();
    assert_eq!(
        output,
        "[t]\nz = {\n  z = 0xff,\n  a = \"text\",\n}\na = 2\n\n[b]\nz = 3\na = 4\n"
    );
    assert!(check_with_options(&output, &options).unwrap().is_empty());
    assert_eq!(fix_with_options(&output, &options).unwrap(), output);
}

#[test]
fn r7_puts_title_before_the_other_priority_keys() {
    let input = "z = 1\nname = 2\ntitle = 3\na = 4\n";
    assert_eq!(rewritten(input), "title = 3\nname = 2\na = 4\nz = 1\n");
    // A dotted key starting with `title` is not the title.
    assert_eq!(
        rewritten("a = 1\ntitle.x = 2\n"),
        "a = 1\n\n[title]\nx = 2\n"
    );
}

#[test]
fn r7_whole_document_exception_moves_only_title_to_the_front_of_its_group() {
    let options = Options {
        keep_order: true,
        ..Options::default()
    };
    let input = "[enable]\nsymbol = \"X\"\ntitle = \"T\"\ndepends = {\n  all = [\"B\"],\n  any = [\"A\"],\n}\n\n[o]\nz = 1\na = 2\n\nb = 3\ntitle = \"U\"\nx = {\n  b = 1,\n  title = 2,\n}\n";
    let findings = check_with_options(input, &options).unwrap();
    let r7: Vec<_> = findings
        .iter()
        .filter(|finding| finding.rule == "R7")
        .map(|finding| (finding.line, finding.message))
        .collect();
    assert_eq!(
        r7,
        [
            (
                3,
                "put title first; the file keeps the written order of its other keys"
            ),
            (
                14,
                "put title first; the file keeps the written order of its other keys"
            ),
        ]
    );
    // Written order otherwise, nested tables included; the title does not
    // cross the blank line.
    assert_eq!(
        rewritten_with_options(input, &options),
        "[enable]\ntitle = \"T\"\nsymbol = \"X\"\ndepends = {\n  all = [\"B\"],\n  any = [\"A\"],\n}\n\n[o]\nz = 1\na = 2\n\ntitle = \"U\"\nb = 3\nx = {\n  b = 1,\n  title = 2,\n}\n"
    );
    // A protected table keeps a key named title where it is written.
    let protected = "[preset]\nz = 1\ntitle = 2\n";
    assert!(check_with_options(protected, &options).unwrap().is_empty());
    assert!(check(protected).unwrap().is_empty());
}

#[test]
fn r7_custom_key_exceptions_replace_defaults() {
    let options = Options {
        keep_order_keys: vec!["pipeline".into()],
        ..Options::default()
    };
    let input = "[t]\npreset = { z = 1, a = 2 }\npipeline = { z = { z = 3, a = 4 }, a = 5 }\n";
    let output = fix_with_options(input, &options).unwrap();
    assert_eq!(
        output,
        "[t]\npipeline = {\n  z = {\n    z = 3,\n    a = 4,\n  },\n  a = 5,\n}\npreset = {\n  a = 2,\n  z = 1,\n}\n"
    );
    assert!(check_with_options(&output, &options).unwrap().is_empty());
    assert_eq!(fix_with_options(&output, &options).unwrap(), output);
}

#[test]
fn fixes_preserve_comments_blank_groups_and_multiline_string_bytes() {
    let input = "# File.\n[a]\nz = 1 # Attached.\n\n\n[a.b]\n# Child.\ns = \"\"\"first\n  unchanged\nlast\"\"\"\n\n\n[c]\nq = { x = 2 }\n# Final.\n";
    let output = rewritten(input);
    for comment in ["# File.", "# Attached.", "# Child.", "# Final."] {
        assert_eq!(output.matches(comment).count(), 1);
    }
    assert!(output.contains("\"\"\"first\n  unchanged\nlast\"\"\""));
    assert!(output.contains("\n\n\n[c]"), "{output}");
}

#[test]
fn fixes_are_idempotent_across_all_rules_and_crlf() {
    let input =
        "[a]\r\nx = 'plain' # Attached.\r\n[a.b]\r\nx = [0xFF, { y = 2 }]\r\n[[z]]\r\nx = 3\r\n";
    let output = rewritten(input);
    assert!(!output.replace("\r\n", "").contains('\n'));
}

#[test]
fn fixes_preserve_a_leading_byte_order_mark() {
    let input = "\u{feff}x = 1 # Keep.\n";
    let output = rewritten(input);
    assert!(output.starts_with("\u{feff}# Keep.\n"));
}

#[test]
fn value_guard_accepts_moves_and_rejects_changed_values() {
    let input = "[a]\nz = 1\n[a.b]\nx = 2\n[[object]]\nname = \"first\"\n";
    let before: toml::Table = input.parse().unwrap();
    let output = rewritten(input);
    assert!(validate_values(&before, &output).is_ok());
    assert!(validate_values(&before, &output.replace("x = 2", "x = 3")).is_err());
    assert!(validate_values(&before, "not valid TOML").is_err());
}

#[test]
fn nan_does_not_trigger_a_false_value_guard_failure() {
    let output = fix("x = nan\ny = { z = +nan }\n").unwrap();
    assert!(check(&output).unwrap().is_empty());
    assert_eq!(fix(&output).unwrap(), output);
}

#[test]
fn invalid_documents_are_rejected() {
    for input in ["x = [", "x = 1\nx = 2\n", "x = \"\\q\"\n", "[a]\n[a]\n"] {
        assert!(check(input).is_err(), "{input}");
        assert!(fix(input).is_err(), "{input}");
    }
}

#[test]
fn diagnostics_have_one_based_unicode_positions_and_stable_order() {
    let findings = check("\"é\" = 1 # Attached.\n\n[[a.b]]\nx = 0xFF\n").unwrap();
    assert_eq!(
        (findings[0].line, findings[0].column, findings[0].rule),
        (1, 9, "R4")
    );
    assert_eq!(
        (findings[1].line, findings[1].column, findings[1].rule),
        (3, 1, "R2")
    );
    assert_eq!(findings[2].rule, "R3");
    assert_eq!(
        (findings[3].line, findings[3].column, findings[3].rule),
        (4, 5, "R6")
    );
}
