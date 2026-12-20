use super::catalog::read_bounded_string;
use super::toml_lite::{
    has_balanced_delimiters, parse_section_header, parse_string_literal, split_dotted_key,
    split_key_value, strip_comment, take_string_literal, SectionHeader,
};
use crate::model::{Entry, EntryKind};
use crate::sanitize::{
    is_unsafe_display_char, sanitize_single_line, strip_escapes_and_controls_into,
};
use std::collections::{HashMap, HashSet};
use std::path::Path;

const MAX_TASK_FILE_BYTES: u64 = 512 * 1024;
const MAX_TASK_LINES: usize = 8_192;
const MAX_TASK_ENTRIES: usize = 256;
const MAX_TASK_NAME_BYTES: usize = 128;
const MAX_TASK_DESC_BYTES: usize = 256;

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn is_safe_task_name(name: &str) -> bool {
    if name.is_empty()
        || name.len() > MAX_TASK_NAME_BYTES
        || name.starts_with(['-', '/', '\\'])
        || name == "."
        || name == ".."
        || name.contains("..")
    {
        return false;
    }
    !name.chars().any(|c| {
        is_unsafe_display_char(c)
            || c.is_whitespace()
            || matches!(
                c,
                '&' | '|'
                    | ';'
                    | '<'
                    | '>'
                    | '$'
                    | '`'
                    | '"'
                    | '\''
                    | '('
                    | ')'
                    | '{'
                    | '}'
                    | '*'
                    | '?'
                    | '!'
                    | '%'
                    | '^'
                    | '='
                    | '\\'
            )
    })
}

fn clean_task_desc(raw: &str, fallback: &str) -> String {
    let mut cleaned = String::new();
    strip_escapes_and_controls_into(raw.trim(), &mut cleaned);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        truncate_utf8(trimmed, MAX_TASK_DESC_BYTES).to_string()
    }
}

fn make_task_entry(name: &str, desc: &str, fallback_desc: &str) -> Option<Entry> {
    let clean_name = sanitize_single_line(name.trim());
    let trimmed = clean_name.trim();
    if !is_safe_task_name(trimmed) {
        return None;
    }
    Some(Entry::new(
        trimmed,
        trimmed,
        EntryKind::Subcmd,
        clean_task_desc(desc, fallback_desc),
    ))
}

fn unquote_simple_string(raw: &str) -> Option<String> {
    parse_string_literal(raw).ok()
}

fn parse_toml_string_array(raw: &str) -> Option<Vec<String>> {
    let trimmed = raw.trim();
    let inner = trimmed.strip_prefix('[')?.strip_suffix(']')?;
    let mut out = Vec::new();
    let mut rest = inner.trim();
    while !rest.is_empty() {
        let (val, after) = take_string_literal(rest).ok()?;
        let cleaned = val.trim();
        if !cleaned.is_empty() && out.len() < 64 {
            out.push(cleaned.to_string());
        }
        rest = after.trim();
        if rest.is_empty() {
            break;
        }
        rest = rest.strip_prefix(',')?.trim();
    }
    Some(out)
}

fn split_outside_quotes_and_delims(input: &str, sep: char) -> Vec<&str> {
    let mut out = Vec::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '[' | '{' | '(' if !in_single && !in_double => depth += 1,
            ']' | '}' | ')' if !in_single && !in_double => depth = depth.saturating_sub(1),
            c if c == sep && !in_single && !in_double && depth == 0 => {
                out.push(&input[start..idx]);
                start = idx + c.len_utf8();
            }
            _ => {}
        }
    }
    out.push(&input[start..]);
    out
}

fn ends_with_unescaped_backslash(line: &str) -> bool {
    let trimmed = line.trim_end();
    let mut count = 0usize;
    for b in trimmed.bytes().rev() {
        if b == b'\\' {
            count += 1;
        } else {
            break;
        }
    }
    count % 2 == 1
}

// ============================================================================
// package.json scripts parser
// ============================================================================

fn parse_package_json_scripts(content: &str) -> Vec<Entry> {
    let trimmed = content.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return Vec::new();
    };
    let Some(scripts) = val.get("scripts").and_then(|v| v.as_object()) else {
        return Vec::new();
    };

    let mut out = Vec::with_capacity(scripts.len().min(MAX_TASK_ENTRIES));
    let mut seen = HashSet::with_capacity(scripts.len().min(MAX_TASK_ENTRIES));
    for (name, cmd) in scripts {
        if out.len() >= MAX_TASK_ENTRIES {
            break;
        }
        let Some(desc) = cmd.as_str() else {
            continue;
        };
        if let Some(entry) = make_task_entry(name, desc, "package.json script") {
            if seen.insert(entry.text.to_ascii_lowercase()) {
                out.push(entry);
            }
        }
    }
    out
}

fn load_package_json_scripts(dir: &Path) -> Vec<Entry> {
    let path = dir.join("package.json");
    read_bounded_string(&path, MAX_TASK_FILE_BYTES)
        .map(|raw| parse_package_json_scripts(&raw))
        .unwrap_or_default()
}

// ============================================================================
// justfile / .justfile recipe parser
// ============================================================================

fn extract_just_doc_attr(trimmed: &str) -> Option<String> {
    let inner = trimmed.strip_prefix('[')?.strip_suffix(']')?;
    for part in split_outside_quotes_and_delims(inner, ',') {
        let p = part.trim();
        let Some(rest) = p.strip_prefix("doc") else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(after_open) = rest.strip_prefix('(') else {
            continue;
        };
        let Some(arg_raw) = after_open.strip_suffix(')') else {
            continue;
        };
        if let Some(doc) = unquote_simple_string(arg_raw.trim()) {
            return Some(doc);
        }
    }
    None
}

fn just_line_has_recipe_colon(after_name: &str) -> bool {
    let trimmed = after_name.trim_start();
    if trimmed.starts_with(":=") {
        return false;
    }
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let bytes = after_name.as_bytes();
    for (idx, ch) in after_name.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' if !in_single && !in_double => return false,
            ':' if !in_single && !in_double => {
                if bytes.get(idx + 1) == Some(&b'=') {
                    return false;
                }
                return true;
            }
            _ => {}
        }
    }
    false
}

fn is_divider_comment(s: &str) -> bool {
    s.is_empty()
        || s.chars()
            .all(|c| matches!(c, '#' | '=' | '-' | '*' | '_' | '~' | ' '))
}

