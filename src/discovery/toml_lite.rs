//! Minimal zero-dependency TOML subset helpers shared across `config`, `project_tasks`,
//! and related discovery parsers.

/// Strips a trailing `# comment` outside quoted strings and double-quoted escapes.
pub(super) fn strip_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' if !in_single && !in_double => return &line[..idx],
            _ => {}
        }
    }
    line
}

/// Splits a TOML assignment line at the first unquoted `=`, returning trimmed `(key, value)`.
pub(super) fn split_key_value(line: &str) -> Option<(&str, &str)> {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '=' if !in_single && !in_double => {
                return Some((line[..idx].trim(), line[idx + 1..].trim()));
            }
            _ => {}
        }
    }
    None
}

fn parse_unicode_escape(
    chars: &mut std::str::Chars<'_>,
    digits: usize,
) -> Result<char, &'static str> {
    let mut value = 0u32;
    for _ in 0..digits {
        let ch = chars.next().ok_or("truncated unicode escape sequence")?;
        let d = ch
            .to_digit(16)
            .ok_or("invalid hex digit in unicode escape sequence")?;
        value = (value << 4) | d;
    }
    char::from_u32(value).ok_or("invalid unicode scalar value in escape sequence")
}

/// Unescapes the interior of a TOML basic (`"..."`) string, supporting standard TOML
/// escapes (`\b`, `\t`, `\n`, `\f`, `\r`, `\"`, `\\`, `\uXXXX`, `\UXXXXXXXX`) and
/// rejecting invalid or truncated escape sequences.
pub(super) fn unescape_basic_string(inner: &str) -> Result<String, &'static str> {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let esc = chars.next().ok_or("trailing backslash in string literal")?;
        match esc {
            'b' => out.push('\u{0008}'),
            't' => out.push('\t'),
            'n' => out.push('\n'),
            'f' => out.push('\u{000C}'),
            'r' => out.push('\r'),
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            'u' => out.push(parse_unicode_escape(&mut chars, 4)?),
            'U' => out.push(parse_unicode_escape(&mut chars, 8)?),
            _ => return Err("invalid escape sequence in string literal"),
        }
    }
    Ok(out)
}

/// Parses a single TOML basic (`"..."`) or literal (`'...'`) string, preserving all interior
/// whitespace and rejecting unclosed quotes or trailing characters.
pub(super) fn parse_string_literal(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    let mut chars = trimmed.chars();
    let Some(quote @ ('"' | '\'')) = chars.next() else {
        return Err("expected quoted string literal");
    };
    let rest = chars.as_str();
    let mut end_idx = None;
    let mut escaped = false;
    for (idx, ch) in rest.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && quote == '"' {
            escaped = true;
        } else if ch == quote {
            end_idx = Some(idx);
            break;
        }
    }
    let Some(close_idx) = end_idx else {
        return Err("unclosed string literal");
    };
    if !rest[close_idx + 1..].trim().is_empty() {
        return Err("unexpected trailing characters after string literal");
    }
    let inner = &rest[..close_idx];
    if quote == '"' {
        unescape_basic_string(inner)
    } else {
        Ok(inner.to_string())
    }
}

/// Parses a TOML basic or literal string at the start of `input`, returning `(decoded, remainder)`.
pub(super) fn take_string_literal(input: &str) -> Result<(String, &str), &'static str> {
    let trimmed = input.trim_start();
    let mut chars = trimmed.chars();
    let Some(quote @ ('"' | '\'')) = chars.next() else {
        return Err("expected quoted string literal");
    };
    let rest = chars.as_str();
    let mut end_idx = None;
    let mut escaped = false;
    for (idx, ch) in rest.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && quote == '"' {
            escaped = true;
        } else if ch == quote {
            end_idx = Some(idx);
            break;
        }
    }
    let Some(close_idx) = end_idx else {
        return Err("unclosed string literal");
    };
    let inner = &rest[..close_idx];
    let decoded = if quote == '"' {
        unescape_basic_string(inner)?
    } else {
        inner.to_string()
    };
    Ok((decoded, &rest[close_idx + 1..]))
}

