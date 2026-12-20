use super::catalog::{home_dir, non_empty_abs_env_path, ShellDialect};
use crate::sanitize::{sanitize_single_line, strip_help_text_escapes};
use std::borrow::Cow;
use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const MAX_HISTORY_CMD_BYTES: usize = 4096;

fn is_sqlite_file(path: &Path) -> bool {
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut header = [0u8; 16];
    matches!(f.read_exact(&mut header), Ok(())) && &header == b"SQLite format 3\0"
}

fn unmetafy_zsh_bytes(raw: &[u8]) -> Vec<u8> {
    if !raw.contains(&0x83) {
        return raw.to_vec();
    }
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] == 0x83 {
            if let Some(&next) = raw.get(i + 1) {
                out.push(next ^ 0x20);
                i += 2;
                continue;
            }
        }
        out.push(raw[i]);
        i += 1;
    }
    out
}

fn read_tail_history_string(path: &Path, max_bytes: u64, unmetafy_zsh: bool) -> Option<String> {
    let pre = fs::metadata(path).ok()?;
    if !pre.file_type().is_file() {
        return None;
    }
    let mut file = fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let len = meta.len();
    let drop_first_line = if len > max_bytes {
        file.seek(SeekFrom::Start(len - max_bytes)).ok()?;
        true
    } else {
        false
    };
    let mut buf = Vec::with_capacity(len.min(max_bytes).min(65_536) as usize);
    file.take(max_bytes).read_to_end(&mut buf).ok()?;
    let decoded_bytes = if unmetafy_zsh {
        unmetafy_zsh_bytes(&buf)
    } else {
        buf
    };
    let text = String::from_utf8_lossy(&decoded_bytes);
    if drop_first_line {
        if let Some((_, rest)) = text.split_once('\n') {
            return Some(rest.to_string());
        }
    }
    Some(text.into_owned())
}

fn is_unclosed_single_quote(s: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in s.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if !in_single => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            _ => {}
        }
    }
    in_single
}

fn append_bounded_part(buf: &mut String, part: &str) {
    if part.is_empty() || buf.len() >= MAX_HISTORY_CMD_BYTES {
        return;
    }
    let sep = usize::from(!buf.is_empty());
    let avail = MAX_HISTORY_CMD_BYTES.saturating_sub(buf.len() + sep);
    if avail == 0 {
        return;
    }
    if sep == 1 {
        buf.push(' ');
    }
    let mut end = part.len().min(avail);
    while end > 0 && !part.is_char_boundary(end) {
        end -= 1;
    }
    buf.push_str(&part[..end]);
}