fn parse_justfile_recipes(content: &str) -> Vec<Entry> {
    let body = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut pending_doc: Option<String> = None;
    let mut is_private = false;
    let mut aliases: Vec<(String, String)> = Vec::new();

    for raw_line in body.lines().take(MAX_TASK_LINES) {
        if out.len() >= MAX_TASK_ENTRIES {
            break;
        }
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() {
            pending_doc = None;
            is_private = false;
            continue;
        }
        // Indented lines are recipe bodies or continuations, never recipe headers.
        if line.starts_with([' ', '\t']) {
            pending_doc = None;
            is_private = false;
            continue;
        }
        if let Some(comment) = trimmed.strip_prefix('#') {
            let doc = comment.trim();
            if !is_divider_comment(doc) {
                pending_doc = Some(doc.to_string());
            }
            continue;
        }
        let attr_line = strip_comment(trimmed).trim();
        if attr_line.starts_with('[') && attr_line.ends_with(']') {
            let inner = &attr_line[1..attr_line.len() - 1];
            if split_outside_quotes_and_delims(inner, ',')
                .into_iter()
                .any(|part| part.trim().eq_ignore_ascii_case("private"))
            {
                is_private = true;
            }
            if let Some(doc) = extract_just_doc_attr(attr_line) {
                pending_doc = Some(doc);
            }
            continue;
        }

        if let Some(rest) = attr_line
            .strip_prefix("alias")
            .filter(|r| r.starts_with([' ', '\t']))
        {
            if let Some((alias_raw, target_raw)) = rest.split_once(":=") {
                let alias_name = alias_raw.trim();
                let target_name = target_raw.trim();
                if !alias_name.starts_with('_')
                    && is_safe_task_name(alias_name)
                    && is_safe_task_name(target_name)
                {
                    aliases.push((alias_name.to_string(), target_name.to_string()));
                }
            }
            pending_doc = None;
            is_private = false;
            continue;
        }

        let header = trimmed.strip_prefix('@').unwrap_or(trimmed);
        let ident_len = header
            .bytes()
            .take_while(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            .count();
        let name = &header[..ident_len];
        let rest = &header[ident_len..];

        let first_valid = name
            .as_bytes()
            .first()
            .is_some_and(|&b| b.is_ascii_alphabetic() || b == b'_');
        let is_directive = matches!(
            name,
            "set" | "alias" | "export" | "unexport" | "import" | "mod" | "if" | "else"
        ) && (rest.is_empty() || rest.starts_with([' ', '\t', '?']));

        if first_valid
            && !is_directive
            && !is_private
            && !name.starts_with('_')
            && just_line_has_recipe_colon(rest)
        {
            let desc = pending_doc.as_deref().unwrap_or("");
            if let Some(entry) = make_task_entry(name, desc, "justfile recipe") {
                if seen.insert(entry.text.to_ascii_lowercase()) {
                    out.push(entry);
                }
            }
        }

        pending_doc = None;
        is_private = false;
    }

    for (alias_name, target_name) in aliases {
        if let Some(entry) = out
            .iter_mut()
            .find(|e| e.text.eq_ignore_ascii_case(&target_name))
        {
            if !entry
                .aliases
                .iter()
                .any(|a| a.eq_ignore_ascii_case(&alias_name))
            {
                entry.aliases.push(alias_name);
            }
        }
    }

    out
}

fn load_justfile_recipes(dir: &Path) -> Vec<Entry> {
    for candidate in ["justfile", "Justfile", ".justfile", ".Justfile"] {
        let path = dir.join(candidate);
        if let Some(raw) = read_bounded_string(&path, MAX_TASK_FILE_BYTES) {
            return parse_justfile_recipes(&raw);
        }
    }
    Vec::new()
}

// ============================================================================
// Makefile / makefile / GNUmakefile target parser
// ============================================================================

fn parse_makefile_targets(content: &str) -> Vec<Entry> {
    let body = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut pending_comment: Option<String> = None;
    let mut in_define = false;
    let mut in_assignment_continuation = false;

    for raw_line in body.lines().take(MAX_TASK_LINES) {
        if out.len() >= MAX_TASK_ENTRIES {
            break;
        }
        let line = raw_line.trim_end_matches('\r');
        if in_assignment_continuation {
            in_assignment_continuation = ends_with_unescaped_backslash(line);
            pending_comment = None;
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            pending_comment = None;
            continue;
        }
        if line.starts_with(['\t', ' ']) {
            pending_comment = None;
            continue;
        }
        if let Some(comment) = trimmed.strip_prefix('#') {
            let doc = comment.trim_start_matches('#').trim();
            if !is_divider_comment(doc) {
                pending_comment = Some(doc.to_string());
            }
            continue;
        }

        let first_word = trimmed.split_whitespace().next().unwrap_or("");
        if first_word == "define"
            || (first_word == "override" && trimmed.split_whitespace().nth(1) == Some("define"))
        {
            in_define = true;
            pending_comment = None;
            continue;
        }
        if first_word == "endef" {
            in_define = false;
            pending_comment = None;
            continue;
        }
        if in_define
            || matches!(
                first_word,
                "include"
                    | "-include"
                    | "sinclude"
                    | "override"
                    | "export"
                    | "unexport"
                    | "ifdef"
                    | "ifndef"
                    | "ifeq"
                    | "ifneq"
                    | "else"
                    | "endif"
                    | "vpath"
            )
        {
            if !in_define && ends_with_unescaped_backslash(line) {
                in_assignment_continuation = true;
            }
            pending_comment = None;
            continue;
        }

        if let Some(colon_idx) = trimmed.find(':') {
            let lhs = trimmed[..colon_idx].trim();
            let rhs_after_colon = &trimmed[colon_idx + 1..];
            // Skip variable assignments (`FOO = bar:baz`, `FOO := bar`, `FOO ::= bar`, `FOO :::= bar`).
            let is_assignment = lhs.contains('=')
                || rhs_after_colon.starts_with('=')
                || rhs_after_colon.starts_with(":=")
                || rhs_after_colon.starts_with("::=");
            if is_assignment {
                if ends_with_unescaped_backslash(line) {
                    in_assignment_continuation = true;
                }
            } else if !lhs.is_empty() {
                let inline_doc = rhs_after_colon
                    .split_once("##")
                    .map(|(_, d)| d.trim())
                    .filter(|d| !d.is_empty());
                let desc = inline_doc.or(pending_comment.as_deref()).unwrap_or("");

                for target in lhs.split_whitespace() {
                    if out.len() >= MAX_TASK_ENTRIES {
                        break;
                    }
                    // Exclude special targets (`.PHONY`, `.DEFAULT`, `.SILENT`, etc.) and pattern/var rules.
                    if target.starts_with('.')
                        || target.contains(['%', '$', '(', ')', '=', ';', ','])
                    {
                        continue;
                    }
                    if let Some(entry) = make_task_entry(target, desc, "Makefile target") {
                        if seen.insert(entry.text.to_ascii_lowercase()) {
                            out.push(entry);
                        }
                    }
                }
            }
        } else if trimmed.contains('=') && ends_with_unescaped_backslash(line) {
            in_assignment_continuation = true;
        }

        pending_comment = None;
    }

    out
}

fn load_makefile_targets(dir: &Path) -> Vec<Entry> {
    for candidate in ["GNUmakefile", "makefile", "Makefile"] {
        let path = dir.join(candidate);
        if let Some(raw) = read_bounded_string(&path, MAX_TASK_FILE_BYTES) {
            return parse_makefile_targets(&raw);
        }
    }
    Vec::new()
}

// ============================================================================
// mise.toml / .mise.toml task parser
// ============================================================================

const MISE_CANDIDATES: &[&str] = &[
    "mise.toml",
    ".mise.toml",
    "mise.local.toml",
    "mise/config.toml",
    ".mise/config.toml",
    ".config/mise.toml",
    ".config/mise/config.toml",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MiseSection {
    Other,
    TasksTable,
    TaskSubtable(usize),
}

#[derive(Debug, Clone)]
struct MiseTaskRecord {
    name: String,
    desc: String,
    has_explicit_desc: bool,
    hidden: bool,
    aliases: Vec<String>,
}

fn extract_inline_table_raw_field<'a>(inline_table: &'a str, field: &str) -> Option<&'a str> {
    let inner = inline_table.trim().strip_prefix('{')?.strip_suffix('}')?;
    for seg in split_outside_quotes_and_delims(inner, ',') {
        if let Some((k, v)) = split_key_value(seg) {
            let key_clean = split_dotted_key(k)
                .ok()
                .and_then(|s| (s.len() == 1).then(|| s[0].clone()))
                .unwrap_or_else(|| k.to_string());
            if key_clean == field {
                return Some(v.trim());
            }
        }
    }
    None
}