fn strip_valid_underscores(digits: &str) -> Option<String> {
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
    {
        return None;
    }
    let mut out = String::with_capacity(digits.len());
    for b in digits.bytes() {
        if b != b'_' {
            out.push(b as char);
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Strictly parses an unsigned TOML integer (`decimal`, `0x`, `0o`, `0b`), rejecting signs,
/// leading/trailing/consecutive underscores, and invalid leading zeros on decimal integers.
pub(super) fn parse_u64_strict(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() || s.starts_with(['+', '-']) {
        return None;
    }
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        let clean = strip_valid_underscores(hex)?;
        if !clean.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        return u64::from_str_radix(&clean, 16).ok();
    }
    if let Some(oct) = s.strip_prefix("0o").or_else(|| s.strip_prefix("0O")) {
        let clean = strip_valid_underscores(oct)?;
        if !clean.bytes().all(|b| matches!(b, b'0'..=b'7')) {
            return None;
        }
        return u64::from_str_radix(&clean, 8).ok();
    }
    if let Some(bin) = s.strip_prefix("0b").or_else(|| s.strip_prefix("0B")) {
        let clean = strip_valid_underscores(bin)?;
        if !clean.bytes().all(|b| matches!(b, b'0' | b'1')) {
            return None;
        }
        return u64::from_str_radix(&clean, 2).ok();
    }
    let clean = strip_valid_underscores(s)?;
    if !clean.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if clean.len() > 1 && clean.starts_with('0') {
        return None;
    }
    clean.parse::<u64>().ok()
}

/// Returns `true` when `[`/`]` and `{`/`}` delimiters are balanced outside quoted strings
/// and all opened quotes are closed.
pub(super) fn has_balanced_delimiters(raw: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut brackets = 0usize;
    let mut braces = 0usize;
    for ch in raw.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '[' if !in_single && !in_double => brackets += 1,
            ']' if !in_single && !in_double => {
                if brackets == 0 {
                    return false;
                }
                brackets -= 1;
            }
            '{' if !in_single && !in_double => braces += 1,
            '}' if !in_single && !in_double => {
                if braces == 0 {
                    return false;
                }
                braces -= 1;
            }
            _ => {}
        }
    }
    !in_single && !in_double && !escaped && brackets == 0 && braces == 0
}

