// SPDX-License-Identifier: Apache-2.0
use super::rewritten;

/// Exercise each boundary with BOM, CRLF, multiple and whitespace-only blanks.
fn variants(input: &str, expected: &str) {
    for gap in ["\n", "\n\n", " \t\n\t \n"] {
        let input = input.replace("{gap}", gap);
        let blanks = "\n".repeat(gap.bytes().filter(|byte| *byte == b'\n').count());
        let expected = expected
            .replace("{gap}", &blanks)
            .replace("{trailing}", gap);
        for nl in ["\n", "\r\n"] {
            for bom in ["", "\u{feff}"] {
                let input = format!("{bom}{}", input.replace('\n', nl));
                // Moving root entries after a BOM-only body adds a newline.
                let expected =
                    expected.replace("{bom_separator}", if bom.is_empty() { "" } else { "\n" });
                let expected = format!("{bom}{}", expected.replace('\n', nl));
                assert_eq!(rewritten(&input), expected, "{input}");
            }
        }
    }
}

#[test]
fn detached_body_footers_do_not_attach_to_nonadjacent_merged_children() {
    variants(
        "[a.b]\n# boundary\n{gap}[z]\n[a.b.c]\n",
        "[a]\nb = {\n  # boundary\n\n  c = {},\n}\n{gap}[z]\n",
    );
    variants(
        "[a.b]\n# boundary\n{gap}[z]\n# about c\n[a.b.c]\n",
        "[a]\nb = {\n  # boundary\n\n  # about c\n  c = {},\n}\n{gap}[z]\n",
    );
}

#[test]
fn detached_array_element_footers_keep_their_boundary_before_merged_children() {
    variants(
        "[[a]]\n# boundary\n{gap}[z]\n[a.b]\n",
        "{bom_separator}a = [\n  {\n    # boundary\n\n    b = {},\n  },\n]\n{gap}[z]\n",
    );
    variants(
        "[[a.b]]\nz = 1\n# boundary\n{gap}[other]\n[a.b.c]\n",
        "[a]\nb = [\n  {\n    z = 1,\n    # boundary\n\n    c = {},\n  },\n]\n{gap}[other]\n",
    );
}

#[test]
fn detached_comments_before_retained_headers_stay_detached_when_the_gap_moves() {
    variants(
        "[a.b]\n[z]\n# boundary\n{gap}[a.c]\n[x]\n",
        "[a]\nb = {}\n{gap}c = {}\n\n[z]\n# boundary\n\n[x]\n",
    );
    variants(
        "[a.b]\n[z]\n# boundary\n{gap}[a.c]\n# about x\n[x]\n",
        "[a]\nb = {}\n{gap}c = {}\n\n[z]\n# boundary\n\n# about x\n[x]\n",
    );
    variants(
        "[z]\n# boundary\n{gap}[[a]]\n[x]\n",
        "{bom_separator}{gap}a = [\n  {},\n]\n\n[z]\n# boundary\n\n[x]\n",
    );
}

#[test]
fn detached_footers_of_late_parents_at_eof_stay_separate_from_their_children() {
    variants(
        "[a.b.c]\n[a.b]\n# boundary\n{gap}",
        "[a]\nb = {\n  # boundary\n\n  c = {},\n}\n{trailing}",
    );
    variants(
        "[a.b]\n[a]\n# boundary\n{gap}",
        "[a]\n# boundary\n\nb = {}\n{trailing}",
    );
    variants(
        "[a.b.c]\n[a.b]\nz = 1\n# boundary\n{gap}",
        "[a]\nb = {\n  z = 1,\n  # boundary\n\n  c = {},\n}\n{trailing}",
    );
}

#[test]
fn r7_does_not_sort_merged_children_across_a_detached_comment_boundary() {
    variants(
        "[a.b]\nz = 1\n# boundary\n{gap}[z]\n[a.b.c]\n",
        "[a]\nb = {\n  z = 1,\n  # boundary\n\n  c = {},\n}\n{gap}[z]\n",
    );
    variants(
        "[a]\nz = 1\n# boundary\n{gap}[other]\n[a.b]\n",
        "[a]\nz = 1\n# boundary\n\nb = {}\n{gap}[other]\n",
    );
    variants(
        "z = 1\n# boundary\n{gap}[x]\n[[a]]\n",
        "z = 1\n# boundary\n\na = [\n  {},\n]\n{gap}[x]\n",
    );
    // An adjacent child's own gap already supplies the boundary; emit it once.
    variants(
        "[a.b]\nz = 1\n# boundary\n{gap}[a.b.c]\n",
        "[a]\nb = {\n  z = 1,\n  # boundary\n{gap}  c = {},\n}\n",
    );
}