fn parse_mise_run_value(raw_v: &str) -> Option<String> {
    if let Some(s) = unquote_simple_string(raw_v) {
        return Some(s);
    }
    if raw_v.trim().starts_with('[') {
        let items = parse_toml_string_array(raw_v)?;
        if !items.is_empty() {
            return Some(items.join(" && "));
        }
    }
    None
}

fn parse_mise_aliases(raw_v: &str) -> Vec<String> {
    let raw_list = if let Some(s) = unquote_simple_string(raw_v) {
        vec![s]
    } else {
        parse_toml_string_array(raw_v).unwrap_or_default()
    };
    raw_list
        .into_iter()
        .map(|a| sanitize_single_line(a.trim()).into_owned())
        .filter(|a| is_safe_task_name(a))
        .collect()
}

fn upsert_mise_task(
    tasks: &mut Vec<MiseTaskRecord>,
    index_by_lower: &mut HashMap<String, usize>,
    raw_name: &str,
    desc: &str,
    explicit_desc: bool,
) -> Option<usize> {
    let clean_name = sanitize_single_line(raw_name.trim());
    let name = clean_name.trim();
    if !is_safe_task_name(name) {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    if let Some(&idx) = index_by_lower.get(&lower) {
        if !desc.trim().is_empty() && (explicit_desc || !tasks[idx].has_explicit_desc) {
            tasks[idx].desc = clean_task_desc(desc, "mise task");
            tasks[idx].has_explicit_desc = explicit_desc;
        }
        return Some(idx);
    }
    if tasks.len() >= MAX_TASK_ENTRIES {
        return None;
    }
    let idx = tasks.len();
    tasks.push(MiseTaskRecord {
        name: name.to_string(),
        desc: clean_task_desc(desc, "mise task"),
        has_explicit_desc: explicit_desc,
        hidden: false,
        aliases: Vec::new(),
    });
    index_by_lower.insert(lower, idx);
    Some(idx)
}

fn apply_mise_task_field(task: &mut MiseTaskRecord, field: &str, raw_v: &str) {
    match field {
        "description" => {
            if let Some(d) = unquote_simple_string(raw_v) {
                task.desc = clean_task_desc(&d, "mise task");
                task.has_explicit_desc = true;
            }
        }
        "run" if !task.has_explicit_desc => {
            if let Some(r) = parse_mise_run_value(raw_v) {
                task.desc = clean_task_desc(&r, "mise task");
            }
        }
        "hide" => match raw_v.trim() {
            "true" => task.hidden = true,
            "false" => task.hidden = false,
            _ => {}
        },
        "alias" => {
            for alias in parse_mise_aliases(raw_v) {
                if !task.aliases.iter().any(|a| a.eq_ignore_ascii_case(&alias)) {
                    task.aliases.push(alias);
                }
            }
        }
        _ => {}
    }
}

fn parse_mise_toml_tasks(content: &str) -> Vec<Entry> {
    let body = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut tasks: Vec<MiseTaskRecord> = Vec::new();
    let mut index_by_lower: HashMap<String, usize> = HashMap::new();
    let mut section = MiseSection::Other;

    let mut lines = body
        .lines()
        .take(MAX_TASK_LINES)
        .map(|l| strip_comment(l).trim())
        .filter(|l| !l.is_empty())
        .peekable();

    while let Some(line) = lines.next() {
        if line.starts_with('[') {
            match parse_section_header(line) {
                Ok(SectionHeader::Table(hdr)) => match split_dotted_key(hdr) {
                    Ok(segs) if segs.len() == 1 && segs[0] == "tasks" => {
                        section = MiseSection::TasksTable;
                    }
                    Ok(segs) if segs.len() == 2 && segs[0] == "tasks" => {
                        section =
                            upsert_mise_task(&mut tasks, &mut index_by_lower, &segs[1], "", false)
                                .map(MiseSection::TaskSubtable)
                                .unwrap_or(MiseSection::Other);
                    }
                    _ => section = MiseSection::Other,
                },
                Ok(SectionHeader::ArrayOfTables(_)) | Err(_) => {
                    section = MiseSection::Other;
                }
            }
            continue;
        }

        let Some((raw_k, raw_v_start)) = split_key_value(line) else {
            continue;
        };
        let mut val_buf;
        let raw_v = if (raw_v_start.starts_with('[') || raw_v_start.starts_with('{'))
            && !has_balanced_delimiters(raw_v_start)
        {
            val_buf = raw_v_start.to_string();
            while let Some(&next_line) = lines.peek() {
                if next_line.starts_with('[') {
                    break;
                }
                let consumed = lines.next().expect("peeked line exists");
                val_buf.push(' ');
                val_buf.push_str(consumed);
                if has_balanced_delimiters(&val_buf) {
                    break;
                }
            }
            val_buf.as_str()
        } else {
            raw_v_start
        };

        let Ok(key_segs) = split_dotted_key(raw_k) else {
            continue;
        };

        match section {
            MiseSection::TasksTable => {
                if key_segs.len() == 1 {
                    let task_name = &key_segs[0];
                    if raw_v.trim().starts_with('{') {
                        if let Some(idx) =
                            upsert_mise_task(&mut tasks, &mut index_by_lower, task_name, "", false)
                        {
                            if let Some(v) = extract_inline_table_raw_field(raw_v, "description") {
                                apply_mise_task_field(&mut tasks[idx], "description", v);
                            }
                            if let Some(v) = extract_inline_table_raw_field(raw_v, "run") {
                                apply_mise_task_field(&mut tasks[idx], "run", v);
                            }
                            if let Some(v) = extract_inline_table_raw_field(raw_v, "hide") {
                                apply_mise_task_field(&mut tasks[idx], "hide", v);
                            }
                            if let Some(v) = extract_inline_table_raw_field(raw_v, "alias") {
                                apply_mise_task_field(&mut tasks[idx], "alias", v);
                            }
                        }
                    } else if let Some(desc) = parse_mise_run_value(raw_v) {
                        let _ = upsert_mise_task(
                            &mut tasks,
                            &mut index_by_lower,
                            task_name,
                            &desc,
                            false,
                        );
                    }
                } else if key_segs.len() == 2 {
                    if let Some(idx) =
                        upsert_mise_task(&mut tasks, &mut index_by_lower, &key_segs[0], "", false)
                    {
                        apply_mise_task_field(&mut tasks[idx], &key_segs[1], raw_v);
                    }
                }
            }
            MiseSection::TaskSubtable(idx) => {
                if key_segs.len() == 1 {
                    apply_mise_task_field(&mut tasks[idx], &key_segs[0], raw_v);
                }
            }
            MiseSection::Other => {}
        }
    }

    tasks
        .into_iter()
        .filter(|t| !t.hidden)
        .map(|t| {
            let mut entry = Entry::new(t.name.clone(), t.name, EntryKind::Subcmd, t.desc);
            entry.aliases = t.aliases;
            entry
        })
        .collect()
}

fn load_mise_toml_tasks(dir: &Path) -> Vec<Entry> {
    for candidate in MISE_CANDIDATES {
        let path = dir.join(candidate);
        if let Some(raw) = read_bounded_string(&path, MAX_TASK_FILE_BYTES) {
            return parse_mise_toml_tasks(&raw);
        }
    }
    Vec::new()
}

// ============================================================================
// Taskfile.yml / Taskfile.yaml parser (`task`)
// ============================================================================

const TASKFILE_CANDIDATES: &[&str] = &[
    "Taskfile.yml",
    "Taskfile.yaml",
    "taskfile.yml",
    "taskfile.yaml",
];

fn leading_spaces(line: &str) -> usize {
    line.bytes().take_while(|&b| b == b' ').count()
}

fn parse_yaml_scalar_value(raw: &str) -> String {
    let trimmed = strip_comment(raw).trim();
    if let Some(unquoted) = unquote_simple_string(trimmed) {
        unquoted
    } else {
        trimmed.to_string()
    }
}

fn parse_taskfile_yaml(content: &str) -> Vec<Entry> {
    #[derive(Default)]
    struct TaskRec {
        name: String,
        desc: String,
        summary: String,
        cmd: String,
        internal: bool,
        aliases: Vec<String>,
    }

    let body = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut records: Vec<TaskRec> = Vec::new();
    let mut seen = HashSet::new();
    let mut in_tasks = false;
    let mut task_indent: Option<usize> = None;
    let mut field_indent: Option<usize> = None;
    let mut in_cmds = false;
    let mut in_aliases = false;
    let mut current: Option<TaskRec> = None;

    let flush = |cur: &mut Option<TaskRec>, out: &mut Vec<TaskRec>, seen: &mut HashSet<String>| {
        if let Some(rec) = cur.take() {
            if !rec.internal
                && out.len() < MAX_TASK_ENTRIES
                && is_safe_task_name(&rec.name)
                && seen.insert(rec.name.to_ascii_lowercase())
            {
                out.push(rec);
            }
        }
    };

    for raw_line in body.lines().take(MAX_TASK_LINES) {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed == "---" || trimmed == "..." {
            continue;
        }
        let indent = leading_spaces(line);
        if indent == 0 {
            flush(&mut current, &mut records, &mut seen);
            in_tasks = trimmed == "tasks:" || trimmed.starts_with("tasks: ");
            task_indent = None;
            field_indent = None;
            in_cmds = false;
            in_aliases = false;
            continue;
        }
        if !in_tasks {
            continue;
        }
        let t_indent = *task_indent.get_or_insert(indent);
        if indent < t_indent {
            flush(&mut current, &mut records, &mut seen);
            in_tasks = false;
            continue;
        }
        if indent == t_indent {
            flush(&mut current, &mut records, &mut seen);
            field_indent = None;
            in_cmds = false;
            in_aliases = false;
            let no_comment = strip_comment(trimmed).trim();
            if let Some((raw_k, raw_v)) = no_comment.split_once(':') {
                let name =
                    unquote_simple_string(raw_k.trim()).unwrap_or_else(|| raw_k.trim().to_string());
                let name = sanitize_single_line(name.trim()).into_owned();
                if is_safe_task_name(&name) {
                    let mut rec = TaskRec {
                        name,
                        ..TaskRec::default()
                    };
                    let val = raw_v.trim();
                    if !val.is_empty() {
                        rec.cmd = parse_yaml_scalar_value(val);
                    }
                    current = Some(rec);
                }
            }
            continue;
        }
        let Some(ref mut rec) = current else {
            continue;
        };
        if (in_cmds || in_aliases) && trimmed.starts_with("- ") {
            let item = parse_yaml_scalar_value(&trimmed[2..]);
            if in_cmds && rec.cmd.is_empty() && !item.is_empty() {
                rec.cmd = item;
            } else if in_aliases {
                let clean = sanitize_single_line(item.trim()).into_owned();
                if is_safe_task_name(&clean)
                    && !rec.aliases.iter().any(|a| a.eq_ignore_ascii_case(&clean))
                {
                    rec.aliases.push(clean);
                }
            }
            continue;
        }
        let f_indent = *field_indent.get_or_insert(indent);
        if indent > f_indent {
            continue;
        }
        in_cmds = false;
        in_aliases = false;
        let no_comment = strip_comment(trimmed).trim();
        if let Some((raw_k, raw_v)) = no_comment.split_once(':') {
            let key = raw_k.trim();
            let val = raw_v.trim();
            match key {
                "desc" => rec.desc = parse_yaml_scalar_value(val),
                "summary" => rec.summary = parse_yaml_scalar_value(val),
                "internal" => {
                    rec.internal = val.eq_ignore_ascii_case("true");
                }
                "cmds" => {
                    if val.is_empty() {
                        in_cmds = true;
                    } else if rec.cmd.is_empty() {
                        rec.cmd = parse_yaml_scalar_value(val);
                    }
                }
                "aliases" => {
                    if val.is_empty() {
                        in_aliases = true;
                    } else if val.starts_with('[') && val.ends_with(']') {
                        for item in val[1..val.len() - 1].split(',') {
                            let clean = sanitize_single_line(parse_yaml_scalar_value(item).trim())
                                .into_owned();
                            if is_safe_task_name(&clean)
                                && !rec.aliases.iter().any(|a| a.eq_ignore_ascii_case(&clean))
                            {
                                rec.aliases.push(clean);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    flush(&mut current, &mut records, &mut seen);

    records
        .into_iter()
        .map(|rec| {
            let raw_desc = if !rec.desc.is_empty() {
                rec.desc
            } else if !rec.summary.is_empty() {
                rec.summary
            } else {
                rec.cmd
            };
            let mut entry = Entry::new(
                rec.name.clone(),
                rec.name,
                EntryKind::Subcmd,
                clean_task_desc(&raw_desc, "Taskfile task"),
            );
            entry.aliases = rec.aliases;
            entry
        })
        .collect()
}

fn load_taskfile_tasks(dir: &Path) -> Vec<Entry> {
    for candidate in TASKFILE_CANDIDATES {
        let path = dir.join(candidate);
        if let Some(raw) = read_bounded_string(&path, MAX_TASK_FILE_BYTES) {
            return parse_taskfile_yaml(&raw);
        }
    }
    Vec::new()
}

// ============================================================================
// deno.json / deno.jsonc parser (`deno task`)
// ============================================================================

const DENO_CANDIDATES: &[&str] = &["deno.json", "deno.jsonc"];

fn strip_jsonc_comments_and_trailing_commas(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut no_comments = String::with_capacity(input.len());
    let mut in_string = false;
    let mut escaped = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            no_comments.push(b as char);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            no_comments.push('"');
            i += 1;
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            let ch = input[i..].chars().next().unwrap();
            no_comments.push(ch);
            i += ch.len_utf8();
        }
    }

    // Remove trailing commas immediately before `}` or `]` outside strings.
    let mut out = String::with_capacity(no_comments.len());
    let chars: Vec<char> = no_comments.chars().collect();
    let mut in_str = false;
    let mut esc = false;
    let mut idx = 0usize;
    while idx < chars.len() {
        let ch = chars[idx];
        if in_str {
            out.push(ch);
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_str = false;
            }
            idx += 1;
            continue;
        }
        if ch == '"' {
            in_str = true;
            out.push(ch);
            idx += 1;
            continue;
        }
        if ch == ',' {
            let mut look = idx + 1;
            while look < chars.len() && chars[look].is_whitespace() {
                look += 1;
            }
            if matches!(chars.get(look), Some('}' | ']')) {
                idx += 1;
                continue;
            }
        }
        out.push(ch);
        idx += 1;
    }
    out
}

fn parse_deno_json_tasks(content: &str) -> Vec<Entry> {
    let trimmed = content.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let clean = strip_jsonc_comments_and_trailing_commas(trimmed);
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&clean) else {
        return Vec::new();
    };
    let Some(tasks) = val.get("tasks").and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(tasks.len().min(MAX_TASK_ENTRIES));
    let mut seen = HashSet::with_capacity(tasks.len().min(MAX_TASK_ENTRIES));
    for (name, spec) in tasks {
        if out.len() >= MAX_TASK_ENTRIES {
            break;
        }
        let desc = if let Some(s) = spec.as_str() {
            s
        } else if let Some(obj) = spec.as_object() {
            obj.get("description")
                .and_then(|v| v.as_str())
                .or_else(|| obj.get("command").and_then(|v| v.as_str()))
                .unwrap_or("")
        } else {
            continue;
        };
        if let Some(entry) = make_task_entry(name, desc, "deno.json task") {
            if seen.insert(entry.text.to_ascii_lowercase()) {
                out.push(entry);
            }
        }
    }
    out
}

fn load_deno_tasks(dir: &Path) -> Vec<Entry> {
    for candidate in DENO_CANDIDATES {
        let path = dir.join(candidate);
        if let Some(raw) = read_bounded_string(&path, MAX_TASK_FILE_BYTES) {
            return parse_deno_json_tasks(&raw);
        }
    }
    Vec::new()
}

// ============================================================================
// .cargo/config.toml / .cargo/config parser (`cargo` `[alias]`)
// ============================================================================

const CARGO_CONFIG_CANDIDATES: &[&str] = &[".cargo/config.toml", ".cargo/config"];

fn parse_cargo_config_aliases(content: &str) -> Vec<Entry> {
    let body = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut in_alias = false;

    let mut lines = body
        .lines()
        .take(MAX_TASK_LINES)
        .map(|l| strip_comment(l).trim())
        .filter(|l| !l.is_empty())
        .peekable();

    while let Some(line) = lines.next() {
        if out.len() >= MAX_TASK_ENTRIES {
            break;
        }
        if line.starts_with('[') {
            in_alias = match parse_section_header(line) {
                Ok(SectionHeader::Table(hdr)) => split_dotted_key(hdr)
                    .ok()
                    .is_some_and(|s| s.len() == 1 && s[0] == "alias"),
                Ok(SectionHeader::ArrayOfTables(_)) | Err(_) => false,
            };
            continue;
        }
        if !in_alias {
            continue;
        }
        let Some((raw_k, raw_v_start)) = split_key_value(line) else {
            continue;
        };
        let mut val_buf;
        let raw_v = if raw_v_start.starts_with('[') && !has_balanced_delimiters(raw_v_start) {
            val_buf = raw_v_start.to_string();
            while let Some(&next_line) = lines.peek() {
                if next_line.starts_with('[') {
                    break;
                }
                let consumed = lines.next().expect("peeked line exists");
                val_buf.push(' ');
                val_buf.push_str(consumed);
                if has_balanced_delimiters(&val_buf) {
                    break;
                }
            }
            val_buf.as_str()
        } else {
            raw_v_start
        };
        let Ok(key_segs) = split_dotted_key(raw_k) else {
            continue;
        };
        if key_segs.len() != 1 {
            continue;
        }
        let desc = if let Some(s) = unquote_simple_string(raw_v) {
            s
        } else if let Some(arr) = parse_toml_string_array(raw_v) {
            arr.join(" ")
        } else {
            continue;
        };
        if let Some(entry) = make_task_entry(&key_segs[0], &desc, "Cargo alias") {
            if seen.insert(entry.text.to_ascii_lowercase()) {
                out.push(entry);
            }
        }
    }

    out
}

fn load_cargo_aliases(dir: &Path) -> Vec<Entry> {
    for candidate in CARGO_CONFIG_CANDIDATES {
        let path = dir.join(candidate);
        if let Some(raw) = read_bounded_string(&path, MAX_TASK_FILE_BYTES) {
            return parse_cargo_config_aliases(&raw);
        }
    }
    Vec::new()
}

// ============================================================================
// Tool spec assembly, chain lookup, and front-merge helpers
// ============================================================================

fn build_run_subcmd(desc: &str, alias: Option<&str>, tasks: Vec<Entry>) -> Entry {
    let label = match alias {
        Some(a) => format!("run ({a})"),
        None => "run".to_string(),
    };
    let mut run = Entry::new("run", label, EntryKind::Subcmd, desc);
    if let Some(a) = alias {
        run.aliases.push(a.to_string());
    }
    run.children = tasks;
    run
}

fn resolve_existing_candidate_name(
    dir_names: &HashSet<String>,
    candidates: &[&str],
) -> Option<String> {
    for &candidate in candidates {
        if let Some(actual) = dir_names.iter().find(|n| n.eq_ignore_ascii_case(candidate)) {
            return Some(actual.clone());
        }
    }
    None
}

/// Read-only detection of supported project task files in `dir` (`package.json`,
/// `justfile`/`.justfile`, `GNUmakefile`/`makefile`/`Makefile`, `mise.toml`/`.mise.toml` and
/// nested mise config paths, `Taskfile.yml`/`Taskfile.yaml`, `deno.json`/`deno.jsonc`, and
/// `.cargo/config.toml`/`.cargo/config`) along with the number of parsed tasks in each file.
pub(super) fn detect_project_task_files(dir: &Path) -> Vec<(String, std::path::PathBuf, usize)> {
    const KNOWN_LOWER: &[&str] = &[
        "package.json",
        "justfile",
        ".justfile",
        "gnumakefile",
        "makefile",
        "mise.toml",
        ".mise.toml",
        "mise.local.toml",
        "taskfile.yml",
        "taskfile.yaml",
        "deno.json",
        "deno.jsonc",
    ];
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dir_names = HashSet::new();
    for entry in rd.take(10_000).flatten() {
        if let Some(name) = entry.file_name().to_str() {
            if KNOWN_LOWER
                .iter()
                .any(|known| name.eq_ignore_ascii_case(known))
            {
                dir_names.insert(name.to_string());
            }
        }
    }

    let mut found = Vec::new();

    if let Some(name) = resolve_existing_candidate_name(&dir_names, &["package.json"]) {
        let path = dir.join(&name);
        if let Some(raw) = read_bounded_string(&path, MAX_TASK_FILE_BYTES) {
            let count = parse_package_json_scripts(&raw).len();
            found.push((name, path, count));
        }
    }

    if let Some(name) = resolve_existing_candidate_name(
        &dir_names,
        &["justfile", "Justfile", ".justfile", ".Justfile"],
    ) {
        let path = dir.join(&name);
        if let Some(raw) = read_bounded_string(&path, MAX_TASK_FILE_BYTES) {
            let count = parse_justfile_recipes(&raw).len();
            found.push((name, path, count));
        }
    }

    if let Some(name) =
        resolve_existing_candidate_name(&dir_names, &["GNUmakefile", "makefile", "Makefile"])
    {
        let path = dir.join(&name);
        if let Some(raw) = read_bounded_string(&path, MAX_TASK_FILE_BYTES) {
            let count = parse_makefile_targets(&raw).len();
            found.push((name, path, count));
        }
    }

    let mise_found = resolve_existing_candidate_name(
        &dir_names,
        &["mise.toml", ".mise.toml", "mise.local.toml"],
    )
    .map(|n| {
        let p = dir.join(&n);
        (n, p)
    })
    .or_else(|| {
        MISE_CANDIDATES[3..].iter().find_map(|rel| {
            let p = dir.join(rel);
            p.is_file().then(|| ((*rel).to_string(), p))
        })
    });
    if let Some((name, path)) = mise_found {
        if let Some(raw) = read_bounded_string(&path, MAX_TASK_FILE_BYTES) {
            let count = parse_mise_toml_tasks(&raw).len();
            found.push((name, path, count));
        }
    }

    if let Some(name) = resolve_existing_candidate_name(&dir_names, TASKFILE_CANDIDATES) {
        let path = dir.join(&name);
        if let Some(raw) = read_bounded_string(&path, MAX_TASK_FILE_BYTES) {
            let count = parse_taskfile_yaml(&raw).len();
            found.push((name, path, count));
        }
    }

    if let Some(name) = resolve_existing_candidate_name(&dir_names, DENO_CANDIDATES) {
        let path = dir.join(&name);
        if let Some(raw) = read_bounded_string(&path, MAX_TASK_FILE_BYTES) {
            let count = parse_deno_json_tasks(&raw).len();
            found.push((name, path, count));
        }
    }

    for rel in CARGO_CONFIG_CANDIDATES {
        let path = dir.join(rel);
        if let Some(raw) = read_bounded_string(&path, MAX_TASK_FILE_BYTES) {
            let count = parse_cargo_config_aliases(&raw).len();
            found.push(((*rel).to_string(), path, count));
            break;
        }
    }

    found
}

/// Discovers project-local task targets in `dir` (`justfile`, `Makefile`, `package.json`, `mise.toml`)
/// without spawning any subprocesses and returns root tool [`Entry`] specs for catalog merging.
pub(super) fn discover_project_task_specs(dir: &Path) -> Vec<Entry> {
    let mut specs = Vec::new();

    let just_recipes = load_justfile_recipes(dir);
    if !just_recipes.is_empty() {
        let mut entry = Entry::new("just", "just", EntryKind::Cli, "Project recipes (justfile)");
        entry.children = just_recipes;
        specs.push(entry);
    }

    let make_targets = load_makefile_targets(dir);
    if !make_targets.is_empty() {
        let mut entry = Entry::new("make", "make", EntryKind::Cli, "Project targets (Makefile)");
        entry.children = make_targets;
        specs.push(entry);
    }

    let npm_scripts = load_package_json_scripts(dir);
    if !npm_scripts.is_empty() {
        let mut npm = Entry::new(
            "npm",
            "npm",
            EntryKind::Cli,
            "Project scripts (package.json)",
        );
        npm.children = vec![build_run_subcmd(
            "Run a package.json script",
            Some("run-script"),
            npm_scripts.clone(),
        )];
        specs.push(npm);

        let mut pnpm = Entry::new(
            "pnpm",
            "pnpm",
            EntryKind::Cli,
            "Project scripts (package.json)",
        );
        let mut pnpm_children = Vec::with_capacity(1 + npm_scripts.len());
        pnpm_children.push(build_run_subcmd(
            "Run a package.json script",
            None,
            npm_scripts.clone(),
        ));
        pnpm_children.extend(npm_scripts.clone());
        pnpm.children = pnpm_children;
        specs.push(pnpm);

        let mut bun = Entry::new(
            "bun",
            "bun",
            EntryKind::Cli,
            "Project scripts (package.json)",
        );
        let mut bun_children = Vec::with_capacity(1 + npm_scripts.len());
        bun_children.push(build_run_subcmd(
            "Run a package.json script",
            None,
            npm_scripts.clone(),
        ));
        bun_children.extend(npm_scripts.clone());
        bun.children = bun_children;
        specs.push(bun);

        let mut yarn = Entry::new(
            "yarn",
            "yarn",
            EntryKind::Cli,
            "Project scripts (package.json)",
        );
        let mut yarn_children = Vec::with_capacity(1 + npm_scripts.len());
        yarn_children.push(build_run_subcmd(
            "Run a package.json script",
            None,
            npm_scripts.clone(),
        ));
        yarn_children.extend(npm_scripts);
        yarn.children = yarn_children;
        specs.push(yarn);
    }

    let mise_tasks = load_mise_toml_tasks(dir);
    if !mise_tasks.is_empty() {
        let mut mise = Entry::new("mise", "mise", EntryKind::Cli, "Project tasks (mise.toml)");
        mise.children = vec![build_run_subcmd(
            "Run a mise.toml task",
            Some("r"),
            mise_tasks,
        )];
        specs.push(mise);
    }

    let taskfile_tasks = load_taskfile_tasks(dir);
    if !taskfile_tasks.is_empty() {
        let mut task_entry = Entry::new(
            "task",
            "task",
            EntryKind::Cli,
            "Project tasks (Taskfile.yml)",
        );
        task_entry.children = taskfile_tasks;
        specs.push(task_entry);
    }

    let deno_tasks = load_deno_tasks(dir);
    if !deno_tasks.is_empty() {
        let mut deno = Entry::new("deno", "deno", EntryKind::Cli, "Project tasks (deno.json)");
        let mut task_cmd = Entry::new("task", "task", EntryKind::Subcmd, "Run a deno.json task");
        task_cmd.children = deno_tasks;
        deno.children = vec![task_cmd];
        specs.push(deno);
    }

    let cargo_aliases = load_cargo_aliases(dir);
    if !cargo_aliases.is_empty() {
        let mut cargo = Entry::new(
            "cargo",
            "cargo",
            EntryKind::Cli,
            "Project aliases (.cargo/config.toml)",
        );
        cargo.children = cargo_aliases;
        specs.push(cargo);
    }

    specs
}

fn exe_stem_lower(exe: &str) -> Option<String> {
    Path::new(exe)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
}

/// Returns project-local task entries in `dir` matching `chain` (e.g. `["just"]`, `["make"]`,
/// `["npm", "run"]`, `["pnpm"]`, `["bun"]`, `["yarn"]`, `["mise", "run"]`, `["task"]`,
/// `["deno", "task"]`, `["cargo"]`), performing zero filesystem I/O for unrelated commands.
pub(super) fn project_task_entries_for_chain(dir: &Path, chain: &[&str]) -> Vec<Entry> {
    let Some(root) = chain.first().and_then(|exe| exe_stem_lower(exe)) else {
        return Vec::new();
    };
    match (root.as_str(), chain.len()) {
        ("just", 1) => load_justfile_recipes(dir),
        ("make", 1) => load_makefile_targets(dir),
        ("npm", 1) => {
            let scripts = load_package_json_scripts(dir);
            if scripts.is_empty() {
                Vec::new()
            } else {
                vec![build_run_subcmd(
                    "Run a package.json script",
                    Some("run-script"),
                    scripts,
                )]
            }
        }
        ("npm", 2)
            if chain[1].eq_ignore_ascii_case("run")
                || chain[1].eq_ignore_ascii_case("run-script") =>
        {
            load_package_json_scripts(dir)
        }
        ("pnpm" | "bun" | "yarn", 1) => {
            let scripts = load_package_json_scripts(dir);
            if scripts.is_empty() {
                Vec::new()
            } else {
                let mut out = Vec::with_capacity(1 + scripts.len());
                out.push(build_run_subcmd(
                    "Run a package.json script",
                    None,
                    scripts.clone(),
                ));
                out.extend(scripts);
                out
            }
        }
        ("pnpm" | "bun" | "yarn", 2) if chain[1].eq_ignore_ascii_case("run") => {
            load_package_json_scripts(dir)
        }
        ("mise", 1) => {
            let tasks = load_mise_toml_tasks(dir);
            if tasks.is_empty() {
                Vec::new()
            } else {
                vec![build_run_subcmd("Run a mise.toml task", Some("r"), tasks)]
            }
        }
        ("mise", 2)
            if chain[1].eq_ignore_ascii_case("run") || chain[1].eq_ignore_ascii_case("r") =>
        {
            load_mise_toml_tasks(dir)
        }
        ("task", 1) => load_taskfile_tasks(dir),
        ("deno", 1) => {
            let tasks = load_deno_tasks(dir);
            if tasks.is_empty() {
                Vec::new()
            } else {
                let mut task_cmd =
                    Entry::new("task", "task", EntryKind::Subcmd, "Run a deno.json task");
                task_cmd.children = tasks;
                vec![task_cmd]
            }
        }
        ("deno", 2) if chain[1].eq_ignore_ascii_case("task") => load_deno_tasks(dir),
        ("cargo", 1) => load_cargo_aliases(dir),
        _ => Vec::new(),
    }
}

/// Prepends `tasks` to `target` without duplicating entries; when a matching `Subcmd` (such as
/// `run`) already exists in `target`, merges `task.children` to the front of its children.
pub(super) fn merge_task_entries_front(target: &mut Vec<Entry>, tasks: Vec<Entry>) {
    if tasks.is_empty() {
        return;
    }
    let mut prefix = Vec::with_capacity(tasks.len());
    let mut seen_prefix = HashSet::with_capacity(tasks.len());

    for task in tasks {
        if let Some(existing) = target
            .iter_mut()
            .find(|e| !e.is_placeholder() && e.text.eq_ignore_ascii_case(&task.text))
        {
            if !task.children.is_empty() {
                merge_task_entries_front(&mut existing.children, task.children);
            }
            for alias in task.aliases {
                if !existing
                    .aliases
                    .iter()
                    .any(|a| a.eq_ignore_ascii_case(&alias))
                {
                    existing.aliases.push(alias);
                }
            }
            continue;
        }
        let key = task.text.to_ascii_lowercase();
        if seen_prefix.insert(key) {
            prefix.push(task);
        }
    }

    if !prefix.is_empty() {
        prefix.append(target);
        *target = prefix;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_project_dir(label: &str) -> std::path::PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!(
            "zpane_proj_tasks_{label}_{}_{nonce}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_discover_project_tasks_from_package_just_make_and_mise_in_temp_dir() {
        let dir = make_temp_project_dir("all");

        fs::write(
            dir.join("package.json"),
            r#"{
  "name": "demo-app",
  "scripts": {
    "dev": "vite",
    "build:prod": "vite build --mode production",
    "test": "vitest run"
  }
}"#,
        )
        .unwrap();

        fs::write(
            dir.join("justfile"),
            r#"
default := "debug"
export RUST_LOG := "info"
alias b := build

# Build release workspace
build:
    cargo build --release

[doc('Run test suite')]
test filter="":
    cargo test {{filter}}

@lint *args: build
    cargo clippy {{args}}

[private]
secret:
    echo hidden

_helper:
    echo private
"#,
        )
        .unwrap();

        fs::write(
            dir.join("Makefile"),
            concat!(
                ".PHONY: build test clean\n",
                "CC := gcc\n",
                "CFLAGS = -O2\n\n",
                "build: ## Build project binary\n",
                "\tcargo build\n\n",
                "# Clean build outputs\n",
                "clean:\n",
                "\trm -rf target\n\n",
                "%.o: %.c\n",
                "\t$(CC) -c $<\n\n",
                "$(OUT)/bin:\n",
                "\tmkdir -p $(OUT)\n",
            ),
        )
        .unwrap();

        fs::write(
            dir.join(".mise.toml"),
            r#"
[tools]
rust = "latest"

[tasks]
lint = "cargo clippy"
fmt = { run = "cargo fmt --check", description = "Check Rust formatting" }

[tasks.release]
description = "Build release artifacts"
run = "cargo build --release"

[tasks."db:migrate"]
run = "sqlx migrate run"

[tasks.release.env]
RUST_BACKTRACE = "1"
"#,
        )
        .unwrap();

        let specs = discover_project_task_specs(&dir);

        // 1. justfile recipes (excluding private/_helper and variable assignments)
        let just = specs.iter().find(|e| e.text == "just").expect("just spec");
        let just_names: Vec<&str> = just.children.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(just_names, vec!["build", "test", "lint"]);
        assert_eq!(just.children[0].desc, "Build release workspace");
        assert_eq!(just.children[1].desc, "Run test suite");

        // 2. Makefile targets (excluding .PHONY, assignments, pattern rules, and $(VAR) targets)
        let make = specs.iter().find(|e| e.text == "make").expect("make spec");
        let make_names: Vec<&str> = make.children.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(make_names, vec!["build", "clean"]);
        assert_eq!(make.children[0].desc, "Build project binary");
        assert_eq!(make.children[1].desc, "Clean build outputs");

        // 3. package.json scripts under npm (run), pnpm, bun, and yarn
        let npm = specs.iter().find(|e| e.text == "npm").expect("npm spec");
        let npm_run = npm.walk_chain(&["run"]).expect("npm run");
        let npm_script_names: Vec<&str> =
            npm_run.children.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(npm_script_names, vec!["build:prod", "dev", "test"]);
        assert!(npm.walk_chain(&["run-script"]).is_some());

        for pm in ["pnpm", "bun", "yarn"] {
            let entry = specs.iter().find(|e| e.text == pm).expect("pm spec");
            assert!(entry.children.iter().any(|c| c.text == "dev"));
            assert!(entry.children.iter().any(|c| c.text == "build:prod"));
            assert!(entry
                .walk_chain(&["run"])
                .is_some_and(|r| r.children.iter().any(|c| c.text == "test")));
        }

        // 4. .mise.toml tasks under mise (run / r), skipping [tools] and [tasks.release.env]
        let mise = specs.iter().find(|e| e.text == "mise").expect("mise spec");
        let mise_run = mise.walk_chain(&["r"]).expect("mise run via alias r");
        let mise_names: Vec<&str> = mise_run.children.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(mise_names, vec!["lint", "fmt", "release", "db:migrate"]);
        assert_eq!(
            mise_run
                .children
                .iter()
                .find(|c| c.text == "fmt")
                .unwrap()
                .desc,
            "Check Rust formatting"
        );
        assert_eq!(
            mise_run
                .children
                .iter()
                .find(|c| c.text == "release")
                .unwrap()
                .desc,
            "Build release artifacts"
        );

        // 5. Direct chain lookup returns expected Pane 2/3 targets and ignores unrelated tools
        assert_eq!(
            project_task_entries_for_chain(&dir, &["npm", "run"])
                .iter()
                .map(|e| e.text.as_str())
                .collect::<Vec<_>>(),
            vec!["build:prod", "dev", "test"]
        );
        assert_eq!(
            project_task_entries_for_chain(&dir, &["yarn", "run"])
                .iter()
                .map(|e| e.text.as_str())
                .collect::<Vec<_>>(),
            vec!["build:prod", "dev", "test"]
        );
        assert!(project_task_entries_for_chain(&dir, &["yarn"])
            .iter()
            .any(|e| e.text == "dev"));
        assert_eq!(
            project_task_entries_for_chain(&dir, &["mise", "run"])
                .iter()
                .map(|e| e.text.as_str())
                .collect::<Vec<_>>(),
            vec!["lint", "fmt", "release", "db:migrate"]
        );
        assert!(project_task_entries_for_chain(&dir, &["git"]).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_project_tasks_sanitizes_hostile_names_descriptions_and_enforces_bounds() {
        let dir = make_temp_project_dir("pentest");

        // Hostile package.json with option injection, shell metachars, traversal, BiDi/ANSI controls
        fs::write(
            dir.join("package.json"),
            serde_json::json!({
                "scripts": {
                    "-rf": "rm -rf /",
                    "../escape": "bad",
                    "cmd;id": "inject",
                    "$(whoami)": "subshell",
                    "good": "echo ok\x1b[31m\u{202e}\r\nevil"
                }
            })
            .to_string(),
        )
        .unwrap();

        // Oversized Makefile (> MAX_TASK_FILE_BYTES) must be rejected cleanly
        let huge_makefile = "a:\n\techo hi\n".repeat((MAX_TASK_FILE_BYTES as usize / 8) + 100);
        fs::write(dir.join("Makefile"), huge_makefile).unwrap();

        // justfile with more than MAX_TASK_ENTRIES recipes must cap cleanly
        let mut many_just = String::new();
        for i in 0..(MAX_TASK_ENTRIES + 50) {
            many_just.push_str(&format!("task_{i:04}:\n    echo {i}\n"));
        }
        fs::write(dir.join(".justfile"), many_just).unwrap();

        let npm_scripts = project_task_entries_for_chain(&dir, &["npm", "run"]);
        assert_eq!(npm_scripts.len(), 1);
        assert_eq!(npm_scripts[0].text, "good");
        assert!(!npm_scripts[0].desc.contains('\x1b'));
        assert!(!npm_scripts[0].desc.contains("[31m"));
        assert!(!npm_scripts[0].desc.contains('\u{202e}'));
        assert!(!npm_scripts[0].desc.contains('\n'));
        assert!(!npm_scripts[0].desc.contains('\r'));

        assert!(
            project_task_entries_for_chain(&dir, &["make"]).is_empty(),
            "oversized Makefile must be skipped safely"
        );

        let just_recipes = project_task_entries_for_chain(&dir, &["just"]);
        assert_eq!(just_recipes.len(), MAX_TASK_ENTRIES);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_taskfile_deno_jsonc_cargo_aliases_mise_advanced_just_and_makefile_edge_cases() {
        let dir = make_temp_project_dir("extended");

        // Taskfile.yml with desc, summary, cmds fallback, internal skip, aliases
        fs::write(
            dir.join("Taskfile.yml"),
            r#"
version: '3'
tasks:
  build:
    desc: Compile binary
    aliases: [b, bld]
    cmds:
      - cargo build
  check:
    summary: Run checks
    cmds:
      - cargo test
  hidden:
    internal: true
    cmds:
      - echo secret
  quick:
    cmds:
      - echo hi
"#,
        )
        .unwrap();

        // deno.jsonc with comments, trailing commas, object task, and non-string skip
        fs::write(
            dir.join("deno.jsonc"),
            r#"{
  // line comment
  "tasks": {
    "dev": "deno run --watch main.ts", /* block comment */
    "lint": { "command": "deno lint", "description": "Lint TS files", },
    "bad": 123,
  },
}"#,
        )
        .unwrap();

        // .cargo/config.toml with string and array aliases
        fs::create_dir_all(dir.join(".cargo")).unwrap();
        fs::write(
            dir.join(".cargo/config.toml"),
            r#"
[alias]
xtask = ["run", "--package", "xtask", "--"]
t = "test --workspace"
"#,
        )
        .unwrap();

        // Nested .mise/config.toml with dotted keys, array run, hide, alias, and [[array]] reset
        fs::create_dir_all(dir.join(".mise")).unwrap();
        fs::write(
            dir.join(".mise/config.toml"),
            r#"
[tasks]
fmt.run = ["cargo fmt", "cargo check"]
fmt.alias = ["f"]
secret.run = "echo no"
secret.hide = true

[[env]]
name = "should_reset"
[tasks.pub]
"description" = "Published task"
"#,
        )
        .unwrap();

        // justfile with quote-aware private check, trailing comment on attr, and spaced doc()
        fs::write(
            dir.join("justfile"),
            r#"
alias b := build
[doc( "Build with private, notes" )] # attr comment
build:
    echo build
[private] # hidden recipe
secret:
    echo hidden
"#,
        )
        .unwrap();

        // Makefile with :::= and backslash-continued assignment
        fs::write(
            dir.join("Makefile"),
            "FOO :::= bar\nITEMS = one \\\nfake_target: dep\nreal:\n\techo ok\n",
        )
        .unwrap();

        // package.json skipping non-string script entry
        fs::write(
            dir.join("package.json"),
            r#"{"scripts":{"ok":"vite","bad":42}}"#,
        )
        .unwrap();

        let specs = discover_project_task_specs(&dir);
        let task = specs.iter().find(|e| e.text == "task").expect("task spec");
        assert_eq!(
            task.children
                .iter()
                .map(|e| e.text.as_str())
                .collect::<Vec<_>>(),
            vec!["build", "check", "quick"]
        );
        assert_eq!(task.children[0].aliases, vec!["b", "bld"]);
        assert_eq!(task.children[1].desc, "Run checks");
        assert_eq!(task.children[2].desc, "echo hi");

        let deno_tasks = project_task_entries_for_chain(&dir, &["deno", "task"]);
        assert_eq!(
            deno_tasks
                .iter()
                .map(|e| e.text.as_str())
                .collect::<Vec<_>>(),
            vec!["dev", "lint"]
        );
        assert_eq!(deno_tasks[1].desc, "Lint TS files");

        let cargo_aliases = project_task_entries_for_chain(&dir, &["cargo"]);
        assert_eq!(
            cargo_aliases
                .iter()
                .map(|e| e.text.as_str())
                .collect::<Vec<_>>(),
            vec!["xtask", "t"]
        );
        assert_eq!(cargo_aliases[0].desc, "run --package xtask --");

        let mise_tasks = project_task_entries_for_chain(&dir, &["mise", "run"]);
        assert_eq!(
            mise_tasks
                .iter()
                .map(|e| e.text.as_str())
                .collect::<Vec<_>>(),
            vec!["fmt", "pub"]
        );
        assert_eq!(mise_tasks[0].desc, "cargo fmt && cargo check");
        assert_eq!(mise_tasks[0].aliases, vec!["f"]);

        let just = project_task_entries_for_chain(&dir, &["just"]);
        assert_eq!(
            just.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(),
            vec!["build"]
        );
        assert_eq!(just[0].desc, "Build with private, notes");
        assert_eq!(just[0].aliases, vec!["b"]);

        let make = project_task_entries_for_chain(&dir, &["make"]);
        assert_eq!(
            make.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(),
            vec!["real"]
        );

        let npm = project_task_entries_for_chain(&dir, &["npm", "run"]);
        assert_eq!(
            npm.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(),
            vec!["ok"]
        );

        // detect_project_task_files detects all 7 files including nested .mise and .cargo
        let detected = detect_project_task_files(&dir);
        let files: Vec<&str> = detected.iter().map(|(f, _, _)| f.as_str()).collect();
        for expected in [
            "package.json",
            "justfile",
            "Makefile",
            ".mise/config.toml",
            "Taskfile.yml",
            "deno.jsonc",
            ".cargo/config.toml",
        ] {
            assert!(files.contains(&expected), "missing {expected} in {files:?}");
        }

        // Case-insensitive resolve_existing_candidate_name returns actual on-disk name
        let on_disk: HashSet<String> = ["MY_TASKFILE.YML".to_string()].into_iter().collect();
        assert_eq!(
            resolve_existing_candidate_name(&on_disk, &["my_taskfile.yml"]),
            Some("MY_TASKFILE.YML".to_string())
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
