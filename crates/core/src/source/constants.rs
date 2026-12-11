// SPDX-License-Identifier: Apache-2.0
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::config::{ConstantsFile, ConstantsFormat, is_clang_version};

pub type Vars = BTreeMap<String, String>;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeConstants {
    pub branch: Option<String>,
    pub kmi_generation: Option<u32>,
    pub clang: Option<String>,
    pub rust: Option<String>,
}

pub fn parse(format: ConstantsFormat, text: &str, initial: &Vars) -> Vars {
    match format {
        ConstantsFormat::Shell => parse_shell(text, initial),
        ConstantsFormat::Starlark => {
            let mut vars = initial.clone();
            vars.extend(parse_starlark(text));
            vars
        }
    }
}

pub fn tree_constants(
    constants: &ConstantsFile,
    constants_text: &str,
    kmi_file: Option<(&ConstantsFile, &str)>,
) -> TreeConstants {
    let mut vars = parse(constants.format, constants_text, &Vars::new());
    let clang_from = constants.clang_from.clone();
    if let Some((file, text)) = kmi_file {
        vars = parse(file.format, text, &vars);
    }
    let clang = match clang_from {
        Some(key) => vars.get(&key).and_then(|path| clang_from_path(path)),
        None => vars.get("CLANG_VERSION").cloned(),
    };
    TreeConstants {
        branch: non_empty(vars.get("BRANCH")),
        kmi_generation: vars
            .get("KMI_GENERATION")
            .and_then(|v| v.trim().parse().ok()),
        clang,
        rust: non_empty(vars.get("RUSTC_VERSION")),
    }
}

fn non_empty(value: Option<&String>) -> Option<String> {
    value.filter(|v| !v.is_empty()).cloned()
}

pub fn clang_from_path(path: &str) -> Option<String> {
    path.split('/')
        .filter_map(|segment| segment.strip_prefix("clang-"))
        .find(|version| is_clang_version(version))
        .map(str::to_string)
}

pub fn parse_shell(text: &str, initial: &Vars) -> Vars {
    let mut vars = initial.clone();
    for statement in shell_statements(text) {
        if let Some((name, word)) = shell_assignment(&statement) {
            let value = expand(word, &vars, true);
            vars.insert(name.to_string(), value);
        }
    }
    vars
}

fn shell_statements(text: &str) -> Vec<String> {
    let mut statements = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    let mut quote: Option<char> = None;
    let mut depth = 0usize;
    let mut word_start = true;

    while let Some(c) = chars.next() {
        match quote {
            Some('\'') => {
                current.push(c);
                if c == '\'' {
                    quote = None;
                }
            }
            Some(_) => {
                current.push(c);
                if c == '\\' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                } else if c == '"' {
                    quote = None;
                }
            }
            None => match c {
                '\\' => match chars.next() {
                    Some('\n') => {}
                    Some(next) => {
                        current.push('\\');
                        current.push(next);
                    }
                    None => current.push('\\'),
                },
                '\'' | '"' => {
                    quote = Some(c);
                    current.push(c);
                }
                '#' if word_start => {
                    while chars.peek().is_some_and(|&n| n != '\n') {
                        chars.next();
                    }
                }
                '$' if chars.peek() == Some(&'(') => {
                    depth += 1;
                    current.push(c);
                    current.push('(');
                    chars.next();
                }
                '(' if depth > 0 => {
                    depth += 1;
                    current.push(c);
                }
                ')' if depth > 0 => {
                    depth -= 1;
                    current.push(c);
                }
                '\n' | ';' if depth == 0 => {
                    let statement = current.trim();
                    if !statement.is_empty() {
                        statements.push(statement.to_string());
                    }
                    current.clear();
                }
                _ => current.push(c),
            },
        }
        word_start = quote.is_none() && (c.is_whitespace() || c == ';');
    }
    let statement = current.trim();
    if !statement.is_empty() {
        statements.push(statement.to_string());
    }
    statements
}

fn shell_assignment(statement: &str) -> Option<(&str, &str)> {
    let statement = statement.trim_start();
    let statement = statement
        .strip_prefix("export ")
        .map(str::trim_start)
        .unwrap_or(statement);
    let (name, word) = statement.split_once('=')?;
    let mut chars = name.chars();
    let first = chars.next()?;
    let valid = (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    valid.then_some((name, word))
}

fn expand(word: &str, vars: &Vars, stop_at_space: bool) -> String {
    let chars: Vec<char> = word.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            c if stop_at_space && c.is_whitespace() => break,
            '\'' => {
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    out.push(chars[i]);
                    i += 1;
                }
                i += 1;
            }
            '"' => {
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    if chars[i] == '\\'
                        && chars
                            .get(i + 1)
                            .is_some_and(|n| matches!(n, '"' | '\\' | '$' | '`'))
                    {
                        out.push(chars[i + 1]);
                        i += 2;
                    } else if chars[i] == '$' {
                        i = expand_dollar(&chars, i, vars, &mut out);
                    } else {
                        out.push(chars[i]);
                        i += 1;
                    }
                }
                i += 1;
            }
            '\\' => {
                if let Some(next) = chars.get(i + 1) {
                    out.push(*next);
                }
                i += 2;
            }
            '$' => i = expand_dollar(&chars, i, vars, &mut out),
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

