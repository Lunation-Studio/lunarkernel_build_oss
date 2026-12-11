// SPDX-License-Identifier: Apache-2.0
use super::{rewritten, rewritten_with_options, rules};
use crate::{Options, check, fix};

#[test]
fn r11_moves_a_root_table_in_front_of_the_first_section() {
    let input = "name = \"x\"\nauthors = [\"A\"]\nlicense = {\n  spdx = \"GPL-2.0-only\",\n}\nschema = 2\n\n[origin]\nkind = \"backport\"\n";
    assert_eq!(rules(input), ["R11"]);
    assert_eq!(
        rewritten(input),
        "name = \"x\"\nauthors = [\"A\"]\nschema = 2\n\n[license]\nspdx = \"GPL-2.0-only\"\n\n[origin]\nkind = \"backport\"\n"
    );
}

#[test]
fn r11_keeps_written_order_among_moved_tables_and_existing_sections() {
    // Sections never move: moved tables come first, in written order, and the
    // existing sections follow in their own order.
    let input = "z = { a = 1 }\nn = 1\nb = { c = 2 }\n\n[y]\nq = 1\n\n[a]\nq = 2\n";
    assert_eq!(rules(input), ["R11", "R1", "R7", "R11", "R7", "R1"]);
    assert_eq!(
        rewritten(input),
        "n = 1\n\n[z]\na = 1\n\n[b]\nc = 2\n\n[y]\nq = 1\n\n[a]\nq = 2\n"
    );
}

#[test]
fn r11_keeps_comments_above_inside_and_after_the_moved_table() {
    let input = "a = 1\n\n# About t.\n# More about t.\nt = {\n  # About x.\n  x = [\n    1,\n    2,\n  ],\n\n  # About y.\n  y = { p = 1 },\n  # Closing.\n}\n\nb = 2\n\n# About s.\n[s]\nq = 1\n";
    assert_eq!(
        rewritten(input),
        "a = 1\n\nb = 2\n\n# About t.\n# More about t.\n[t]\n# About x.\nx = [\n  1,\n  2,\n]\n\n# About y.\ny = {\n  p = 1,\n}\n# Closing.\n\n# About s.\n[s]\nq = 1\n"
    );
    // A detached comment block stays at the root, above the moved tables.
    assert_eq!(
        rewritten("n = 1\n\n# Detached.\n\np = { a = 1 }\n[x]\ny = 1\n"),
        "n = 1\n\n# Detached.\n\n[p]\na = 1\n\n[x]\ny = 1\n"
    );
}

#[test]
fn r11_handles_lone_empty_and_quoted_tables_crlf_and_bom() {
    assert_eq!(rewritten("t = { a = 1 }\n"), "[t]\na = 1\n");
    assert_eq!(rewritten("x = 1\nt = {}\n"), "x = 1\n\n[t]\n");
    assert_eq!(
        rewritten("\"android16-6.12\" = { a = 1 }\n"),
        "[\"android16-6.12\"]\na = 1\n"
    );
    assert_eq!(
        rewritten("t = { a = 1 }\r\nz = 2\r\n"),
        "z = 2\r\n\r\n[t]\r\na = 1\r\n"
    );
    assert_eq!(
        rewritten("\u{feff}t = { a = 1 }\nz = 2\n"),
        "\u{feff}z = 2\n\n[t]\na = 1\n"
    );
    assert_eq!(rewritten("\u{feff}t = { a = 1 }\n"), "\u{feff}[t]\na = 1\n");
}

#[test]
fn r11_leaves_arrays_of_tables_and_tables_inside_sections_alone() {
    for input in [
        "x = [\n  {\n    a = 1,\n  },\n]\n",
        "[s]\nx = {\n  a = 1,\n}\n",
        "[s]\nx = {}\n",
        "x = []\n",
    ] {
        assert!(rules(input).is_empty(), "{input}");
        assert_eq!(fix(input).unwrap(), input);
    }
}

#[test]
fn r11_preserves_written_order_in_keep_order_files_and_tables() {
    let options = Options {
        keep_order: true,
        ..Options::default()
    };
    assert_eq!(
        rewritten_with_options("z = { z = 1, a = 2 }\na = 3\n[b]\nz = 4\n", &options),
        "a = 3\n\n[z]\nz = 1\na = 2\n\n[b]\nz = 4\n"
    );
    assert_eq!(
        rewritten("preset = { z = 1, a = 2 }\n"),
        "[preset]\nz = 1\na = 2\n"
    );
}

#[test]
fn r12_nests_dotted_keys_in_tables_and_inline_tables() {
    let input = "[s]\nx.y = 1\nw = 2\n";
    assert_eq!(rules(input), ["R12", "R7"]);
    assert_eq!(rewritten(input), "[s]\nw = 2\nx = {\n  y = 1,\n}\n");
    let input = "[s]\nt = { a.b = 1, x = 2, a.c = 3 }\n";
    assert_eq!(rules(input), ["R1", "R12", "R12", "R7"]);
    assert_eq!(
        rewritten(input),
        "[s]\nt = {\n  a = {\n    b = 1,\n    c = 3,\n  },\n  x = 2,\n}\n"
    );
    assert_eq!(
        rewritten("[s]\nx = [{ a.b = 1 }]\n"),
        "[s]\nx = [\n  {\n    a = {\n      b = 1,\n    },\n  },\n]\n"
    );
}