/// Parsed TOML table header (`[a.b]` or `[[a.b]]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SectionHeader<'a> {
    Table(&'a str),
    ArrayOfTables(&'a str),
}

/// Parses a TOML section header (`[a.b]`, `['ui']`, `["ui"]`, `[[array]]`), rejecting
/// unclosed headers and empty table names.
pub(super) fn parse_section_header(line: &str) -> Result<SectionHeader<'_>, &'static str> {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix("[[") {
        let Some(inner) = rest.strip_suffix("]]") else {
            return Err("malformed array-of-tables header");
        };
        let name = inner.trim();
        if name.is_empty() {
            return Err("empty array-of-tables header");
        }
        return Ok(SectionHeader::ArrayOfTables(name));
    }
    let Some(rest) = trimmed.strip_prefix('[') else {
        return Err("expected section header starting with `[`");
    };
    let Some(inner) = rest.strip_suffix(']') else {
        return Err("malformed section header");
    };
    let name = inner.trim();
    if name.is_empty() {
        return Err("empty section header");
    }
    Ok(SectionHeader::Table(name))
}

/// Splits a bare or dotted TOML key (such as `tasks."db:migrate".env` or `'ui'.theme`)
/// into its unescaped path segments.
pub(super) fn split_dotted_key(raw: &str) -> Result<Vec<String>, &'static str> {
    let mut parts = Vec::new();
    let mut rest = raw.trim();
    if rest.is_empty() {
        return Err("empty key");
    }
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            return Err("trailing dot in key");
        }
        let seg = if rest.starts_with('"') || rest.starts_with('\'') {
            let (decoded, after) = take_string_literal(rest)?;
            rest = after.trim_start();
            decoded
        } else {
            let end = rest
                .char_indices()
                .find(|&(_, c)| c == '.' || c.is_whitespace())
                .map_or(rest.len(), |(idx, _)| idx);
            let bare = &rest[..end];
            if bare.is_empty()
                || !bare
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            {
                return Err("invalid bare key segment");
            }
            rest = rest[end..].trim_start();
            bare.to_string()
        };
        parts.push(seg);
        if rest.is_empty() {
            return Ok(parts);
        }
        let Some(after_dot) = rest.strip_prefix('.') else {
            return Err("unexpected characters in key");
        };
        rest = after_dot;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_comment_and_split_key_value() {
        assert_eq!(
            strip_comment("a = \"#not comment\" # real"),
            "a = \"#not comment\" "
        );
        assert_eq!(strip_comment("a = 'x#y' # z"), "a = 'x#y' ");
        assert_eq!(
            split_key_value("\"a=b\" = \"c=d\""),
            Some(("\"a=b\"", "\"c=d\""))
        );
        assert_eq!(split_key_value("no_equals_here"), None);
    }

    #[test]
    fn test_unescape_and_parse_string_literal_preserves_whitespace() {
        assert_eq!(parse_string_literal("\" \" "), Ok(" ".to_string()));
        assert_eq!(parse_string_literal("'a\\nb'"), Ok("a\\nb".to_string()));
        assert_eq!(
            parse_string_literal(r#""\b\t\n\f\r\"\\\u00e9\U0001F600""#),
            Ok("\u{0008}\t\n\u{000C}\r\"\\é😀".to_string())
        );
        assert!(parse_string_literal(r#""\q""#).is_err());
        assert!(parse_string_literal(r#""\uD800""#).is_err());
        assert!(parse_string_literal(r#""\u12""#).is_err());
        assert!(parse_string_literal(r#""ok" trailing"#).is_err());
        assert!(parse_string_literal("unquoted").is_err());
    }

    #[test]
    fn test_parse_u64_strict() {
        assert_eq!(parse_u64_strict("0"), Some(0));
        assert_eq!(parse_u64_strict("1_500"), Some(1500));
        assert_eq!(parse_u64_strict("0x1a_2b"), Some(0x1a2b));
        assert_eq!(parse_u64_strict("0o755"), Some(0o755));
        assert_eq!(parse_u64_strict("0b1010_0101"), Some(0b1010_0101));
        for bad in [
            "", "+10", "+_10", "-5", "_10", "10_", "1__0", "01", "0x_1", "0x", "0o8", "0b2",
        ] {
            assert_eq!(parse_u64_strict(bad), None, "{bad} should fail");
        }
    }

    #[test]
    fn test_delimiters_headers_and_dotted_keys() {
        assert!(has_balanced_delimiters(r#"["a", "b]c"]"#));
        assert!(!has_balanced_delimiters(r#"["a", "b""#));
        assert!(!has_balanced_delimiters("]"));
        assert_eq!(
            parse_section_header("['ui']"),
            Ok(SectionHeader::Table("'ui'"))
        );
        assert_eq!(
            parse_section_header("[[items]]"),
            Ok(SectionHeader::ArrayOfTables("items"))
        );
        assert!(parse_section_header("[]").is_err());
        assert!(parse_section_header("[unclosed").is_err());
        assert_eq!(
            split_dotted_key(r#"tasks."db:migrate".env"#),
            Ok(vec![
                "tasks".to_string(),
                "db:migrate".to_string(),
                "env".to_string()
            ])
        );
        assert_eq!(split_dotted_key("'ui'"), Ok(vec!["ui".to_string()]));
        assert!(split_dotted_key("a.").is_err());
        assert!(split_dotted_key("a b").is_err());
    }
}