fn expand_dollar(chars: &[char], i: usize, vars: &Vars, out: &mut String) -> usize {
    match chars.get(i + 1) {
        Some('{') => match matching(chars, i + 1, '{', '}') {
            Some(end) => {
                let inner: String = chars[i + 2..end].iter().collect();
                out.push_str(&expand_braced(&inner, vars));
                end + 1
            }
            None => {
                out.extend(&chars[i..]);
                chars.len()
            }
        },
        Some('(') => {
            let end = matching(chars, i + 1, '(', ')').unwrap_or(chars.len() - 1);
            out.extend(&chars[i..=end]);
            end + 1
        }
        Some(c) if c.is_ascii_alphabetic() || *c == '_' => {
            let mut end = i + 1;
            while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_') {
                end += 1;
            }
            let name: String = chars[i + 1..end].iter().collect();
            if let Some(value) = vars.get(&name) {
                out.push_str(value);
            }
            end
        }
        _ => {
            out.push('$');
            i + 1
        }
    }
}

fn matching(chars: &[char], open_at: usize, open: char, close: char) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    for (offset, &c) in chars[open_at..].iter().enumerate() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '\'' || c == '"' => quote = Some(c),
            None if c == open => depth += 1,
            None if c == close => {
                depth -= 1;
                if depth == 0 {
                    return Some(open_at + offset);
                }
            }
            None => {}
        }
    }
    None
}

fn expand_braced(inner: &str, vars: &Vars) -> String {
    let name_len = inner
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(inner.len());
    let (name, op) = inner.split_at(name_len);
    let value = vars.get(name);
    if let Some(default) = op.strip_prefix(":-") {
        match value {
            Some(v) if !v.is_empty() => v.clone(),
            _ => expand(default, vars, false),
        }
    } else if let Some(default) = op.strip_prefix('-') {
        match value {
            Some(v) => v.clone(),
            None => expand(default, vars, false),
        }
    } else {
        value.cloned().unwrap_or_default()
    }
}

pub fn parse_starlark(text: &str) -> Vars {
    let mut vars = Vars::new();
    for line in text.lines() {
        let line = strip_starlark_comment(line);
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let valid = name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid {
            continue;
        }
        if let Some(value) = starlark_literal(value.trim()) {
            vars.insert(name.to_string(), value);
        }
    }
    vars
}

fn strip_starlark_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (index, c) in line.char_indices() {
        match quote {
            Some(_) if escaped => escaped = false,
            Some(_) if c == '\\' => escaped = true,
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '#' => return &line[..index],
            None => {}
        }
    }
    line
}

fn starlark_literal(value: &str) -> Option<String> {
    if let Some(quote) = value.chars().next().filter(|c| *c == '"' || *c == '\'') {
        let body = value.get(1..)?;
        let mut out = String::new();
        let mut chars = body.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => match chars.next()? {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    other => out.push(other),
                },
                c if c == quote => {
                    return chars.as_str().trim().is_empty().then_some(out);
                }
                c => out.push(c),
            }
        }
        return None;
    }
    let digits = value.strip_prefix('-').unwrap_or(value);
    if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
        return Some(value.to_string());
    }
    matches!(value, "True" | "False").then(|| value.to_string())
}

pub fn kernel_version(makefile: &str) -> Option<String> {
    let get = |key: &str| {
        makefile.lines().find_map(|line| {
            let (name, value) = line.split_once('=')?;
            (name.trim() == key).then(|| value.trim().to_string())
        })
    };
    let numeric = |v: &String| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit());
    let version = get("VERSION").filter(numeric)?;
    let patchlevel = get("PATCHLEVEL").filter(numeric)?;
    let sublevel = get("SUBLEVEL").filter(numeric)?;
    Some(format!("{version}.{patchlevel}.{sublevel}"))
}