#[test]
fn r12_merges_assignments_with_their_comments_at_every_depth() {
    let input = "[s]\n# About a.b.\na.b = 1\nx = 2\n# About a.c.\n# More.\na.c.d = 3\n\n# Group two.\na.c.e = { f.g = 4 }\n";
    assert_eq!(
        rewritten(input),
        "[s]\n# About a.b.\na = {\n  b = 1,\n  # About a.c.\n  # More.\n  c = {\n    d = 3,\n    # Group two.\n    e = {\n      f = {\n        g = 4,\n      },\n    },\n  },\n}\nx = 2\n"
    );
}

#[test]
fn r12_at_the_root_becomes_a_section_and_keeps_quoted_dots() {
    assert_eq!(rules("a.b = 1\n"), ["R12"]);
    assert_eq!(
        rewritten("a.b = 1\n# About c.\na.c.d = [\n  1,\n  2,\n]\nz = 3\n"),
        "z = 3\n\n[a]\nb = 1\n# About c.\nc = {\n  d = [\n    1,\n    2,\n  ],\n}\n"
    );
    assert!(rules("\"a.b\" = 1\n\n[s]\n\"c.d\" = 2\n").is_empty());
    assert_eq!(
        rewritten("z.y.x = 1\n\"q.r\".s = 2\n"),
        "[z]\ny = {\n  x = 1,\n}\n\n[\"q.r\"]\ns = 2\n"
    );
}

#[test]
fn r12_keeps_written_order_under_protected_keys() {
    assert_eq!(
        rewritten("[t]\npreset.z = 1\nb = 2\npreset.a = 3\n"),
        "[t]\nb = 2\npreset = {\n  z = 1,\n  a = 3,\n}\n"
    );
}

#[test]
fn r11_r12_resolve_headers_merged_with_dotted_keys() {
    for (input, expected) in [
        (
            "a.b = 1\n[a.c]\nx = 2\n",
            "[a]\nb = 1\nc = {\n  x = 2,\n}\n",
        ),
        (
            "[a]\nb.x = 1\n[a.b.c]\ny = 2\n",
            "[a]\nb = {\n  c = {\n    y = 2,\n  },\n  x = 1,\n}\n",
        ),
        (
            "[[a]]\nx = 1\n[[a]]\nx = 2\n[b.c]\ny = 1\n",
            "a = [\n  {\n    x = 1,\n  },\n  {\n    x = 2,\n  },\n]\n\n[b]\nc = {\n  y = 1,\n}\n",
        ),
    ] {
        assert_eq!(rewritten(input), expected, "{input}");
    }
}

#[test]
fn r11_r12_fixes_are_idempotent_and_reported_until_fixed() {
    let input = "n = 1\nl = { a.b = 1 }\nm.k = 2\n[x]\ny.z = 3\n";
    let output = rewritten(input);
    assert!(check(&output).unwrap().is_empty());
    assert_eq!(fix(&output).unwrap(), output);
    assert_eq!(
        output,
        "n = 1\n\n[l]\na = {\n  b = 1,\n}\n\n[m]\nk = 2\n\n[x]\ny = {\n  z = 3,\n}\n"
    );
}

#[test]
fn r11_keeps_a_closing_comment_with_the_moved_table() {
    // Without a blank line the comment would sit directly above [s] and belong to it.
    for (input, expected) in [
        (
            "t = {\n  a = 1,\n  # last\n}\n[s]\nx = 1\n",
            "[t]\na = 1\n# last\n\n[s]\nx = 1\n",
        ),
        (
            "t = {\n  a = 1,\n  # last\n}\nz = 2\n[s]\nx = 1\n",
            "z = 2\n\n[t]\na = 1\n# last\n\n[s]\nx = 1\n",
        ),
    ] {
        assert_eq!(rewritten(input), expected, "{input}");
    }
}

#[test]
fn r12_removes_merged_entries_from_inline_tables_without_leaving_blank_lines() {
    for (input, expected) in [
        (
            "[s]\nt = {\n  x.a = 1,\n  y = 2,\n  x.b = 3, # c\n}\n",
            "[s]\nt = {\n  x = {\n    a = 1,\n    # c\n    b = 3,\n  },\n  y = 2,\n}\n",
        ),
        (
            "[[x]]\na.b = 1\n\nc = 2\n\na.d = 3\n",
            "x = [\n  {\n    a = {\n      b = 1,\n      d = 3,\n    },\n\n    c = 2,\n  },\n]\n",
        ),
        (
            "[s]\nt = {\n  x.a = 1,\n\n  x.b = 2,\n\n  y = 3,\n}\n",
            "[s]\nt = {\n  x = {\n    a = 1,\n    b = 2,\n  },\n\n  y = 3,\n}\n",
        ),
    ] {
        let output = rewritten(input);
        assert_eq!(output, expected, "{input}");
        assert!(check(&output).unwrap().is_empty());
    }
}
