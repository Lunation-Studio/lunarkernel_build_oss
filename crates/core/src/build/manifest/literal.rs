//! The literal values a source can give to a parameter.

use toml::Value;

/// The language of the declaration, which determines the literal syntax.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Language {
    C,
    Rust,
}

/// A plain initializer of the type the parameter declares.
pub(super) fn initializer(text: &str, written: &str, language: Language) -> Option<Value> {
    let text = text.trim();
    match written {
        "bool" | "invbool" => {
            let value = match text {
                "true" => true,
                "false" => false,
                _ if language == Language::C => match integer(text, language)? {
                    0 => false,
                    1 => true,
                    _ => return None,
                },
                _ => return None,
            };
            Some(Value::Boolean(if written == "invbool" {
                !value
            } else {
                value
            }))
        }
        "charp" | "string" => match language {
            Language::C => c_strings(text),
            Language::Rust => rust_string(text),
        }
        .map(Value::String),
        _ => {
            let value = integer(text, language)?;
            fits_integer(value, written).then_some(Value::Integer(value))
        }
    }
}

fn fits_integer(value: i64, written: &str) -> bool {
    match written {
        "i8" => i8::try_from(value).is_ok(),
        "short" | "i16" => i16::try_from(value).is_ok(),
        "int" | "i32" => i32::try_from(value).is_ok(),
        "long" | "llong" | "i64" | "isize" => true,
        "byte" | "u8" => u8::try_from(value).is_ok(),
        "ushort" | "u16" => u16::try_from(value).is_ok(),
        "uint" | "hexint" | "u32" => u32::try_from(value).is_ok(),
        "ulong" | "ullong" | "u64" | "usize" => value >= 0,
        _ => false,
    }
}

fn integer(text: &str, language: Language) -> Option<i64> {
    let (sign, digits) = match text.as_bytes().first()? {
        b'-' => (-1, text[1..].trim_start()),
        b'+' if language == Language::C => (1, text[1..].trim_start()),
        _ => (1, text),
    };
    let prefix = |lower, upper| {
        digits.strip_prefix(lower).or_else(|| {
            if language == Language::C {
                digits.strip_prefix(upper)
            } else {
                None
            }
        })
    };
    let (radix, digits) = if let Some(hex) = prefix("0x", "0X") {
        (16, hex)
    } else if let Some(binary) = prefix("0b", "0B") {
        (2, binary)
    } else if language == Language::C && digits.starts_with('0') {
        (8, digits)
    } else if language == Language::Rust
        && let Some(octal) = digits.strip_prefix("0o")
    {
        (8, octal)
    } else {
        (10, digits)
    };
    let end = digits
        .find(|ch: char| !(ch.is_digit(radix) || (language == Language::Rust && ch == '_')))
        .unwrap_or(digits.len());
    let (digits, suffix) = digits.split_at(end);
    let value = match language {
        Language::C => {
            if !matches!(
                suffix.to_ascii_lowercase().as_str(),
                "" | "u" | "l" | "ul" | "lu" | "ll" | "ull" | "llu"
            ) {
                return None;
            }
            i128::from_str_radix(digits, radix).ok()?
        }
        Language::Rust => {
            if !matches!(
                suffix,
                "" | "i8"
                    | "i16"
                    | "i32"
                    | "i64"
                    | "i128"
                    | "isize"
                    | "u8"
                    | "u16"
                    | "u32"
                    | "u64"
                    | "u128"
                    | "usize"
            ) {
                return None;
            }
            i128::from_str_radix(&digits.replace('_', ""), radix).ok()?
        }
    };
    i64::try_from(sign * value).ok()
}

/// One or more adjacent narrow C string literals, joined and decoded as UTF-8.
pub(super) fn c_strings(text: &str) -> Option<String> {
    String::from_utf8(c_string_bytes(text)?).ok()
}

pub(super) fn c_string_bytes(mut text: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    loop {
        text = quoted(text.trim_start(), Language::C, &mut bytes)?;
        if text.trim().is_empty() {
            return Some(bytes);
        }
    }
}