fn is_fish_yaml_mapping_key(trimmed: &str) -> bool {
    if trimmed.starts_with('#') {
        return true;
    }
    let Some((key, _)) = trimmed.split_once(':') else {
        return false;
    };
    !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(super) const MAX_HISTORY_ITEMS: usize = 10_000;

fn unescape_fish_history_cmd(raw: &str) -> Cow<'_, str> {
    if !raw.contains('\\') {
        return Cow::Borrowed(raw);
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push(' '),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

fn strip_zsh_extended_timestamp(line: &str) -> &str {
    let Some(rest) = line.strip_prefix(": ") else {
        return line;
    };
    let rest = rest.trim_start();
    let Some((header, cmd)) = rest.split_once(';') else {
        return line;
    };
    let Some((ts, elapsed)) = header.split_once(':') else {
        return line;
    };
    if !ts.is_empty()
        && ts.bytes().all(|b| b.is_ascii_digit())
        && !elapsed.is_empty()
        && elapsed.bytes().all(|b| b.is_ascii_digit())
    {
        cmd.trim()
    } else {
        line
    }
}

fn has_odd_trailing_escape(s: &str, escape_char: char) -> bool {
    let count = s.chars().rev().take_while(|&c| c == escape_char).count();
    count % 2 == 1
}

/// Parses recent command history lines (newest first, deduplicated case-insensitively)
/// for Bash, Zsh extended history, Fish YAML history, PowerShell PSReadLine history,
/// or Nushell plaintext `history.txt` (skipping SQLite binary history cleanly).
pub fn parse_shell_history_from_str(
    dialect: ShellDialect,
    raw: &str,
    max_items: usize,
) -> Vec<String> {
    if max_items == 0 {
        return Vec::new();
    }
    if dialect == ShellDialect::Nushell && raw.starts_with("SQLite format 3") {
        return Vec::new();
    }
    let max_items = max_items.min(MAX_HISTORY_ITEMS);
    const MAX_RAW_TAIL: usize = 2 * 1024 * 1024;
    let raw = if raw.len() > MAX_RAW_TAIL {
        let mut start = raw.len() - MAX_RAW_TAIL;
        while !raw.is_char_boundary(start) {
            start += 1;
        }
        match raw[start..].split_once('\n') {
            Some((_, rest)) => rest,
            None => &raw[start..],
        }
    } else {
        raw
    };

    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut extracted: Vec<(Cow<'_, str>, bool)> = Vec::new();
    let mut pending: Option<String> = None;

    for raw_line in raw.lines() {
        let no_eol = raw_line.trim_end_matches(['\r', '\n']);
        let trimmed_end = no_eol.trim_end();
        let trimmed = trimmed_end.trim_start();
        match dialect {
            ShellDialect::Nushell => {
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                if trimmed.contains("<newline>") {
                    extracted.push((Cow::Owned(trimmed.replace("<newline>", " ")), false));
                } else {
                    extracted.push((Cow::Borrowed(trimmed), false));
                }
            }
            ShellDialect::Fish => {
                if trimmed.is_empty() {
                    continue;
                }
                if let Some(cmd) = trimmed.strip_prefix("- cmd:") {
                    let t = cmd.trim();
                    if !t.is_empty() {
                        extracted.push((Cow::Borrowed(t), true));
                    }
                } else if !trimmed.starts_with("when:")
                    && !trimmed.starts_with("paths:")
                    && !trimmed.starts_with('-')
                    && !is_fish_yaml_mapping_key(trimmed)
                {
                    extracted.push((Cow::Borrowed(trimmed), false));
                }
            }
            ShellDialect::Posix | ShellDialect::PowerShell => {
                let escape_char = match dialect {
                    ShellDialect::Posix => '\\',
                    ShellDialect::PowerShell => '`',
                    ShellDialect::Fish | ShellDialect::Nushell => unreachable!(),
                };
                if let Some(mut buf) = pending.take() {
                    let starts_new_record = trimmed.starts_with('#')
                        || (dialect == ShellDialect::Posix
                            && strip_zsh_extended_timestamp(trimmed) != trimmed);
                    if starts_new_record {
                        if !buf.is_empty() {
                            extracted.push((Cow::Owned(buf), false));
                        }
                        if trimmed.starts_with('#') {
                            continue;
                        }
                        let cmd = strip_zsh_extended_timestamp(trimmed);
                        let raw_cmd = strip_zsh_extended_timestamp(no_eol.trim_start());
                        if !cmd.is_empty() {
                            if has_odd_trailing_escape(raw_cmd, escape_char)
                                && !is_unclosed_single_quote(raw_cmd)
                            {
                                let prefix =
                                    raw_cmd[..raw_cmd.len() - escape_char.len_utf8()].trim_end();
                                pending = Some(prefix.to_string());
                            } else {
                                extracted.push((Cow::Borrowed(cmd), false));
                            }
                        }
                        continue;
                    }
                    let raw_part = no_eol.trim_start();
                    if has_odd_trailing_escape(raw_part, escape_char)
                        && !(dialect == ShellDialect::Posix && is_unclosed_single_quote(raw_part))
                    {
                        let part = &raw_part[..raw_part.len() - escape_char.len_utf8()];
                        append_bounded_part(&mut buf, part.trim_end());
                        pending = Some(buf);
                    } else {
                        append_bounded_part(&mut buf, trimmed);
                        if !buf.is_empty() {
                            extracted.push((Cow::Owned(buf), false));
                        }
                    }
                    continue;
                }

                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                let raw_no_start = no_eol.trim_start();
                let (cmd, raw_cmd) = if dialect == ShellDialect::Posix {
                    (
                        strip_zsh_extended_timestamp(trimmed),
                        strip_zsh_extended_timestamp(raw_no_start),
                    )
                } else {
                    (trimmed, raw_no_start)
                };
                if cmd.is_empty() {
                    continue;
                }
                if has_odd_trailing_escape(raw_cmd, escape_char)
                    && !(dialect == ShellDialect::Posix && is_unclosed_single_quote(raw_cmd))
                {
                    let prefix = raw_cmd[..raw_cmd.len() - escape_char.len_utf8()].trim_end();
                    pending = Some(prefix.to_string());
                } else {
                    extracted.push((Cow::Borrowed(cmd), false));
                }
            }
        }
    }

    if let Some(leftover) = pending.filter(|s| !s.is_empty()) {
        extracted.push((Cow::Owned(leftover), false));
    }

    let cap = max_items.min(256);
    let mut seen = HashSet::with_capacity(cap);
    let mut out = Vec::with_capacity(cap);
    for (raw_cmd, needs_fish_unescape) in extracted.into_iter().rev() {
        let unescaped = if needs_fish_unescape {
            unescape_fish_history_cmd(&raw_cmd)
        } else {
            raw_cmd
        };
        let stripped = strip_help_text_escapes(unescaped.trim());
        let cleaned = sanitize_single_line(stripped.as_ref());
        if cleaned.is_empty() || cleaned.len() > MAX_HISTORY_CMD_BYTES {
            continue;
        }
        let dedup_key = if dialect.is_powershell() {
            cleaned.to_ascii_lowercase()
        } else {
            cleaned.to_string()
        };
        if seen.insert(dedup_key) {
            out.push(cleaned.into_owned());
            if out.len() >= max_items {
                break;
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub(super) fn detect_shell_history_with_source_from(
    dialect: ShellDialect,
    limit: usize,
    is_windows: bool,
    is_macos: bool,
    histfile: Option<&str>,
    shell: Option<&str>,
    appdata: Option<&std::path::Path>,
    xdg_data_home: Option<&std::path::Path>,
    xdg_config_home: Option<&std::path::Path>,
    home: Option<&std::path::Path>,
) -> (Option<PathBuf>, Vec<String>) {
    const MAX_HIST_BYTES: u64 = 262_144;
    if limit == 0 {
        return (None, Vec::new());
    }

    let mut candidates = Vec::new();

    match dialect {
        ShellDialect::PowerShell => {
            if is_windows {
                if let Some(appdata) = appdata {
                    candidates.push(
                        appdata
                            .join("Microsoft")
                            .join("Windows")
                            .join("PowerShell")
                            .join("PSReadLine")
                            .join("ConsoleHost_history.txt"),
                    );
                }
            } else if let Some(home) = home {
                candidates.push(
                    home.join(".local")
                        .join("share")
                        .join("powershell")
                        .join("PSReadLine")
                        .join("ConsoleHost_history.txt"),
                );
            }
        }
        ShellDialect::Fish => {
            if let Some(xdg) = xdg_data_home {
                candidates.push(xdg.join("fish").join("fish_history"));
            }
            if let Some(home) = home {
                candidates.push(
                    home.join(".local")
                        .join("share")
                        .join("fish")
                        .join("fish_history"),
                );
            }
        }
        ShellDialect::Nushell => {
            if let Some(xdg) = xdg_config_home {
                candidates.push(xdg.join("nushell").join("history.txt"));
            }
            if is_windows {
                if let Some(appdata) = appdata {
                    candidates.push(appdata.join("nushell").join("history.txt"));
                }
            }
            if let Some(home) = home {
                candidates.push(home.join(".config").join("nushell").join("history.txt"));
                if is_macos {
                    candidates.push(
                        home.join("Library")
                            .join("Application Support")
                            .join("nushell")
                            .join("history.txt"),
                    );
                }
            }
        }
        ShellDialect::Posix => {
            if let Some(histfile) = histfile {
                let trimmed = histfile.trim();
                let p = PathBuf::from(trimmed);
                if !trimmed.is_empty() && !trimmed.contains('\0') && p.is_absolute() {
                    candidates.push(p);
                }
            }
            let zdotdir = non_empty_abs_env_path("ZDOTDIR");
            if let Some(home) = home {
                let prefers_zsh = shell
                    .map(|s| {
                        let t = s.trim();
                        t.ends_with("/zsh") || t == "zsh"
                    })
                    .unwrap_or(false);
                if prefers_zsh {
                    if let Some(ref zdot) = zdotdir {
                        candidates.push(zdot.join(".zsh_history"));
                    }
                    candidates.push(home.join(".zsh_history"));
                    candidates.push(home.join(".bash_history"));
                } else {
                    candidates.push(home.join(".bash_history"));
                    if let Some(ref zdot) = zdotdir {
                        candidates.push(zdot.join(".zsh_history"));
                    }
                    candidates.push(home.join(".zsh_history"));
                }
            } else if let Some(ref zdot) = zdotdir {
                candidates.push(zdot.join(".zsh_history"));
            }
        }
    }

    let mut first_readable: Option<PathBuf> = None;
    for path in candidates {
        if dialect == ShellDialect::Nushell && is_sqlite_file(&path) {
            continue;
        }
        let unmetafy_zsh = dialect == ShellDialect::Posix
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains("zsh"));
        if let Some(raw) = read_tail_history_string(&path, MAX_HIST_BYTES, unmetafy_zsh) {
            if first_readable.is_none() {
                first_readable = Some(path.clone());
            }
            let parsed = parse_shell_history_from_str(dialect, &raw, limit);
            if !parsed.is_empty() {
                return (Some(path), parsed);
            }
        }
    }

    (first_readable, Vec::new())
}

/// Reads the tail of the active shell's history file for `dialect` and returns up to `limit`
/// deduplicated recent commands (newest first).
pub(super) fn detect_shell_history(dialect: ShellDialect, limit: usize) -> Vec<String> {
    let histfile = env::var("HISTFILE").ok();
    let shell = env::var("SHELL").ok();
    detect_shell_history_with_source_from(
        dialect,
        limit,
        cfg!(windows),
        cfg!(target_os = "macos"),
        histfile.as_deref(),
        shell.as_deref(),
        non_empty_abs_env_path("APPDATA").as_deref(),
        non_empty_abs_env_path("XDG_DATA_HOME").as_deref(),
        non_empty_abs_env_path("XDG_CONFIG_HOME").as_deref(),
        home_dir().as_deref(),
    )
    .1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_shell_history_across_zsh_bash_and_fish() {
        let zsh_raw = "\
: 1700000001:0;git status
: 1700000002:0;cargo test --locked
: 1700000003:0;git status
: 1700000004:0;rg --files src/
";
        assert_eq!(
            parse_shell_history_from_str(ShellDialect::Posix, zsh_raw, 10),
            vec!["rg --files src/", "git status", "cargo test --locked"]
        );

        let bash_raw = "\
#1700000001
ls -la
#1700000002
docker compose up -d
";
        assert_eq!(
            parse_shell_history_from_str(ShellDialect::Posix, bash_raw, 1),
            vec!["docker compose up -d"]
        );

        let fish_raw = "\
- cmd: git checkout main
  when: 1700000001
- cmd: echo a\\nb
  when: 1700000002
  paths:
    - src/main.rs
";
        assert_eq!(
            parse_shell_history_from_str(ShellDialect::Fish, fish_raw, 10),
            vec!["echo a b", "git checkout main"]
        );
    }

    #[test]
    fn test_parse_shell_history_handles_bom_continuations_unescaping_and_timestamps() {
        let fish_raw = "\u{feff}- cmd: echo C:\\\\new\\\\dir\\nnext\n  when: 1700000001\n";
        assert_eq!(
            parse_shell_history_from_str(ShellDialect::Fish, fish_raw, 10),
            vec!["echo C:\\new\\dir next"]
        );

        let posix_raw =
            "\u{feff}: 1700000001:0;git commit \\\n  -m \"fix\"\n: check; echo ok\necho foo\\\\\n";
        assert_eq!(
            parse_shell_history_from_str(ShellDialect::Posix, posix_raw, 10),
            vec!["echo foo\\\\", ": check; echo ok", "git commit -m \"fix\"",]
        );

        let ps_raw = "Get-ChildItem `\n  -Path src\n";
        assert_eq!(
            parse_shell_history_from_str(ShellDialect::PowerShell, ps_raw, 10),
            vec!["Get-ChildItem -Path src"]
        );
    }

    #[test]
    fn test_parse_shell_history_nushell_plaintext_multiline_and_sqlite_header() {
        let nu_raw = "\u{feff}\
# comment
git status
ls | where size > 1kb
echo a<newline>echo b
git status
";
        assert_eq!(
            parse_shell_history_from_str(ShellDialect::Nushell, nu_raw, 10),
            vec!["git status", "echo a echo b", "ls | where size > 1kb"]
        );

        let sqlite_header = "SQLite format 3\0binary payload\ngit status\n";
        assert!(
            parse_shell_history_from_str(ShellDialect::Nushell, sqlite_header, 10).is_empty(),
            "Nushell SQLite binary history must be skipped cleanly without garbage"
        );
    }

    #[test]
    fn test_histfile_env_only_applies_to_posix_dialect() {
        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "zpane_histfile_scope_{}_{uniq}",
            std::process::id()
        ));
        let home = root.join("home");
        let xdg_data = root.join("xdg_data");
        let xdg_config = root.join("xdg_config");
        let fish_dir = xdg_data.join("fish");
        let nu_dir = xdg_config.join("nushell");
        let ps_dir = home
            .join(".local")
            .join("share")
            .join("powershell")
            .join("PSReadLine");
        for dir in [&home, &fish_dir, &nu_dir, &ps_dir] {
            std::fs::create_dir_all(dir).unwrap();
        }

        let zsh_hist = home.join(".zsh_history");
        std::fs::write(&zsh_hist, ": 1700000001:0;zsh-only-cmd\n").unwrap();
        std::fs::write(
            fish_dir.join("fish_history"),
            "- cmd: fish-native-cmd\n  when: 1700000001\n",
        )
        .unwrap();
        std::fs::write(nu_dir.join("history.txt"), "nu-native-cmd\n").unwrap();
        std::fs::write(ps_dir.join("ConsoleHost_history.txt"), "Get-Process\n").unwrap();
        let histfile_str = zsh_hist.to_string_lossy().into_owned();

        // POSIX honors HISTFILE
        let (posix_src, posix_cmds) = detect_shell_history_with_source_from(
            ShellDialect::Posix,
            10,
            false,
            false,
            Some(&histfile_str),
            Some("/bin/bash"),
            None,
            Some(&xdg_data),
            Some(&xdg_config),
            Some(&home),
        );
        assert_eq!(posix_src.as_deref(), Some(zsh_hist.as_path()));
        assert_eq!(posix_cmds, vec!["zsh-only-cmd"]);

        // Fish, Nushell, and PowerShell ignore inherited POSIX HISTFILE and read native history
        let (_, fish_cmds) = detect_shell_history_with_source_from(
            ShellDialect::Fish,
            10,
            false,
            false,
            Some(&histfile_str),
            Some("/bin/zsh"),
            None,
            Some(&xdg_data),
            Some(&xdg_config),
            Some(&home),
        );
        assert_eq!(fish_cmds, vec!["fish-native-cmd"]);

        let (_, nu_cmds) = detect_shell_history_with_source_from(
            ShellDialect::Nushell,
            10,
            false,
            false,
            Some(&histfile_str),
            Some("/bin/zsh"),
            None,
            Some(&xdg_data),
            Some(&xdg_config),
            Some(&home),
        );
        assert_eq!(nu_cmds, vec!["nu-native-cmd"]);

        let (_, ps_cmds) = detect_shell_history_with_source_from(
            ShellDialect::PowerShell,
            10,
            false,
            false,
            Some(&histfile_str),
            Some("/bin/zsh"),
            None,
            Some(&xdg_data),
            Some(&xdg_config),
            Some(&home),
        );
        assert_eq!(ps_cmds, vec!["Get-Process"]);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_zsh_metafy_continuations_fish_keys_case_dedup_and_large_sqlite_skip() {
        // 1. Zsh metafication: 0x83 followed by (byte ^ 0x20) restores UTF-8 bytes.
        let orig = "echo café 🚀".as_bytes();
        let mut metafied = Vec::new();
        for &b in orig {
            if (0x83..=0xa2).contains(&b) {
                metafied.push(0x83);
                metafied.push(b ^ 0x20);
            } else {
                metafied.push(b);
            }
        }
        assert_eq!(unmetafy_zsh_bytes(&metafied), orig);

        // 2. PowerShell backtick followed by trailing space is NOT a continuation
        let ps = "Write-Host ok `   \nGet-Process\n";
        assert_eq!(
            parse_shell_history_from_str(ShellDialect::PowerShell, ps, 10),
            vec!["Get-Process", "Write-Host ok `"]
        );

        // 3. Timestamp flushes pending continuation instead of gluing
        let bash = "echo foo\\\n#1700000002\nls\n";
        assert_eq!(
            parse_shell_history_from_str(ShellDialect::Posix, bash, 10),
            vec!["ls", "echo foo"]
        );

        // 4. Case-sensitive dedup on POSIX
        let cs = "echo FOO\necho foo\n";
        assert_eq!(
            parse_shell_history_from_str(ShellDialect::Posix, cs, 10),
            vec!["echo foo", "echo FOO"]
        );

        // 5. Unknown Fish YAML mapping keys & comments ignored
        let fish = "- cmd: git status\n  id: 42\n  # comment\n  dir: /tmp\n";
        assert_eq!(
            parse_shell_history_from_str(ShellDialect::Fish, fish, 10),
            vec!["git status"]
        );

        // 6. Oversized SQLite file named history.txt skipped via header check
        let root = env::temp_dir().join(format!("zpane_hist_sqlite_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let nu_dir = root.join("nushell");
        fs::create_dir_all(&nu_dir).unwrap();
        let mut sqlite = b"SQLite format 3\0".to_vec();
        sqlite.resize(300_000, b'x');
        fs::write(nu_dir.join("history.txt"), &sqlite).unwrap();
        let (_, nu_cmds) = detect_shell_history_with_source_from(
            ShellDialect::Nushell,
            10,
            false,
            false,
            None,
            None,
            None,
            None,
            Some(&root),
            None,
        );
        assert!(nu_cmds.is_empty());
        let _ = fs::remove_dir_all(&root);
    }
}