pub fn defconfig_enabled(defconfig: &str, symbol: &str) -> bool {
    let wanted = format!("{symbol}=y");
    defconfig.lines().any(|line| line.trim() == wanted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(text: &str) -> Vars {
        parse_shell(text, &Vars::new())
    }

    #[test]
    fn shell_simple_and_quotes() {
        let vars = shell(
            "# comment\nBRANCH=android14-6.1\n\nA='single $BRANCH'\nB=\"double $BRANCH\"\nexport C=x # trailing\nD=\"a\\\"b\"\n",
        );
        assert_eq!(vars["BRANCH"], "android14-6.1");
        assert_eq!(vars["A"], "single $BRANCH");
        assert_eq!(vars["B"], "double android14-6.1");
        assert_eq!(vars["C"], "x");
        assert_eq!(vars["D"], "a\"b");
    }

    #[test]
    fn shell_braced_expansion_and_defaults() {
        let vars = shell(
            "CLANG_VERSION=r487747c\nCLANG_PREBUILT_BIN=prebuilts/clang/host/linux-x86/clang-${CLANG_VERSION}/bin\nH=${HERMETIC_TOOLCHAIN:-1}\nK=\"${KCFLAGS} -D__ANDROID_COMMON_KERNEL__\"\nU=${UNSET-fallback}\n",
        );
        assert_eq!(
            vars["CLANG_PREBUILT_BIN"],
            "prebuilts/clang/host/linux-x86/clang-r487747c/bin"
        );
        assert_eq!(vars["H"], "1");
        assert_eq!(vars["K"], " -D__ANDROID_COMMON_KERNEL__");
        assert_eq!(vars["U"], "fallback");
    }

    #[test]
    fn shell_uses_initial_vars() {
        let mut initial = Vars::new();
        initial.insert("CLANG_VERSION".into(), "r450784e".into());
        let vars = parse_shell(
            ". ${ROOT_DIR}/${KERNEL_DIR}/build.config.constants\nKMI_GENERATION=8\nCLANG_PREBUILT_BIN=prebuilts/clang/host/linux-x86/clang-${CLANG_VERSION}/bin\n",
            &initial,
        );
        assert_eq!(vars["KMI_GENERATION"], "8");
        assert_eq!(
            clang_from_path(&vars["CLANG_PREBUILT_BIN"]).unwrap(),
            "r450784e"
        );
    }

    #[test]
    fn shell_skips_multiline_commands() {
        let text = r#"KMI_GENERATION=8

BRANCH=android15-6.6
DTC=$(command -v dtc || { echo "WARNING: $BUILD_CONFIG loaded without Kleaf hermetic tools.
    This will become an error in the future." >&2;
    echo "${ROOT_DIR}/${BUILDTOOLS_PREBUILT_BIN}/dtc";
})
echo 'WARNING: Do not source this. Instead:
FAKE=1
' >&2
AFTER=yes
"#;
        let vars = shell(text);
        assert_eq!(vars["BRANCH"], "android15-6.6");
        assert_eq!(vars["AFTER"], "yes");
        assert!(vars["DTC"].starts_with("$(command -v dtc"));
        assert!(!vars.contains_key("FAKE"));
    }

    #[test]
    fn starlark_values() {
        let vars = parse_starlark(
            "# comment\nBRANCH=\"android17-6.18\"\nKMI_GENERATION=5\nCLANG_VERSION = \"r584948c\"  # trailing\nRUSTC_VERSION='1.91.1.p3'\nLIST = [\"a\"]\nFLAG = True\n",
        );
        assert_eq!(vars["BRANCH"], "android17-6.18");
        assert_eq!(vars["KMI_GENERATION"], "5");
        assert_eq!(vars["CLANG_VERSION"], "r584948c");
        assert_eq!(vars["RUSTC_VERSION"], "1.91.1.p3");
        assert_eq!(vars["FLAG"], "True");
        assert!(!vars.contains_key("LIST"));
    }

    #[test]
    fn clang_from_prebuilt_bin() {
        assert_eq!(
            clang_from_path("prebuilts-master/clang/host/linux-x86/clang-r416183b/bin").unwrap(),
            "r416183b"
        );
        assert_eq!(
            clang_from_path("prebuilts/clang/host/linux-x86/clang-/bin"),
            None
        );
    }

    #[test]
    fn tree_constants_android12_style() {
        let constants = ConstantsFile {
            file: "build.config.common".into(),
            format: ConstantsFormat::Shell,
            clang_from: Some("CLANG_PREBUILT_BIN".into()),
        };
        let tree = tree_constants(
            &constants,
            "BRANCH=android12-5.10\nKMI_GENERATION=9\nCLANG_PREBUILT_BIN=prebuilts-master/clang/host/linux-x86/clang-r416183b/bin\n",
            None,
        );
        assert_eq!(tree.branch.as_deref(), Some("android12-5.10"));
        assert_eq!(tree.kmi_generation, Some(9));
        assert_eq!(tree.clang.as_deref(), Some("r416183b"));
        assert_eq!(tree.rust, None);
    }

    #[test]
    fn makefile_version() {
        let makefile = "# SPDX-License-Identifier: GPL-2.0\nVERSION = 6\nPATCHLEVEL = 1\nSUBLEVEL = 141\nEXTRAVERSION =\nNAME = Curry Ramen\n";
        assert_eq!(kernel_version(makefile).unwrap(), "6.1.141");
        assert_eq!(kernel_version("VERSION = 6\n"), None);
    }

    #[test]
    fn defconfig_symbols() {
        let defconfig = "CONFIG_RUST=y\n# CONFIG_GENDWARFKSYMS is not set\nCONFIG_RUSTX=y\n";
        assert!(defconfig_enabled(defconfig, "CONFIG_RUST"));
        assert!(!defconfig_enabled(defconfig, "CONFIG_GENDWARFKSYMS"));
    }
}