/// A cooked or raw Rust string literal.
pub(super) fn rust_string(text: &str) -> Option<String> {
    if let Some(raw) = text.strip_prefix('r') {
        let hashes = raw.len() - raw.trim_start_matches('#').len();
        let opener = &raw[..hashes];
        let body = raw[hashes..].strip_prefix('"')?;
        let close = body
            .match_indices('"')
            .find(|(at, _)| body[*at + 1..].starts_with(opener))?
            .0;
        return (close + 1 + hashes == body.len()).then(|| body[..close].to_string());
    }
    let mut bytes = Vec::new();
    if !quoted(text, Language::Rust, &mut bytes)?.is_empty() {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn quoted<'a>(text: &'a str, language: Language, out: &mut Vec<u8>) -> Option<&'a str> {
    let mut rest = text.strip_prefix('"')?;
    loop {
        let end = rest.find(['"', '\\'])?;
        out.extend_from_slice(&rest.as_bytes()[..end]);
        if rest.as_bytes()[end] == b'"' {
            return Some(&rest[end + 1..]);
        }
        let escaped = &rest[end + 1..];
        let escape = *escaped.as_bytes().first()?;
        rest = escaped.get(1..)?;
        let numeric = |text: &str, radix, max| {
            text.bytes()
                .take(max)
                .take_while(|byte| char::from(*byte).is_digit(radix))
                .count()
        };
        let byte = match (language, escape) {
            (_, b'\\' | b'\'' | b'"') | (Language::C, b'?') => escape,
            (_, b'n') => b'\n',
            (_, b'r') => b'\r',
            (_, b't') => b'\t',
            (Language::C, b'a') => 7,
            (Language::C, b'b') => 8,
            (Language::C, b'v') => 11,
            (Language::C, b'f') => 12,
            (Language::C, b'e' | b'E') => 27,
            (Language::Rust, b'0') => 0,
            (Language::C, b'0'..=b'7') => {
                let len = numeric(escaped, 8, 3);
                rest = &escaped[len..];
                u8::from_str_radix(&escaped[..len], 8).ok()?
            }
            (_, b'x') => {
                let len = numeric(
                    rest,
                    16,
                    if language == Language::C {
                        usize::MAX
                    } else {
                        2
                    },
                );
                let value = u8::from_str_radix(&rest[..len], 16).ok()?;
                if language == Language::Rust && (len != 2 || !value.is_ascii()) {
                    return None;
                }
                rest = &rest[len..];
                value
            }
            (Language::Rust, b'u') => {
                let (digits, tail) = rest.strip_prefix('{')?.split_once('}')?;
                append_unicode(&digits.replace('_', ""), out)?;
                rest = tail;
                continue;
            }
            (Language::C, b'u' | b'U') => {
                let len = if escape == b'u' { 4 } else { 8 };
                append_unicode(rest.get(..len)?, out)?;
                rest = &rest[len..];
                continue;
            }
            (_, b'\n' | b'\r') => {
                if escape == b'\r' {
                    rest = rest.strip_prefix('\n')?;
                }
                if language == Language::Rust {
                    rest = rest.trim_start_matches([' ', '\t', '\n', '\r']);
                }
                continue;
            }
            _ => return None,
        };
        out.push(byte);
    }
}

fn append_unicode(digits: &str, out: &mut Vec<u8>) -> Option<()> {
    let ch = char::from_u32(u32::from_str_radix(digits, 16).ok()?)?;
    out.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_bases_signs_and_suffixes() {
        for (text, language, expected) in [
            ("0010lu", Language::C, 8),
            ("-0X10LL", Language::C, -16),
            ("+ 42U", Language::C, 42),
            ("-9223372036854775808LL", Language::C, i64::MIN),
            ("0o20", Language::Rust, 16),
            ("0b10000u32", Language::Rust, 16),
            ("-0x10_00i64", Language::Rust, -4096),
            ("012", Language::Rust, 12),
        ] {
            assert_eq!(
                initializer(text, "i64", language),
                Some(Value::Integer(expected)),
                "{text}"
            );
        }
        for text in [
            "",
            "-",
            "09",
            "0xffulul",
            "0xff + 1",
            "BIT(4)",
            "(16)",
            "0x",
            "1.0",
            "- 1 2",
            "9223372036854775808",
        ] {
            assert_eq!(initializer(text, "llong", Language::C), None, "{text}");
        }
    }

    #[test]
    fn c_binary_literals_support_both_prefixes_and_suffixes() {
        for text in ["0b1010U", "0B1010", "+0B1010ULL"] {
            assert_eq!(integer(text, Language::C), Some(10), "{text}");
        }
        for text in ["0b", "0b102", "0b10LUL"] {
            assert_eq!(integer(text, Language::C), None, "{text}");
        }
    }

    #[test]
    fn boolean_literals_and_c_zero_or_one() {
        for (text, language, expected) in [
            ("true", Language::Rust, true),
            ("false", Language::C, false),
            ("0x1U", Language::C, true),
            ("0", Language::C, false),
        ] {
            assert_eq!(
                initializer(text, "bool", language),
                Some(Value::Boolean(expected))
            );
        }
        assert_eq!(initializer("2", "bool", Language::C), None);
        assert_eq!(initializer("1", "bool", Language::Rust), None);
    }

    #[test]
    fn c_adjacent_strings_and_rust_strings_decode_escapes() {
        let c = r#""one \"" "two\"\t\x33\040\303" "\251\n\\""#;
        assert_eq!(c_strings(c).as_deref(), Some("one \"two\"\t3 é\n\\"));
        assert_eq!(c_strings(r#""one" TEXT"#), None);
        assert_eq!(c_strings("\"one\\\ntwo\"").as_deref(), Some("onetwo"));
        assert_eq!(
            rust_string(r#""Lu\x6ear\u{1f319}""#).as_deref(),
            Some("Lunar🌙")
        );
        assert_eq!(
            rust_string(r##"r#""a; b"\n"#"##).as_deref(),
            Some(r#""a; b"\n"#)
        );
        assert_eq!(rust_string(r#""one" "two""#), None);
    }

    #[test]
    fn c_strings_require_utf8_after_concatenation() {
        assert_eq!(c_strings(r#""\377""#), None);
        assert_eq!(c_strings(r#""\376" "text""#), None);
        assert_eq!(c_strings(r#""\303" "\251""#).as_deref(), Some("é"));
        assert_eq!(c_strings(r#""\357\277\275""#).as_deref(), Some("\u{fffd}"));
    }
}
