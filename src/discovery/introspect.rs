use super::catalog::{
    cache_dir, collect_path_dirs_with_prefix, hide_window, load_catalog, read_bounded_bytes,
    write_secure_file, ShellDialect, PRIORITY_CLI_TOOLS,
};
use super::config::{
    load_user_config, UserConfig, MAX_INTROSPECT_TIMEOUT_MS, MIN_INTROSPECT_TIMEOUT_MS,
};
use super::help_parser::parse_cli_help;
use super::powershell::{
    apply_ps_help_to_entry, collect_ps_help_roots, is_safe_ps_help_cmd_name,
    lookup_ps_maml_help_in_dirs, lookup_ps_maml_help_in_dirs_cached, parse_get_help_json,
    ps_metadata_path, resolve_powershell_executable, sync_powershell_metadata, PsCmdHelp,
};
use super::project_tasks::{merge_task_entries_front, project_task_entries_for_chain};
use crate::model::{Entry, EntryKind, RuntimeContext};
use crate::sanitize::{
    contains_ignore_ascii_case, is_unsafe_display_char, sanitize_multiline_desc,
    sanitize_single_line, strip_help_text_escapes,
};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

#[derive(Debug, Clone)]
enum BgRequest {
    Chain {
        cache_key: String,
        cmd_chain: Vec<String>,
        generation: u64,
        probe_exe: bool,
    },
}

#[derive(Debug, Clone)]
enum BgResponse {
    Chain {
        cache_key: String,
        entries: Vec<Entry>,
        resolved_exe: Option<PathBuf>,
        exe_fingerprint: Option<(u64, u64)>,
        timed_out: bool,
        generation: u64,
    },
}

#[derive(Debug, Clone)]
enum PsHelpRequest {
    Lookup {
        cmd_key: String,
        cmd_name: String,
        help_file: Option<String>,
        allow_subprocess: bool,
        skip_maml: bool,
        generation: u64,
    },
    ClearParsedCache,
}

#[derive(Debug, Clone)]
struct PsHelpResponse {
    cmd_key: String,
    help: Option<PsCmdHelp>,
    extra_entries: Vec<(String, PsCmdHelp)>,
    tried_subprocess: bool,
    allow_subprocess: bool,
    generation: u64,
}

#[derive(Debug, Clone)]
enum PsHelpCacheEntry {
    Found(PsCmdHelp),
    MamlMiss,
    NotFound,
}

/// Result of querying lazy PowerShell help documentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PsHelpLookup {
    /// Documentation is cached and ready to apply.
    Found(PsCmdHelp),
    /// Lookup completed at the requested tier with no documentation found.
    NotFound,
    /// Background lookup is queued or in flight.
    Pending,
}

/// Asynchronous updates surfaced by [`Introspect::poll_updates`].
#[derive(Debug, Default, Clone)]
pub struct PollResult {
    /// `true` when one or more command-chain introspection queries finished.
    pub introspected: bool,
    /// `Some(entries)` when a background catalog metadata refresh (e.g. first-run PowerShell sync) finished.
    pub catalog_reloaded: Option<Vec<Entry>>,
    /// `true` when one or more lazy PowerShell MAML/help lookups returned new documentation.
    pub ps_help_updated: bool,
}

impl PollResult {
    /// Returns `true` when any background work produced new UI state.
    pub fn any(&self) -> bool {
        self.introspected || self.catalog_reloaded.is_some() || self.ps_help_updated
    }
}

/// Seam for CLI subcommand/flag introspection and background catalog refreshes used by [`MillerSession`].
pub trait Introspect {
    fn query(&mut self, chain: &[&str]) -> Vec<Entry>;
    fn poll_updates(&mut self) -> PollResult;
    fn flush(&mut self) -> bool;
    fn invalidate_command(&mut self, _exe: &str) {}
    /// Lazily queries PowerShell help documentation for `cmd` (with optional MAML `help_file`).
    /// When `allow_subprocess` is `false`, only fast local MAML files are checked; when `true`,
    /// a PowerShell `Get-Help` subprocess fallback may be used on a dedicated worker thread.
    fn query_ps_help(
        &mut self,
        _cmd: &str,
        _help_file: Option<&str>,
        _allow_subprocess: bool,
    ) -> PsHelpLookup {
        PsHelpLookup::NotFound
    }
    /// Drains lowercase command keys whose background PowerShell help lookup resolved to a miss
    /// without triggering a UI redraw.
    fn take_ps_help_misses(&mut self) -> Vec<String> {
        Vec::new()
    }
    /// Clears cached PowerShell help entries (including negative hits) so subsequent lookups retry.
    fn clear_ps_help_cache(&mut self) {}
}

const CLI_CACHE_SCHEMA_VERSION: u32 = 3;
pub(super) const MAX_CLI_CACHE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_CMD_OUTPUT_BYTES: usize = 512 * 1024;
const MAX_MAN_OUTPUT_BYTES: usize = 256 * 1024;
const MAX_MAN_LINES: usize = 4_096;
const MAX_MAN_ENTRIES: usize = 512;
const MAX_CARAPACE_ENTRIES: usize = 1_024;
const MAX_CHAIN_DEPTH: usize = 8;
const MAX_INSPECT_INPUT_BYTES: usize = 4_096;

const MAX_CLI_CACHE_ENTRIES: usize = 2048;
const MAX_WORKER_STACK_SIZE: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedChainRecord {
    #[serde(default)]
    schema_version: u32,
    #[serde(default)]
    dialect: Option<String>,
    #[serde(default)]
    resolved_exe: Option<PathBuf>,
    #[serde(default)]
    exe_fingerprint: Option<(u64, u64)>,
    #[serde(default)]
    modified_nanos: Option<u32>,
    entries: Vec<Entry>,
}

#[derive(Serialize)]
struct CachedChainRecordRef<'a> {
    schema_version: u32,
    dialect: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    resolved_exe: Option<&'a Path>,
    exe_fingerprint: Option<(u64, u64)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    modified_nanos: Option<u32>,
    entries: &'a [Entry],
}

#[derive(Debug, Clone)]
struct CachedChainEntry {
    resolved_exe: Option<PathBuf>,
    exe_fingerprint: Option<(u64, u64)>,
    modified_nanos: Option<u32>,
    entries: Vec<Entry>,
    verified: bool,
}

/// `(mtime_secs, byte_len)` metadata fingerprint of an executable binary.
type ExeFingerprint = (u64, u64);
/// Resolved executable path paired with its `(mtime_secs, byte_len)` fingerprint.
type ProbedExe = (PathBuf, ExeFingerprint);

/// Boundary adapter for probing a root executable's resolved path and `(mtime, len)` fingerprint.
type ExeProbe = dyn Fn(&str, Option<&Path>) -> Option<ProbedExe> + Send + Sync;

#[cfg(test)]
type OptionCommandRunner = dyn Fn(&str, &[&str]) -> Option<String> + Send + Sync;

fn dialect_cache_tag(dialect: ShellDialect) -> &'static str {
    match dialect {
        ShellDialect::PowerShell => "pwsh",
        ShellDialect::Posix => "posix",
        ShellDialect::Fish => "fish",
        ShellDialect::Nushell => "nu",
    }
}

fn has_shell_metachar_or_control(s: &str) -> bool {
    s.chars().any(|c| {
        is_unsafe_display_char(c)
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
            )
    })
}

fn is_safe_exe_token(exe: &str) -> bool {
    let trimmed = exe.trim();
    if trimmed.is_empty() || trimmed.len() > 260 || trimmed.starts_with('-') {
        return false;
    }
    if has_shell_metachar_or_control(trimmed) || trimmed.contains("..") {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("\\\\?\\")
        || lower.starts_with("\\??\\")
        || lower.starts_with("//")
        || lower.starts_with("\\\\")
    {
        return false;
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return !path.components().any(|c| {
            matches!(c, Component::ParentDir)
                || matches!(c, Component::Prefix(p) if matches!(
                    p.kind(),
                    std::path::Prefix::UNC(..)
                        | std::path::Prefix::Verbatim(..)
                        | std::path::Prefix::VerbatimUNC(..)
                        | std::path::Prefix::VerbatimDisk(..)
                        | std::path::Prefix::DeviceNS(..)
                ))
        });
    }
    if trimmed.starts_with('.')
        || trimmed
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, ':' | '/' | '\\'))
    {
        return false;
    }
    let mut comps = path.components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

fn is_safe_catalog_command_token(tok: &str) -> bool {
    let trimmed = tok.trim();
    let is_windows_drive_prefix = trimmed.as_bytes().get(1) == Some(&b':')
        && trimmed
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic);
    !trimmed.is_empty()
        && trimmed.len() <= 260
        && !is_windows_drive_prefix
        && !trimmed.starts_with(['-', '.', '/', '\\'])
        && !trimmed.contains("..")
        && !trimmed
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '/' | '\\'))
        && !has_shell_metachar_or_control(trimmed)
}

fn is_safe_sub_arg(arg: &str) -> bool {
    let trimmed = arg.trim();
    !(trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed.starts_with(['-', '/', '\\', '.'])
        || trimmed.contains("..")
        || trimmed.chars().any(|c| c.is_whitespace() || c == '=')
        || has_shell_metachar_or_control(trimmed))
}

fn normalize_and_validate_chain<'a>(
    chain: &[&'a str],
    out: &mut [&'a str; MAX_CHAIN_DEPTH],
) -> Option<usize> {
    let mut len = 0usize;
    for raw in chain {
        let s = raw.trim();
        if s.is_empty() {
            continue;
        }
        if len >= MAX_CHAIN_DEPTH {
            return None;
        }
        let valid = if len == 0 {
            is_safe_exe_token(s)
        } else {
            is_safe_sub_arg(s)
        };
        if !valid {
            return None;
        }
        out[len] = s;
        len += 1;
    }
    if len == 0 {
        None
    } else {
        Some(len)
    }
}

fn validate_cache_key(key: &str) -> bool {
    if key.is_empty() || key.len() > 512 {
        return false;
    }
    let mut parts = key.split("::");
    let Some(root) = parts.next() else {
        return false;
    };
    if !is_safe_exe_token(root) {
        return false;
    }
    for (count, part) in (1usize..).zip(parts) {
        if count >= MAX_CHAIN_DEPTH || !is_safe_sub_arg(part) {
            return false;
        }
    }
    true
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

fn resolve_executable_in_dirs(trimmed: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    if !is_safe_exe_token(trimmed) {
        return None;
    }
    let direct_path = Path::new(trimmed);
    let has_ext = direct_path.extension().is_some();
    if direct_path.is_absolute() {
        if is_executable_file(direct_path) {
            return Some(direct_path.to_path_buf());
        }
        if cfg!(windows) && !has_ext {
            for ext in ["exe", "cmd", "bat"] {
                let candidate = PathBuf::from(format!("{trimmed}.{ext}"));
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
        return None;
    }

    for dir in dirs {
        let direct = dir.join(trimmed);
        if is_executable_file(&direct) {
            return Some(direct);
        }
        if cfg!(windows) && !has_ext {
            for ext in ["exe", "cmd", "bat"] {
                let candidate = dir.join(format!("{trimmed}.{ext}"));
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn is_safe_resolved_exe_path(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let Some(s) = path.to_str() else {
        return false;
    };
    if s.is_empty() || s.len() > 1024 || s.chars().any(is_unsafe_display_char) {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("\\\\?\\")
        || lower.starts_with("\\??\\")
        || lower.starts_with("//")
        || lower.starts_with("\\\\")
    {
        return false;
    }
    !path.components().any(|c| {
        matches!(c, Component::ParentDir)
            || matches!(c, Component::Prefix(p) if matches!(
                p.kind(),
                std::path::Prefix::UNC(..)
                    | std::path::Prefix::Verbatim(..)
                    | std::path::Prefix::VerbatimUNC(..)
                    | std::path::Prefix::VerbatimDisk(..)
                    | std::path::Prefix::DeviceNS(..)
            ))
    })
}

fn collect_session_path_dirs() -> Arc<[PathBuf]> {
    Arc::from(collect_path_dirs_with_prefix(
        std::env::var_os("PATH").as_deref(),
        std::env::var_os("PREFIX").as_deref(),
    ))
}

pub(super) fn find_executable_in_path(exe: &str) -> Option<PathBuf> {
    let trimmed = exe.trim();
    let dirs = collect_session_path_dirs();
    resolve_executable_in_dirs(trimmed, &dirs)
}

fn fingerprint_executable_with_nanos(path: &Path) -> Option<((u64, u64), u32)> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if (meta.permissions().mode() & 0o111) == 0 {
            return None;
        }
    }
    let dur = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some(((dur.as_secs(), meta.len()), dur.subsec_nanos()))
}

fn default_exe_probe(path_dirs: Arc<[PathBuf]>) -> Arc<ExeProbe> {
    Arc::new(move |exe: &str, cached_resolved: Option<&Path>| {
        // Resolve PATH first so higher-precedence shims/virtualenvs override stale cached paths.
        if let Some(resolved) = resolve_executable_in_dirs(exe, &path_dirs) {
            if let Some((fp, _)) = fingerprint_executable_with_nanos(&resolved) {
                return Some((resolved, fp));
            }
        }
        let resolved = cached_resolved.filter(|p| is_safe_resolved_exe_path(p))?;
        let (fp, _) = fingerprint_executable_with_nanos(resolved)?;
        Some((resolved.to_path_buf(), fp))
    })
}

#[cfg(test)]
fn noop_exe_probe() -> Arc<ExeProbe> {
    Arc::new(|_, _| None)
}

pub(super) fn cli_cache_path_in(dir: &Path, dialect: ShellDialect) -> PathBuf {
    dir.join(format!("cli_cache_{}.json", dialect_cache_tag(dialect)))
}

fn cli_cache_path_for(dialect: ShellDialect) -> PathBuf {
    cli_cache_path_in(&cache_dir(), dialect)
}

/// Counts valid schema-v3 entries matching `dialect` from serialized CLI cache bytes.
/// Returns `Err(())` when the bytes are not valid JSON cache records.
pub(super) fn count_cli_cache_entries_from_bytes(
    bytes: &[u8],
    dialect: ShellDialect,
) -> Result<usize, ()> {
    let records =
        serde_json::from_slice::<HashMap<String, CachedChainRecord>>(bytes).map_err(|_| ())?;
    let expected_tag = dialect_cache_tag(dialect);
    let count = records
        .iter()
        .filter(|(key, rec)| {
            rec.schema_version == CLI_CACHE_SCHEMA_VERSION
                && validate_cache_key(key)
                && rec
                    .dialect
                    .as_deref()
                    .is_none_or(|saved| saved == expected_tag)
        })
        .count();
    Ok(count)
}

fn legacy_cli_cache_path() -> PathBuf {
    cache_dir().join("cli_cache.json")
}

/// Removes persisted CLI help (`cli_cache_*.json`, legacy `cli_cache.json`) and PowerShell metadata (`ps_metadata.json`) caches.
pub fn clear_disk_cache() -> anyhow::Result<usize> {
    let mut removed = 0usize;
    for path in [
        cli_cache_path_for(ShellDialect::PowerShell),
        cli_cache_path_for(ShellDialect::Posix),
        cli_cache_path_for(ShellDialect::Fish),
        cli_cache_path_for(ShellDialect::Nushell),
        legacy_cli_cache_path(),
        ps_metadata_path(),
    ] {
        if path.exists() {
            fs::remove_file(&path)?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// Loads persisted CLI introspection records from `path` without touching `PATH` or probing
/// any executable metadata on disk. Executable freshness is verified lazily on `query()`.
fn load_cli_disk_cache_from(
    path: &Path,
    dialect: ShellDialect,
) -> HashMap<String, CachedChainEntry> {
    let Some(bytes) = read_bounded_bytes(path, MAX_CLI_CACHE_BYTES) else {
        return HashMap::new();
    };
    let Ok(records) = serde_json::from_slice::<HashMap<String, CachedChainRecord>>(&bytes) else {
        return HashMap::new();
    };

    let expected_tag = dialect_cache_tag(dialect);
    let mut out = HashMap::with_capacity(records.len());
    for (key, rec) in records {
        if rec.schema_version != CLI_CACHE_SCHEMA_VERSION || !validate_cache_key(&key) {
            continue;
        }
        if let Some(saved_dialect) = rec.dialect.as_deref() {
            if saved_dialect != expected_tag {
                continue;
            }
        }
        let resolved_exe = rec.resolved_exe.filter(|p| is_safe_resolved_exe_path(p));
        out.insert(
            key,
            CachedChainEntry {
                resolved_exe,
                exe_fingerprint: rec.exe_fingerprint,
                modified_nanos: rec.modified_nanos,
                entries: rec.entries,
                verified: false,
            },
        );
    }
    out
}

/// Persists CLI introspection records to `path` using the already-captured executable path and
/// fingerprint on each entry, performing zero `PATH` canonicalizations or filesystem metadata probes.
fn save_cli_disk_cache_to(
    path: &Path,
    dialect: ShellDialect,
    cache: &HashMap<String, CachedChainEntry>,
) {
    let mut keys: Vec<&str> = cache.keys().map(String::as_str).collect();
    if keys.len() > MAX_CLI_CACHE_ENTRIES {
        // Keep the most recently modified entries (and deterministic tie-break by key).
        keys.sort_unstable_by(|a, b| {
            let ta = cache[*a].exe_fingerprint.map_or(0, |(s, _)| s);
            let tb = cache[*b].exe_fingerprint.map_or(0, |(s, _)| s);
            tb.cmp(&ta).then_with(|| a.cmp(b))
        });
        keys.truncate(MAX_CLI_CACHE_ENTRIES);
    }
    let mut records: HashMap<&str, CachedChainRecordRef<'_>> = HashMap::with_capacity(keys.len());
    let tag = dialect_cache_tag(dialect);
    for key in keys {
        let entry = &cache[key];
        records.insert(
            key,
            CachedChainRecordRef {
                schema_version: CLI_CACHE_SCHEMA_VERSION,
                dialect: tag,
                resolved_exe: entry.resolved_exe.as_deref(),
                exe_fingerprint: entry.exe_fingerprint,
                modified_nanos: entry.modified_nanos,
                entries: entry.entries.as_slice(),
            },
        );
    }
    if let Ok(json) = serde_json::to_vec(&records) {
        let _ = write_secure_file(path, &json);
    }
}

fn read_pipe_bounded<R: Read>(mut reader: R, max_bytes: usize) -> Vec<u8> {
    let mut buf = Vec::with_capacity(max_bytes.min(8192));
    let mut limited = reader.by_ref().take((max_bytes + 1) as u64);
    let _ = limited.read_to_end(&mut buf);
    if buf.len() > max_bytes {
        buf.truncate(max_bytes);
    }
    buf
}

/// Outcome of running a child introspection process with a timeout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandRunOutcome {
    /// Child completed before the timeout (output may be empty for help-less CLIs).
    Output(String),
    /// Child exceeded the configured introspection timeout and was terminated.
    TimedOut,
}

fn clamp_introspect_timeout_ms(timeout: Duration) -> u64 {
    timeout.as_millis().clamp(
        u128::from(MIN_INTROSPECT_TIMEOUT_MS),
        u128::from(MAX_INTROSPECT_TIMEOUT_MS),
    ) as u64
}

#[cfg(unix)]
extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

fn run_process_with_timeout(
    mut cmd: Command,
    timeout_ms: u64,
    capture_stderr: bool,
    max_bytes: usize,
) -> CommandRunOutcome {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(if capture_stderr {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    hide_window(&mut cmd);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(_) => return CommandRunOutcome::Output(String::new()),
    };

    let mut stdout_pipe = child.stdout.take();
    let out_handle = thread::spawn(move || {
        stdout_pipe
            .take()
            .map(|p| read_pipe_bounded(p, max_bytes))
            .unwrap_or_default()
    });
    let err_handle = capture_stderr.then(|| {
        let mut stderr_pipe = child.stderr.take();
        thread::spawn(move || {
            stderr_pipe
                .take()
                .map(|p| read_pipe_bounded(p, max_bytes))
                .unwrap_or_default()
        })
    });

    let start = Instant::now();
    let limit = Duration::from_millis(timeout_ms);
    let mut poll_ms = 1u64;
    let mut timed_out = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                let elapsed = start.elapsed();
                if elapsed >= limit {
                    timed_out = true;
                    #[cfg(unix)]
                    {
                        let pid = child.id();
                        if pid > 0 && pid <= i32::MAX as u32 {
                            // SAFETY: child was spawned with `process_group(0)`, so `-pid` targets
                            // only this child's isolated process group and never the caller's.
                            unsafe {
                                let _ = kill(-(pid as i32), 9);
                            }
                        }
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                let remaining = limit - elapsed;
                thread::sleep(Duration::from_millis(poll_ms).min(remaining));
                poll_ms = (poll_ms * 2).min(8);
            }
            Err(_) => break,
        }
    }

    if timed_out {
        // Do not join reader threads on timeout: a surviving grandchild process may still
        // hold inherited stdout/stderr pipe handles open, which would wedge this worker.
        return CommandRunOutcome::TimedOut;
    }
    let out_bytes = out_handle.join().unwrap_or_default();
    let mut combined = String::from_utf8_lossy(&out_bytes).into_owned();
    if let Some(handle) = err_handle {
        let err_bytes = handle.join().unwrap_or_default();
        if !err_bytes.is_empty() {
            if !combined.is_empty() {
                combined.push('\n');
            }
            combined.push_str(&String::from_utf8_lossy(&err_bytes));
        }
    }
    CommandRunOutcome::Output(combined)
}

fn run_command_with_timeout(exe_path: &Path, args: &[&str], timeout_ms: u64) -> CommandRunOutcome {
    let mut cmd = Command::new(exe_path);
    cmd.args(args)
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .env("NO_COLOR", "1");
    run_process_with_timeout(cmd, timeout_ms, true, MAX_CMD_OUTPUT_BYTES)
}

fn run_man_with_timeout(man_path: &Path, args: &[&str], timeout_ms: u64) -> CommandRunOutcome {
    let mut cmd = Command::new(man_path);
    cmd.args(args)
        .env("MANPAGER", "cat")
        .env("PAGER", "cat")
        .env("COLUMNS", "100")
        .env("MANWIDTH", "100")
        .env("NO_COLOR", "1")
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE");
    run_process_with_timeout(cmd, timeout_ms, false, MAX_MAN_OUTPUT_BYTES)
}

/// Adapter signature for running a CLI command (`exe`, `args`) and returning its bounded run outcome.
type CommandRunner = dyn Fn(&str, &[&str]) -> CommandRunOutcome + Send + Sync;

/// Adapter signature for running a lazy on-demand PowerShell `Get-Help` lookup for a validated cmdlet name.
type PsHelpRunner = dyn Fn(&str) -> Option<String> + Send + Sync;

fn default_ps_help_runner(timeout: Duration) -> Arc<PsHelpRunner> {
    let timeout_ms = clamp_introspect_timeout_ms(timeout);
    Arc::new(move |cmd_name: &str| {
        if !is_safe_ps_help_cmd_name(cmd_name) {
            return None;
        }
        let ps_exe = resolve_powershell_executable()?;
        let script = format!(
            "$ErrorActionPreference='SilentlyContinue';\
             try{{[Console]::OutputEncoding=[System.Text.UTF8Encoding]::new($false)}}catch{{}};\
             $h=Get-Help -Name '{cmd_name}' -ErrorAction SilentlyContinue;\
             if($h -is [array]){{$h=$h|Select-Object -First 1}};\
             if($h -and $h.Name){{\
                 $pl=@();\
                 if($h.Parameters -and $h.Parameters.Parameter){{\
                     $pl=@($h.Parameters.Parameter|ForEach-Object{{\
                         @{{name=$_.Name;desc=(($_.Description|ForEach-Object{{$_.Text}})-join \"`n\")}}\
                     }})\
                 }};\
                 @{{synopsis=[string]$h.Synopsis;description=(($h.Description|ForEach-Object{{$_.Text}})-join \"`n\");params=$pl}}|ConvertTo-Json -Depth 4 -Compress\
             }}"
        );
        match run_command_with_timeout(
            &ps_exe,
            &["-NoLogo", "-NoProfile", "-Command", &script],
            timeout_ms,
        ) {
            CommandRunOutcome::Output(out) if !out.trim().is_empty() => Some(out),
            _ => None,
        }
    })
}

fn default_command_runner(path_dirs: Arc<[PathBuf]>, timeout: Duration) -> Arc<CommandRunner> {
    let timeout_ms = clamp_introspect_timeout_ms(timeout);
    Arc::new(move |exe: &str, args: &[&str]| {
        if !is_safe_exe_token(exe) {
            return CommandRunOutcome::Output(String::new());
        }
        let Some(resolved) = resolve_executable_in_dirs(exe, &path_dirs) else {
            return CommandRunOutcome::Output(String::new());
        };
        if exe == "man" {
            run_man_with_timeout(&resolved, args, timeout_ms)
        } else {
            run_command_with_timeout(&resolved, args, timeout_ms)
        }
    })
}

#[cfg(test)]
fn wrap_option_runner<F>(runner: F) -> Arc<CommandRunner>
where
    F: Fn(&str, &[&str]) -> Option<String> + Send + Sync + 'static,
{
    Arc::new(move |exe: &str, args: &[&str]| {
        CommandRunOutcome::Output(runner(exe, args).unwrap_or_default())
    })
}

#[derive(Debug, Deserialize)]
struct CarapaceExport {
    #[serde(default)]
    values: Vec<CarapaceValue>,
}

#[derive(Debug, Deserialize)]
struct CarapaceValue {
    value: String,
    #[serde(default)]
    display: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    tag: String,
}

fn is_carapace_installed_in(path_dirs: &[PathBuf]) -> bool {
    resolve_executable_in_dirs("carapace", path_dirs).is_some()
}

fn parse_carapace_export(json_str: &str) -> Vec<Entry> {
    let trimmed = json_str.trim();
    if trimmed.len() > MAX_CMD_OUTPUT_BYTES {
        return Vec::new();
    }
    let Some(start) = trimmed.find('{') else {
        return Vec::new();
    };
    let Ok(export) = serde_json::from_str::<CarapaceExport>(&trimmed[start..]) else {
        return Vec::new();
    };

    let cap = export.values.len().min(MAX_CARAPACE_ENTRIES);
    let mut entries = Vec::with_capacity(cap);
    let mut seen = HashSet::with_capacity(cap);
    for item in export.values.into_iter().take(MAX_CARAPACE_ENTRIES) {
        let clean_text = sanitize_single_line(item.value.trim());
        let text_norm = clean_text.trim();
        if text_norm.is_empty() || !seen.insert(text_norm.to_ascii_lowercase()) {
            continue;
        }
        let text = text_norm.to_string();
        let tag = item.tag.as_str();
        let is_flag_like = text.starts_with('-') || contains_ignore_ascii_case(tag, "flag");
        let clean_display = sanitize_single_line(item.display.trim());
        let label = if clean_display.trim().is_empty() {
            text.clone()
        } else {
            clean_display.trim().to_string()
        };
        let kind = if is_flag_like {
            if text.ends_with('=') {
                EntryKind::Param
            } else {
                EntryKind::Flag
            }
        } else if contains_ignore_ascii_case(tag, "command")
            || contains_ignore_ascii_case(tag, "subcommand")
        {
            EntryKind::Subcmd
        } else if contains_ignore_ascii_case(tag, "directory")
            || contains_ignore_ascii_case(tag, "dir")
            || contains_ignore_ascii_case(tag, "file")
        {
            EntryKind::Path
        } else if tag.trim().is_empty()
            && text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            EntryKind::Subcmd
        } else {
            EntryKind::Arg
        };

        let clean_desc = sanitize_multiline_desc(item.description.trim());
        entries.push(Entry::new(text, label, kind, clean_desc.as_ref()));
    }
    entries
}

fn is_man_fallback_enabled_in(path_dirs: &[PathBuf]) -> bool {
    cfg!(unix) && resolve_executable_in_dirs("man", path_dirs).is_some()
}

fn is_safe_man_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg.len() <= 64
        && seg.as_bytes()[0].is_ascii_alphanumeric()
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && !seg.contains("..")
}

fn man_page_for_chain(clean_chain: &[&str]) -> Option<String> {
    let exe = *clean_chain.first()?;
    if exe_stem_eq(exe, "man") {
        return None;
    }
    let exe_base = Path::new(exe).file_stem()?.to_str()?;
    if !is_safe_man_segment(exe_base) {
        return None;
    }
    match clean_chain.len() {
        1 => Some(exe_base.to_string()),
        2 | 3 => {
            let mut page = exe_base.to_string();
            for &sub in &clean_chain[1..] {
                if !is_safe_man_segment(sub) {
                    return None;
                }
                page.push('-');
                page.push_str(sub);
            }
            Some(page)
        }
        _ => None,
    }
}

fn strip_man_overstrike_and_sanitize(raw: &str) -> String {
    let mut end = raw.len().min(MAX_MAN_OUTPUT_BYTES);
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    let bounded = &raw[..end];

    let mut plain = String::with_capacity(bounded.len());
    for ch in bounded.chars() {
        if ch == '\x08' {
            if plain.chars().last().is_some_and(|prev| prev != '\n') {
                plain.pop();
            }
        } else if ch == '\u{2212}' {
            // Normalize Unicode minus emitted by UTF-8 groff to ASCII hyphen-minus.
            plain.push('-');
        } else {
            plain.push(ch);
        }
    }

    strip_help_text_escapes(&plain).into_owned()
}

fn classify_man_section_header(line: &str) -> Option<bool> {
    if line.is_empty() || line.starts_with(char::is_whitespace) || line.starts_with('-') {
        return None;
    }
    let trimmed = line.trim();
    if trimmed.len() < 2 || trimmed.len() > 64 || trimmed.contains("  ") || trimmed.contains('\t') {
        return None;
    }
    let is_caps = trimmed
        .chars()
        .all(|c| !c.is_alphabetic() || c.is_uppercase());
    if !is_caps {
        return None;
    }
    let upper = trimmed.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "NAME"
            | "SYNOPSIS"
            | "USAGE"
            | "EXAMPLES"
            | "EXAMPLE"
            | "ENVIRONMENT"
            | "FILES"
            | "EXIT STATUS"
            | "RETURN VALUE"
            | "DIAGNOSTICS"
            | "ERRORS"
            | "BUGS"
            | "AUTHOR"
            | "AUTHORS"
            | "REPORTING BUGS"
            | "COPYRIGHT"
            | "SEE ALSO"
            | "HISTORY"
            | "NOTES"
            | "STANDARDS"
            | "CONFORMING TO"
            | "CAVEATS"
            | "SECURITY"
            | "COLOPHON"
    ) {
        return Some(false);
    }
    if matches!(upper.as_str(), "COMMANDS" | "SUBCOMMANDS") {
        return Some(true);
    }
    if matches!(
        upper.as_str(),
        "OPTIONS" | "DESCRIPTION" | "FLAGS" | "ARGUMENTS" | "SWITCHES" | "PARAMETERS"
    ) || upper.contains("OPTION")
        || upper.contains("FLAG")
    {
        return Some(true);
    }
    None
}

fn normalize_man_lowercase_header_metavar(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if !trimmed.starts_with('-') || trimmed.contains("  ") || trimmed.contains('\t') {
        return None;
    }
    let indent_len = line.len() - line.trim_start().len();
    if !(1..=10).contains(&indent_len) {
        return None;
    }
    let (flag, arg) = trimmed.split_once(' ')?;
    if arg.contains(' ')
        || arg.starts_with(['<', '[', '{', '-'])
        || arg.is_empty()
        || arg.len() > 32
        || !arg.as_bytes()[0].is_ascii_lowercase()
        || !arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return None;
    }
    let flag_valid = (flag.starts_with("--") && flag.len() >= 3)
        || (flag.len() == 2 && flag.as_bytes()[1].is_ascii_alphanumeric());
    flag_valid.then(|| format!("{}{flag} <{arg}>", &line[..indent_len]))
}

/// Bounded `man` page option extractor used as a last-resort fallback when `--help`, `-h`,
/// declarative specs, and `carapace` yield no entries.
fn parse_man_page_options(man_text: &str) -> Vec<Entry> {
    if man_text.trim().is_empty() {
        return Vec::new();
    }
    let clean = strip_man_overstrike_and_sanitize(man_text);
    let mut filtered = String::from("Options:\n");
    let mut in_option_section = false;
    let mut saw_option_section = false;

    for raw_line in clean.lines().take(MAX_MAN_LINES) {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            if in_option_section {
                filtered.push('\n');
            }
            continue;
        }
        // Skip column-0 page headers/footers like `LS(1)   User Commands   LS(1)`.
        if !raw_line.starts_with(char::is_whitespace)
            && (trimmed.contains("  ") || trimmed.contains('\t'))
        {
            continue;
        }
        if let Some(is_opts) = classify_man_section_header(raw_line) {
            in_option_section = is_opts;
            if is_opts {
                saw_option_section = true;
                let upper = trimmed.to_ascii_uppercase();
                if matches!(upper.as_str(), "COMMANDS" | "SUBCOMMANDS") {
                    filtered.push_str("\nCommands:\n");
                } else {
                    filtered.push_str("\nOptions:\n");
                }
            }
            continue;
        }
        if !in_option_section {
            continue;
        }
        if let Some(normalized) = normalize_man_lowercase_header_metavar(raw_line) {
            filtered.push_str(&normalized);
        } else {
            filtered.push_str(raw_line);
        }
        filtered.push('\n');
    }

    if !saw_option_section {
        return Vec::new();
    }

    let mut entries: Vec<Entry> = parse_cli_help(&filtered)
        .into_iter()
        .filter(|e| {
            matches!(
                e.kind,
                EntryKind::Flag | EntryKind::Param | EntryKind::Subcmd
            )
        })
        .take(MAX_MAN_ENTRIES)
        .collect();
    for entry in &mut entries {
        entry.desc = sanitize_single_line(&entry.desc).into_owned();
    }
    entries
}

fn exe_stem_eq(exe: &str, expected: &str) -> bool {
    Path::new(exe)
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case(expected))
}

#[derive(Debug, Clone)]
struct IntrospectOutcome {
    entries: Vec<Entry>,
    timed_out: bool,
}

#[cfg(test)]
fn introspect_cli_chain_with<F>(
    chain: &[&str],
    dialect: ShellDialect,
    carapace_enabled: bool,
    run_cmd: &F,
) -> Vec<Entry>
where
    F: Fn(&str, &[&str]) -> Option<String> + ?Sized,
{
    let adapter = |exe: &str, args: &[&str]| {
        CommandRunOutcome::Output(run_cmd(exe, args).unwrap_or_default())
    };
    introspect_cli_chain_with_fallbacks(chain, dialect, carapace_enabled, false, &adapter).entries
}

fn introspect_cli_chain_with_fallbacks<F>(
    chain: &[&str],
    dialect: ShellDialect,
    carapace_enabled: bool,
    man_enabled: bool,
    run_cmd: &F,
) -> IntrospectOutcome
where
    F: Fn(&str, &[&str]) -> CommandRunOutcome + ?Sized,
{
    let mut stack_chain = [""; MAX_CHAIN_DEPTH];
    let Some(chain_len) = normalize_and_validate_chain(chain, &mut stack_chain) else {
        return IntrospectOutcome {
            entries: Vec::new(),
            timed_out: false,
        };
    };
    let clean_chain = &stack_chain[..chain_len];
    let exe = clean_chain[0];
    let sub_args = &clean_chain[1..];

    // Note: For git, always prefer `-h` so git never spawns a web browser on Windows!
    let primary_flag = if exe_stem_eq(exe, "git") {
        "-h"
    } else {
        "--help"
    };

    let mut cmd_args = [""; MAX_CHAIN_DEPTH + 1];
    cmd_args[..sub_args.len()].copy_from_slice(sub_args);
    cmd_args[sub_args.len()] = primary_flag;
    let arg_len = sub_args.len() + 1;

    let mut any_timeout = false;
    let text = match run_cmd(exe, &cmd_args[..arg_len]) {
        CommandRunOutcome::Output(s) => s,
        CommandRunOutcome::TimedOut => {
            any_timeout = true;
            String::new()
        }
    };
    let mut entries = parse_cli_help(&text);

    if primary_flag != "-h" && (text.trim().len() < 25 || entries.is_empty()) {
        cmd_args[sub_args.len()] = "-h";
        match run_cmd(exe, &cmd_args[..arg_len]) {
            CommandRunOutcome::Output(fallback_text) if !fallback_text.trim().is_empty() => {
                let fallback_entries = parse_cli_help(&fallback_text);
                if !fallback_entries.is_empty() || entries.is_empty() {
                    entries = fallback_entries;
                }
            }
            CommandRunOutcome::Output(_) => {}
            CommandRunOutcome::TimedOut => {
                any_timeout = true;
            }
        }
    }

    // Secondary Introspection Bridge: query `carapace <exe> export <chain...> ""`
    // when primary help parsing yields nothing, or on subcommand chains when `--help`
    // returned only flags/params and no subcommands or dynamic value candidates.
    let needs_carapace = carapace_enabled
        && !exe_stem_eq(exe, "carapace")
        && (entries.is_empty()
            || (clean_chain.len() >= 2
                && !entries.iter().any(|e| {
                    matches!(
                        e.kind,
                        EntryKind::Subcmd
                            | EntryKind::Arg
                            | EntryKind::Enum
                            | EntryKind::Value
                            | EntryKind::Path
                    )
                })));
    if needs_carapace {
        let exe_name = Path::new(exe)
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(exe);
        let mut c_args = [""; MAX_CHAIN_DEPTH + 3];
        c_args[0] = exe_name;
        c_args[1] = "export";
        c_args[2] = exe_name;
        c_args[3..2 + clean_chain.len()].copy_from_slice(&clean_chain[1..]);
        let c_len = 2 + clean_chain.len() + 1; // trailing empty arg ""
        match run_cmd("carapace", &c_args[..c_len]) {
            CommandRunOutcome::Output(carapace_out) if !carapace_out.trim().is_empty() => {
                let carapace_entries = parse_carapace_export(&carapace_out);
                if entries.is_empty() {
                    entries = carapace_entries;
                } else if !carapace_entries.is_empty() {
                    let mut merged = Vec::with_capacity(entries.len() + carapace_entries.len());
                    let mut seen: HashSet<String> =
                        HashSet::with_capacity(entries.len() + carapace_entries.len());
                    let mut extra_flags = Vec::new();
                    for item in carapace_entries {
                        let key = item.text.to_ascii_lowercase();
                        if matches!(item.kind, EntryKind::Flag | EntryKind::Param) {
                            extra_flags.push(item);
                        } else if seen.insert(key) {
                            merged.push(item);
                        }
                    }
                    for item in entries {
                        let norm_key = item.text.trim_end_matches('=').to_ascii_lowercase();
                        if !seen.insert(norm_key) {
                            continue;
                        }
                        for alias in &item.aliases {
                            let lower = alias.trim_end_matches('=').to_ascii_lowercase();
                            if !lower.starts_with('-') {
                                seen.insert(format!("-{lower}"));
                            }
                            seen.insert(lower);
                        }
                        merged.push(item);
                    }
                    for item in extra_flags {
                        if seen.insert(item.text.trim_end_matches('=').to_ascii_lowercase()) {
                            merged.push(item);
                        }
                    }
                    entries = merged;
                }
            }
            CommandRunOutcome::Output(_) => {}
            CommandRunOutcome::TimedOut => {
                any_timeout = true;
            }
        }
    }

    // Tertiary Introspection Fallback (Unix / injected runner): bounded `man` option extractor
    // when `--help`, `-h`, and `carapace` all yielded no entries.
    if entries.is_empty() && man_enabled {
        if let Some(man_page) = man_page_for_chain(clean_chain) {
            match run_cmd("man", &[man_page.as_str()]) {
                CommandRunOutcome::Output(man_out) if !man_out.trim().is_empty() => {
                    entries = parse_man_page_options(&man_out);
                }
                CommandRunOutcome::Output(_) => {}
                CommandRunOutcome::TimedOut => {
                    any_timeout = true;
                }
            }
        }
    }

    let discovered_any = !entries.is_empty();

    // If this is a subcommand or leaf level, also append helpful shell variables
    if clean_chain.len() >= 2 {
        let vars = dialect.common_var_entries();
        let orig_len = entries.len();
        entries.reserve(vars.len());
        for cv in vars {
            if !entries[..orig_len].iter().any(|e| e.text == cv.text) {
                entries.push(cv);
            }
        }
    } else if entries.is_empty() {
        entries.push(
            Entry::new(
                "--help",
                "--help (-h)",
                EntryKind::Flag,
                format!("Display help for {exe}"),
            )
            .with_aliases(vec!["h".to_string()]),
        );
        entries.extend(dialect.common_var_entries());
    }

    IntrospectOutcome {
        entries,
        timed_out: any_timeout && !discovered_any,
    }
}

/// Deep CLI introspection and caching module owning the in-memory CLI cache map,
/// dirty tracking, disk persistence, canonical command-chain cache keys, background
/// worker thread/channels, first-run PowerShell metadata sync notification, and
/// priority tool cache warming.
pub struct CliIntrospector {
    cache: HashMap<String, CachedChainEntry>,
    transient_timeouts: HashMap<String, Vec<Entry>>,
    verified_roots: HashMap<String, Option<ProbedExe>>,
    pending_keys: HashSet<String>,
    invalidated_gen: HashMap<String, u64>,
    ps_help_cache: HashMap<String, PsHelpCacheEntry>,
    ps_help_pending: HashMap<String, bool>,
    ps_help_misses: Vec<String>,
    ps_help_generation: u64,
    has_ps_help_runner: bool,
    dirty: bool,
    dialect: ShellDialect,
    carapace_enabled: bool,
    man_enabled: bool,
    cache_path: Option<PathBuf>,
    project_dir: Option<PathBuf>,
    runner: Arc<CommandRunner>,
    exe_probe: Arc<ExeProbe>,
    req_tx: Option<Sender<BgRequest>>,
    res_rx: Option<Receiver<BgResponse>>,
    ps_req_tx: Option<Sender<PsHelpRequest>>,
    ps_res_rx: Option<Receiver<PsHelpResponse>>,
    catalog_rx: Option<Receiver<Vec<Entry>>>,
}

impl CliIntrospector {
    /// Creates a production `CliIntrospector` backed by a dialect-specific disk cache (`cli_cache_*.json`),
    /// reading the effective introspection timeout from `config.toml` (`UserConfig`) and scanning
    /// `PATH` directories at most once for the session.
    /// When running on PowerShell without cached `ps_metadata.json`, starts first-run metadata generation
    /// in the background so `poll_updates()` delivers the refreshed catalog live.
    pub fn new(dialect: ShellDialect, runtime_ctx: &RuntimeContext) -> Self {
        let timeout = load_user_config().effective_introspect_timeout();
        Self::with_timeout(dialect, runtime_ctx, timeout)
    }

    /// Creates a production `CliIntrospector` using an explicit bounded child-process introspection timeout
    /// (clamped safely to `MIN_INTROSPECT_TIMEOUT_MS..=MAX_INTROSPECT_TIMEOUT_MS`).
    pub fn with_timeout(
        dialect: ShellDialect,
        runtime_ctx: &RuntimeContext,
        timeout: Duration,
    ) -> Self {
        let path = cli_cache_path_for(dialect);
        let cache = load_cli_disk_cache_from(&path, dialect);
        let path_dirs = collect_session_path_dirs();
        let carapace_enabled = is_carapace_installed_in(&path_dirs);
        let man_enabled = is_man_fallback_enabled_in(&path_dirs);
        let runner = default_command_runner(Arc::clone(&path_dirs), timeout);
        let exe_probe = default_exe_probe(path_dirs);
        let project_dir = std::env::current_dir().ok();
        let catalog_rx = maybe_spawn_ps_sync(dialect, runtime_ctx.clone());
        let ps_help_roots = if dialect.is_powershell() {
            Arc::from(collect_ps_help_roots())
        } else {
            Arc::from(Vec::new())
        };
        let ps_help_runner = if dialect.is_powershell() {
            Some(default_ps_help_runner(timeout))
        } else {
            None
        };
        Self::build_with_all(
            dialect,
            cache,
            Some(path),
            project_dir,
            runner,
            exe_probe,
            true,
            carapace_enabled,
            man_enabled,
            catalog_rx,
            ps_help_roots,
            ps_help_runner,
        )
    }

    /// Creates a `CliIntrospector` tailored for synchronous batch cache warming (no worker threads).
    fn new_for_warm_with_timeout(dialect: ShellDialect, timeout: Duration) -> Self {
        let path = cli_cache_path_for(dialect);
        let cache = load_cli_disk_cache_from(&path, dialect);
        let path_dirs = collect_session_path_dirs();
        let carapace_enabled = is_carapace_installed_in(&path_dirs);
        let man_enabled = is_man_fallback_enabled_in(&path_dirs);
        let runner = default_command_runner(Arc::clone(&path_dirs), timeout);
        let exe_probe = default_exe_probe(path_dirs);
        Self::build_with_fallbacks(
            dialect,
            cache,
            Some(path),
            None,
            runner,
            exe_probe,
            false,
            carapace_enabled,
            man_enabled,
            None,
        )
    }

    /// Creates a `CliIntrospector` with an injected command-output adapter and optional disk cache path.
    #[cfg(test)]
    fn with_runner<F>(dialect: ShellDialect, cache_path: Option<PathBuf>, runner: F) -> Self
    where
        F: Fn(&str, &[&str]) -> Option<String> + Send + Sync + 'static,
    {
        Self::with_runner_and_fallbacks(dialect, cache_path, false, false, runner)
    }

    /// Creates a `CliIntrospector` with an injected `CommandRunOutcome` adapter so tests can
    /// deterministically simulate timeouts vs genuine empty `--help` output.
    #[cfg(test)]
    fn with_outcome_runner<F>(dialect: ShellDialect, cache_path: Option<PathBuf>, runner: F) -> Self
    where
        F: Fn(&str, &[&str]) -> CommandRunOutcome + Send + Sync + 'static,
    {
        let cache = cache_path
            .as_deref()
            .map(|p| load_cli_disk_cache_from(p, dialect))
            .unwrap_or_default();
        Self::build_with_fallbacks(
            dialect,
            cache,
            cache_path,
            None,
            Arc::new(runner),
            noop_exe_probe(),
            true,
            false,
            false,
            None,
        )
    }

    /// Creates a `CliIntrospector` with an injected command-output adapter and configurable Carapace fallback.
    #[cfg(test)]
    fn with_runner_and_carapace<F>(
        dialect: ShellDialect,
        cache_path: Option<PathBuf>,
        carapace_enabled: bool,
        runner: F,
    ) -> Self
    where
        F: Fn(&str, &[&str]) -> Option<String> + Send + Sync + 'static,
    {
        Self::with_runner_and_fallbacks(dialect, cache_path, carapace_enabled, false, runner)
    }

    /// Creates a `CliIntrospector` with an injected command-output adapter and configurable Carapace and `man` fallbacks.
    #[cfg(test)]
    fn with_runner_and_fallbacks<F>(
        dialect: ShellDialect,
        cache_path: Option<PathBuf>,
        carapace_enabled: bool,
        man_enabled: bool,
        runner: F,
    ) -> Self
    where
        F: Fn(&str, &[&str]) -> Option<String> + Send + Sync + 'static,
    {
        let cache = cache_path
            .as_deref()
            .map(|p| load_cli_disk_cache_from(p, dialect))
            .unwrap_or_default();
        Self::build_with_fallbacks(
            dialect,
            cache,
            cache_path,
            None,
            wrap_option_runner(runner),
            noop_exe_probe(),
            true,
            carapace_enabled,
            man_enabled,
            None,
        )
    }

    /// Creates a `CliIntrospector` with an injected command-output adapter and explicit project directory.
    #[cfg(test)]
    fn with_runner_and_project_dir<F>(
        dialect: ShellDialect,
        cache_path: Option<PathBuf>,
        project_dir: PathBuf,
        runner: F,
    ) -> Self
    where
        F: Fn(&str, &[&str]) -> Option<String> + Send + Sync + 'static,
    {
        let cache = cache_path
            .as_deref()
            .map(|p| load_cli_disk_cache_from(p, dialect))
            .unwrap_or_default();
        Self::build_with_fallbacks(
            dialect,
            cache,
            cache_path,
            Some(project_dir),
            wrap_option_runner(runner),
            noop_exe_probe(),
            true,
            false,
            false,
            None,
        )
    }

    /// Creates a `CliIntrospector` backed by real executable fingerprinting over `path_dirs`.
    #[cfg(test)]
    fn with_runner_and_path_dirs<F>(
        dialect: ShellDialect,
        cache_path: Option<PathBuf>,
        path_dirs: Vec<PathBuf>,
        runner: F,
    ) -> Self
    where
        F: Fn(&str, &[&str]) -> Option<String> + Send + Sync + 'static,
    {
        let cache = cache_path
            .as_deref()
            .map(|p| load_cli_disk_cache_from(p, dialect))
            .unwrap_or_default();
        Self::build_with_fallbacks(
            dialect,
            cache,
            cache_path,
            None,
            wrap_option_runner(runner),
            default_exe_probe(Arc::from(path_dirs)),
            true,
            false,
            false,
            None,
        )
    }

    /// Creates a `CliIntrospector` with an injected executable-probe boundary adapter and command runner.
    #[cfg(test)]
    fn with_runner_and_probe<P, F>(
        dialect: ShellDialect,
        cache_path: Option<PathBuf>,
        probe: P,
        runner: F,
    ) -> Self
    where
        P: Fn(&str, Option<&Path>) -> Option<(PathBuf, (u64, u64))> + Send + Sync + 'static,
        F: Fn(&str, &[&str]) -> Option<String> + Send + Sync + 'static,
    {
        let cache = cache_path
            .as_deref()
            .map(|p| load_cli_disk_cache_from(p, dialect))
            .unwrap_or_default();
        Self::build_with_fallbacks(
            dialect,
            cache,
            cache_path,
            None,
            wrap_option_runner(runner),
            Arc::new(probe),
            true,
            false,
            false,
            None,
        )
    }

    #[cfg(test)]
    fn build(
        dialect: ShellDialect,
        cache: HashMap<String, CachedChainEntry>,
        cache_path: Option<PathBuf>,
        runner: Arc<OptionCommandRunner>,
        spawn_worker: bool,
        catalog_rx: Option<Receiver<Vec<Entry>>>,
    ) -> Self {
        let wrapped: Arc<CommandRunner> = Arc::new(move |exe: &str, args: &[&str]| {
            CommandRunOutcome::Output(runner(exe, args).unwrap_or_default())
        });
        Self::build_with_fallbacks(
            dialect,
            cache,
            cache_path,
            None,
            wrapped,
            noop_exe_probe(),
            spawn_worker,
            false,
            false,
            catalog_rx,
        )
    }

    #[cfg(test)]
    fn with_ps_help_roots(
        dialect: ShellDialect,
        ps_help_roots: Vec<PathBuf>,
        ps_help_runner: Option<Arc<PsHelpRunner>>,
    ) -> Self {
        Self::build_with_all(
            dialect,
            HashMap::new(),
            None,
            None,
            wrap_option_runner(|_, _| None),
            noop_exe_probe(),
            true,
            false,
            false,
            None,
            Arc::from(ps_help_roots),
            ps_help_runner,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_with_fallbacks(
        dialect: ShellDialect,
        cache: HashMap<String, CachedChainEntry>,
        cache_path: Option<PathBuf>,
        project_dir: Option<PathBuf>,
        runner: Arc<CommandRunner>,
        exe_probe: Arc<ExeProbe>,
        spawn_worker: bool,
        carapace_enabled: bool,
        man_enabled: bool,
        catalog_rx: Option<Receiver<Vec<Entry>>>,
    ) -> Self {
        Self::build_with_all(
            dialect,
            cache,
            cache_path,
            project_dir,
            runner,
            exe_probe,
            spawn_worker,
            carapace_enabled,
            man_enabled,
            catalog_rx,
            Arc::from(Vec::new()),
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_with_all(
        dialect: ShellDialect,
        cache: HashMap<String, CachedChainEntry>,
        cache_path: Option<PathBuf>,
        project_dir: Option<PathBuf>,
        runner: Arc<CommandRunner>,
        exe_probe: Arc<ExeProbe>,
        spawn_worker: bool,
        carapace_enabled: bool,
        man_enabled: bool,
        catalog_rx: Option<Receiver<Vec<Entry>>>,
        ps_help_roots: Arc<[PathBuf]>,
        ps_help_runner: Option<Arc<PsHelpRunner>>,
    ) -> Self {
        let (req_tx, res_rx) = if spawn_worker {
            let (req_tx, req_rx) = mpsc::channel::<BgRequest>();
            let (res_tx, res_rx) = mpsc::channel::<BgResponse>();
            let worker_runner = Arc::clone(&runner);
            let worker_probe = Arc::clone(&exe_probe);
            spawn_background_worker(
                req_rx,
                res_tx,
                dialect,
                carapace_enabled,
                man_enabled,
                worker_runner,
                worker_probe,
            );
            (Some(req_tx), Some(res_rx))
        } else {
            (None, None)
        };

        let has_ps_help_runner = ps_help_runner.is_some();
        let (ps_req_tx, ps_res_rx) = if spawn_worker
            && dialect.is_powershell()
            && (!ps_help_roots.is_empty() || has_ps_help_runner)
        {
            let (ps_tx, ps_rx) = mpsc::channel::<PsHelpRequest>();
            let (ps_res_tx, ps_res_rx) = mpsc::channel::<PsHelpResponse>();
            spawn_ps_help_worker(ps_rx, ps_res_tx, ps_help_roots, ps_help_runner);
            (Some(ps_tx), Some(ps_res_rx))
        } else {
            (None, None)
        };

        Self {
            cache,
            transient_timeouts: HashMap::new(),
            verified_roots: HashMap::new(),
            pending_keys: HashSet::new(),
            invalidated_gen: HashMap::new(),
            ps_help_cache: HashMap::new(),
            ps_help_pending: HashMap::new(),
            ps_help_misses: Vec::new(),
            ps_help_generation: 0,
            has_ps_help_runner,
            dirty: false,
            dialect,
            carapace_enabled,
            man_enabled,
            cache_path,
            project_dir,
            runner,
            exe_probe,
            req_tx,
            res_rx,
            ps_req_tx,
            ps_res_rx,
            catalog_rx,
        }
    }

    /// Canonical cache key for a command chain (`&["git"]` -> `"git"`, `&["git", "commit"]` -> `"git::commit"`).
    fn chain_key(chain: &[&str]) -> String {
        let mut total_len = 0usize;
        let mut count = 0usize;
        for raw in chain {
            let s = raw.trim();
            if !s.is_empty() {
                total_len += s.len();
                count += 1;
            }
        }
        if count == 0 {
            return String::new();
        }
        let mut out = String::with_capacity(total_len + 2 * (count - 1));
        let mut first = true;
        for raw in chain {
            let s = raw.trim();
            if s.is_empty() {
                continue;
            }
            if !first {
                out.push_str("::");
            }
            first = false;
            let start = out.len();
            out.push_str(s);
            out[start..].make_ascii_lowercase();
        }
        out
    }

    fn root_exe(key: &str) -> &str {
        key.split("::").next().unwrap_or(key)
    }

    fn current_generation(&self, key: &str) -> u64 {
        self.invalidated_gen
            .get(Self::root_exe(key))
            .copied()
            .unwrap_or(0)
    }

    fn overlay_project_tasks(&self, clean_chain: &[&str], entries: &mut Vec<Entry>) {
        if let Some(ref dir) = self.project_dir {
            let tasks = project_task_entries_for_chain(dir, clean_chain);
            merge_task_entries_front(entries, tasks);
        }
    }

    fn evict_root_entries(&mut self, root: &str) -> bool {
        let before = self.cache.len();
        let matches_root = |k: &str| {
            k == root
                || (k.starts_with(root)
                    && k.as_bytes().get(root.len()..root.len() + 2) == Some(b"::"))
        };
        self.cache.retain(|k, _| !matches_root(k));
        if self.cache.len() != before {
            self.dirty = true;
            true
        } else {
            false
        }
    }

    fn lookup_verified_cache_hit(&mut self, key: &str, raw_exe: &str) -> Option<Vec<Entry>> {
        let (verified, saved_fp, cached_resolved) = {
            let entry = self.cache.get(key)?;
            if entry.verified {
                return Some(entry.entries.clone());
            }
            (
                entry.verified,
                entry.exe_fingerprint,
                entry.resolved_exe.clone(),
            )
        };
        debug_assert!(!verified);

        let Some(saved_fp) = saved_fp else {
            // Re-probe entries persisted without a fingerprint; if no probe result is available
            // (e.g. virtual command or test noop probe), keep the cached entry.
            let root = Self::root_exe(key).to_string();
            let probed = (self.exe_probe)(raw_exe, cached_resolved.as_deref());
            self.verified_roots.insert(root, probed.clone());
            if let Some(entry) = self.cache.get_mut(key) {
                if let Some((resolved_path, current_fp)) = probed {
                    entry.modified_nanos =
                        fingerprint_executable_with_nanos(&resolved_path).map(|(_, n)| n);
                    entry.resolved_exe = Some(resolved_path);
                    entry.exe_fingerprint = Some(current_fp);
                }
                entry.verified = true;
                return Some(entry.entries.clone());
            }
            return None;
        };

        let root = Self::root_exe(key).to_string();
        let current = if let Some(cached) = self.verified_roots.get(&root) {
            cached.clone()
        } else {
            let probed = (self.exe_probe)(raw_exe, cached_resolved.as_deref());
            self.verified_roots.insert(root.clone(), probed.clone());
            probed
        };

        if let Some((resolved_path, current_fp)) = current {
            if current_fp == saved_fp {
                let saved_nanos = self.cache.get(key).and_then(|e| e.modified_nanos);
                let nanos_match = match saved_nanos {
                    Some(sn) => fingerprint_executable_with_nanos(&resolved_path)
                        .is_none_or(|(_, cn)| cn == sn),
                    None => true,
                };
                if nanos_match {
                    if let Some(entry) = self.cache.get_mut(key) {
                        entry.verified = true;
                        if entry.resolved_exe.is_none() {
                            entry.resolved_exe = Some(resolved_path);
                        }
                        return Some(entry.entries.clone());
                    }
                    return None;
                }
            }
        }

        // Binary was upgraded, moved to a different binary, or uninstalled: lazily evict stale chains.
        self.evict_root_entries(&root);
        None
    }

    /// Queries the cache for `chain`. On cache hit, lazily verifies executable freshness at most
    /// once per root executable per session and returns the cached entries (with any
    /// CWD-local project task targets overlaid without polluting the global disk cache).
    /// On cache miss or stale binary, enqueues a deduplicated background introspection job and returns a loading placeholder entry.
    pub fn query(&mut self, chain: &[&str]) -> Vec<Entry> {
        let mut stack_chain = [""; MAX_CHAIN_DEPTH];
        let Some(chain_len) = normalize_and_validate_chain(chain, &mut stack_chain) else {
            return Vec::new();
        };
        let clean_chain = &stack_chain[..chain_len];

        let key_cow: Cow<'_, str> =
            if clean_chain.len() == 1 && !clean_chain[0].bytes().any(|b| b.is_ascii_uppercase()) {
                Cow::Borrowed(clean_chain[0])
            } else {
                Cow::Owned(Self::chain_key(clean_chain))
            };

        if let Some(mut out) = self.lookup_verified_cache_hit(key_cow.as_ref(), clean_chain[0]) {
            self.overlay_project_tasks(clean_chain, &mut out);
            return out;
        }

        if let Some(transient) = self.transient_timeouts.get(key_cow.as_ref()) {
            let mut out = transient.clone();
            self.overlay_project_tasks(clean_chain, &mut out);
            return out;
        }

        let key = key_cow.into_owned();
        let root = Self::root_exe(&key);
        let probe_exe = !self.verified_roots.contains_key(root);
        let generation = self.current_generation(&key);
        if let Some(ref tx) = self.req_tx {
            if self.pending_keys.insert(key.clone()) {
                let _ = tx.send(BgRequest::Chain {
                    cache_key: key,
                    cmd_chain: clean_chain.iter().map(|s| (*s).to_string()).collect(),
                    generation,
                    probe_exe,
                });
            }
        }

        vec![Self::loading_entry(clean_chain)]
    }

    /// Lazily queries PowerShell MAML/`Get-Help` documentation for `cmd`, queuing a background
    /// lookup on a dedicated PS-help worker on cache miss.
    pub fn query_ps_help(
        &mut self,
        cmd: &str,
        help_file: Option<&str>,
        allow_subprocess: bool,
    ) -> PsHelpLookup {
        if !self.dialect.is_powershell() {
            return PsHelpLookup::NotFound;
        }
        let clean = cmd.trim();
        if !is_safe_ps_help_cmd_name(clean) {
            return PsHelpLookup::NotFound;
        }
        let cmd_key = clean.to_ascii_lowercase();
        let skip_maml = match self.ps_help_cache.get(&cmd_key) {
            Some(PsHelpCacheEntry::Found(help)) => return PsHelpLookup::Found(help.clone()),
            Some(PsHelpCacheEntry::NotFound) => return PsHelpLookup::NotFound,
            Some(PsHelpCacheEntry::MamlMiss) => {
                if !allow_subprocess {
                    return PsHelpLookup::NotFound;
                }
                if !self.has_ps_help_runner {
                    self.ps_help_cache
                        .insert(cmd_key, PsHelpCacheEntry::NotFound);
                    return PsHelpLookup::NotFound;
                }
                true
            }
            None => false,
        };

        let Some(ref tx) = self.ps_req_tx else {
            return PsHelpLookup::NotFound;
        };

        if let Some(&in_flight_sub) = self.ps_help_pending.get(&cmd_key) {
            if !allow_subprocess || in_flight_sub {
                return PsHelpLookup::Pending;
            }
        }
        self.ps_help_pending
            .insert(cmd_key.clone(), allow_subprocess);
        let _ = tx.send(PsHelpRequest::Lookup {
            cmd_key,
            cmd_name: clean.to_string(),
            help_file: help_file.map(str::to_string),
            allow_subprocess,
            skip_maml,
            generation: self.ps_help_generation,
        });
        PsHelpLookup::Pending
    }

    /// Drains command keys whose lazy PowerShell help lookup resolved to a miss.
    pub fn take_ps_help_misses(&mut self) -> Vec<String> {
        std::mem::take(&mut self.ps_help_misses)
    }

    /// Invalidates all cached PowerShell help entries and resets the worker's parsed MAML cache.
    pub fn clear_ps_help_cache(&mut self) {
        self.ps_help_generation = self.ps_help_generation.wrapping_add(1);
        self.ps_help_cache.clear();
        self.ps_help_pending.clear();
        self.ps_help_misses.clear();
        if let Some(ref tx) = self.ps_req_tx {
            let _ = tx.send(PsHelpRequest::ClearParsedCache);
        }
    }

    /// Drains completed background introspection responses and catalog refreshes.
    pub fn poll_updates(&mut self) -> PollResult {
        let (introspected, ps_help_updated) = self.drain_ready();
        let catalog_reloaded = match self.catalog_rx.as_ref().map(Receiver::try_recv) {
            Some(Ok(entries)) => {
                self.catalog_rx = None;
                Some(entries)
            }
            Some(Err(TryRecvError::Disconnected)) => {
                self.catalog_rx = None;
                None
            }
            Some(Err(TryRecvError::Empty)) | None => None,
        };
        PollResult {
            introspected,
            catalog_reloaded,
            ps_help_updated,
        }
    }

    /// Test-only blocking poll that waits for every queued background job to finish.
    #[cfg(test)]
    fn poll_blocking(&mut self) -> bool {
        let (mut updated, _) = self.drain_ready();
        while !self.pending_keys.is_empty() {
            let Some(ref rx) = self.res_rx else {
                break;
            };
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(resp) => {
                    if self.record(resp) {
                        updated = true;
                    }
                }
                Err(_) => break,
            }
        }
        updated
    }

    #[cfg(test)]
    fn poll_blocking_ps_help(&mut self) -> bool {
        let (_, mut updated) = self.drain_ready();
        while !self.ps_help_pending.is_empty() {
            let Some(ref rx) = self.ps_res_rx else {
                break;
            };
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(resp) => {
                    if self.record_ps_help(resp) {
                        updated = true;
                    }
                }
                Err(_) => break,
            }
        }
        updated
    }

    fn drain_ready(&mut self) -> (bool, bool) {
        let mut drained = Vec::new();
        if let Some(ref rx) = self.res_rx {
            while let Ok(resp) = rx.try_recv() {
                drained.push(resp);
            }
        }
        let mut introspected = false;
        for resp in drained {
            introspected |= self.record(resp);
        }

        let mut ps_drained = Vec::new();
        if let Some(ref rx) = self.ps_res_rx {
            while let Ok(resp) = rx.try_recv() {
                ps_drained.push(resp);
            }
        }
        let mut ps_help_updated = false;
        for resp in ps_drained {
            ps_help_updated |= self.record_ps_help(resp);
        }
        (introspected, ps_help_updated)
    }

    fn record_ps_help(&mut self, resp: PsHelpResponse) -> bool {
        if resp.generation < self.ps_help_generation {
            return false;
        }
        let should_clear_pending = self
            .ps_help_pending
            .get(&resp.cmd_key)
            .is_some_and(|&pending_sub| !pending_sub || resp.allow_subprocess);
        if should_clear_pending {
            self.ps_help_pending.remove(&resp.cmd_key);
        }

        for (k, v) in resp.extra_entries {
            if !matches!(self.ps_help_cache.get(&k), Some(PsHelpCacheEntry::Found(_))) {
                self.ps_help_cache.insert(k, PsHelpCacheEntry::Found(v));
            }
        }

        match resp.help {
            Some(help) => {
                self.ps_help_cache
                    .insert(resp.cmd_key, PsHelpCacheEntry::Found(help));
                true
            }
            None => {
                let entry = if resp.tried_subprocess || !self.has_ps_help_runner {
                    PsHelpCacheEntry::NotFound
                } else {
                    PsHelpCacheEntry::MamlMiss
                };
                let existing = self.ps_help_cache.get(&resp.cmd_key);
                let should_insert = !matches!(existing, Some(PsHelpCacheEntry::Found(_)))
                    && !(matches!(entry, PsHelpCacheEntry::MamlMiss)
                        && matches!(existing, Some(PsHelpCacheEntry::NotFound)));
                if should_insert {
                    self.ps_help_cache.insert(resp.cmd_key.clone(), entry);
                }
                if should_clear_pending {
                    self.ps_help_misses.push(resp.cmd_key);
                }
                false
            }
        }
    }

    fn record(&mut self, resp: BgResponse) -> bool {
        match resp {
            BgResponse::Chain {
                cache_key,
                entries,
                resolved_exe,
                exe_fingerprint,
                timed_out,
                generation,
            } => {
                if generation < self.current_generation(&cache_key) {
                    return false;
                }
                self.pending_keys.remove(&cache_key);
                if timed_out {
                    // Keep transient timeout fallback in-session so the UI leaves Loading state without
                    // re-spawning in a loop, while never dirtying or writing the persistent disk cache.
                    self.transient_timeouts.insert(cache_key, entries);
                    return true;
                }
                self.transient_timeouts.remove(&cache_key);
                let root = Self::root_exe(&cache_key).to_string();
                let (resolved_exe, exe_fingerprint) =
                    if resolved_exe.is_some() || exe_fingerprint.is_some() {
                        let probed = resolved_exe.clone().zip(exe_fingerprint);
                        self.verified_roots.insert(root, probed);
                        (resolved_exe, exe_fingerprint)
                    } else if let Some(Some((path, fp))) = self.verified_roots.get(&root) {
                        (Some(path.clone()), Some(*fp))
                    } else {
                        (None, None)
                    };
                let modified_nanos = resolved_exe
                    .as_deref()
                    .and_then(|p| fingerprint_executable_with_nanos(p).map(|(_, n)| n));
                self.cache.insert(
                    cache_key,
                    CachedChainEntry {
                        resolved_exe,
                        exe_fingerprint,
                        modified_nanos,
                        entries,
                        verified: true,
                    },
                );
                self.dirty = true;
                true
            }
        }
    }

    /// Persists the cache to disk if and only if new entries were recorded.
    pub fn flush(&mut self) -> bool {
        if !self.dirty {
            return false;
        }
        if let Some(ref path) = self.cache_path {
            save_cli_disk_cache_to(path, self.dialect, &self.cache);
        }
        self.dirty = false;
        true
    }

    /// Invalidates all cached introspection chains rooted at `exe` so subsequent queries re-run `--help`.
    pub fn invalidate_command(&mut self, exe: &str) {
        let root_trimmed = exe.trim();
        if root_trimmed.is_empty() {
            return;
        }
        let root = root_trimmed.to_ascii_lowercase();
        *self.invalidated_gen.entry(root.clone()).or_insert(0) += 1;
        self.verified_roots.remove(&root);
        let matches_root = |k: &str| {
            k == root
                || (k.starts_with(&root)
                    && k.as_bytes().get(root.len()..root.len() + 2) == Some(b"::"))
        };
        self.evict_root_entries(&root);
        self.transient_timeouts.retain(|k, _| !matches_root(k));
        self.pending_keys.retain(|k| !matches_root(k));
    }

    fn select_warm_priority_tools<'a>(
        col1_entries: &[Entry],
        user_config: &'a UserConfig,
    ) -> Vec<&'a str> {
        let disabled: HashSet<String> = user_config
            .disabled_tools
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();

        let installed_cli: HashSet<String> = col1_entries
            .iter()
            .filter(|it| it.kind == EntryKind::Cli)
            .map(|it| it.text.to_ascii_lowercase())
            .collect();

        let mut seen = HashSet::new();
        let mut available: Vec<&'a str> = Vec::new();
        for tool in user_config
            .priority_tools
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .chain(PRIORITY_CLI_TOOLS.iter().copied())
        {
            if !is_safe_exe_token(tool) {
                continue;
            }
            let lower = tool.to_ascii_lowercase();
            if disabled.contains(&lower) || !installed_cli.contains(&lower) || !seen.insert(lower) {
                continue;
            }
            available.push(tool);
        }
        available
    }

    /// Pre-warms the CLI cache in parallel for installed priority tools, merging
    /// `user_config.priority_tools` ahead of universal default `PRIORITY_CLI_TOOLS` and
    /// excluding `user_config.disabled_tools` (case-insensitively, matching catalog semantics).
    /// Returns the number of installed priority tools warmed.
    pub fn warm_priority_tools_with_config(
        &mut self,
        col1_entries: &[Entry],
        user_config: &UserConfig,
    ) -> usize {
        let available = Self::select_warm_priority_tools(col1_entries, user_config);
        let to_warm: Vec<&str> = available
            .into_iter()
            .filter(|&tool| {
                let key = Self::chain_key(&[tool]);
                let Some(cached) = self.cache.get(&key) else {
                    return true;
                };
                if cached.entries.is_empty() {
                    return true;
                }
                let Some(saved_fp) = cached.exe_fingerprint else {
                    return true;
                };
                match (self.exe_probe)(tool, cached.resolved_exe.as_deref()) {
                    Some((_, current_fp)) => current_fp != saved_fp,
                    None => false,
                }
            })
            .collect();

        let dialect = self.dialect;
        let carapace_enabled = self.carapace_enabled;
        let man_enabled = self.man_enabled;
        let runner = Arc::clone(&self.runner);
        let exe_probe = Arc::clone(&self.exe_probe);
        let results: Vec<(String, IntrospectOutcome, Option<ProbedExe>)> = to_warm
            .par_iter()
            .map(|&tool| {
                let chain = [tool];
                let outcome = introspect_cli_chain_with_fallbacks(
                    &chain,
                    dialect,
                    carapace_enabled,
                    man_enabled,
                    &*runner,
                );
                let probed = if outcome.timed_out || outcome.entries.is_empty() {
                    None
                } else {
                    exe_probe(tool, None)
                };
                (Self::chain_key(&chain), outcome, probed)
            })
            .collect();

        let mut warmed = 0usize;
        for (key, outcome, probed) in results {
            if !outcome.timed_out && !outcome.entries.is_empty() {
                self.pending_keys.remove(&key);
                self.transient_timeouts.remove(&key);
                let (resolved_exe, exe_fingerprint, modified_nanos) = match probed {
                    Some((path, fp)) => {
                        let nanos = fingerprint_executable_with_nanos(&path).map(|(_, n)| n);
                        self.verified_roots
                            .insert(Self::root_exe(&key).to_string(), Some((path.clone(), fp)));
                        (Some(path), Some(fp), nanos)
                    }
                    None => (None, None, None),
                };
                self.cache.insert(
                    key,
                    CachedChainEntry {
                        resolved_exe,
                        exe_fingerprint,
                        modified_nanos,
                        entries: outcome.entries,
                        verified: true,
                    },
                );
                self.dirty = true;
                warmed += 1;
            }
        }

        warmed
    }

    #[cfg(test)]
    fn warm_priority_tools(&mut self, col1_entries: &[Entry]) -> usize {
        self.warm_priority_tools_with_config(col1_entries, &UserConfig::default())
    }

    fn loading_entry(chain: &[&str]) -> Entry {
        if chain.len() <= 1 {
            let cmd = chain.first().copied().unwrap_or("");
            Entry::placeholder(
                format!("⟳ Loading subcommands & flags for '{cmd}'..."),
                EntryKind::Loading,
                format!("Introspecting {cmd} --help in background thread"),
            )
        } else {
            let joined = chain.join(" ");
            Entry::placeholder(
                format!("⟳ Loading options for '{joined}'..."),
                EntryKind::Loading,
                format!("Introspecting {joined} --help in background thread"),
            )
        }
    }
}

impl Introspect for CliIntrospector {
    fn query(&mut self, chain: &[&str]) -> Vec<Entry> {
        CliIntrospector::query(self, chain)
    }

    fn poll_updates(&mut self) -> PollResult {
        CliIntrospector::poll_updates(self)
    }

    fn flush(&mut self) -> bool {
        CliIntrospector::flush(self)
    }

    fn invalidate_command(&mut self, exe: &str) {
        CliIntrospector::invalidate_command(self, exe)
    }

    fn query_ps_help(
        &mut self,
        cmd: &str,
        help_file: Option<&str>,
        allow_subprocess: bool,
    ) -> PsHelpLookup {
        CliIntrospector::query_ps_help(self, cmd, help_file, allow_subprocess)
    }

    fn take_ps_help_misses(&mut self) -> Vec<String> {
        CliIntrospector::take_ps_help_misses(self)
    }

    fn clear_ps_help_cache(&mut self) {
        CliIntrospector::clear_ps_help_cache(self)
    }
}

fn maybe_spawn_ps_sync(
    dialect: ShellDialect,
    runtime_ctx: RuntimeContext,
) -> Option<Receiver<Vec<Entry>>> {
    if !dialect.is_powershell() || ps_metadata_path().exists() {
        return None;
    }
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        if sync_powershell_metadata().is_ok() {
            let _ = tx.send(load_catalog(dialect, &runtime_ctx));
        }
    });
    Some(rx)
}

#[allow(clippy::too_many_arguments)]
fn spawn_background_worker(
    rx: Receiver<BgRequest>,
    tx: Sender<BgResponse>,
    dialect: ShellDialect,
    carapace_enabled: bool,
    man_enabled: bool,
    runner: Arc<CommandRunner>,
    exe_probe: Arc<ExeProbe>,
) {
    thread::spawn(move || {
        let mut stack: Vec<BgRequest> = Vec::new();
        loop {
            if stack.is_empty() {
                match rx.recv() {
                    Ok(req) => stack.push(req),
                    Err(_) => break,
                }
            }
            // Drain any additional queued requests, deduplicating by key and capping stack size.
            while let Ok(newer) = rx.try_recv() {
                match &newer {
                    BgRequest::Chain { cache_key, .. } => {
                        stack.retain(|existing| match existing {
                            BgRequest::Chain { cache_key: k, .. } => k != cache_key,
                        });
                    }
                }
                stack.push(newer);
                if stack.len() > MAX_WORKER_STACK_SIZE {
                    stack.remove(0);
                }
            }
            if let Some(req) = stack.pop() {
                let resp = match req {
                    BgRequest::Chain {
                        cache_key,
                        cmd_chain,
                        generation,
                        probe_exe,
                    } => {
                        let chain_refs: Vec<&str> = cmd_chain.iter().map(|s| s.as_str()).collect();
                        let outcome = introspect_cli_chain_with_fallbacks(
                            &chain_refs,
                            dialect,
                            carapace_enabled,
                            man_enabled,
                            &*runner,
                        );
                        let (resolved_exe, exe_fingerprint) = if probe_exe && !outcome.timed_out {
                            match chain_refs.first().and_then(|exe| exe_probe(exe, None)) {
                                Some((path, fp)) => (Some(path), Some(fp)),
                                None => (None, None),
                            }
                        } else {
                            (None, None)
                        };
                        BgResponse::Chain {
                            cache_key,
                            entries: outcome.entries,
                            resolved_exe,
                            exe_fingerprint,
                            timed_out: outcome.timed_out,
                            generation,
                        }
                    }
                };
                if tx.send(resp).is_err() {
                    break;
                }
            }
        }
    });
}

fn spawn_ps_help_worker(
    rx: Receiver<PsHelpRequest>,
    tx: Sender<PsHelpResponse>,
    ps_help_roots: Arc<[PathBuf]>,
    ps_help_runner: Option<Arc<PsHelpRunner>>,
) {
    thread::spawn(move || {
        let mut stack: Vec<PsHelpRequest> = Vec::new();
        let mut parsed_maml_files: HashSet<PathBuf> = HashSet::new();
        let mut fallback_scan_exhausted = false;
        loop {
            if stack.is_empty() {
                match rx.recv() {
                    Ok(req) => stack.push(req),
                    Err(_) => break,
                }
            }
            while let Ok(newer) = rx.try_recv() {
                match newer {
                    PsHelpRequest::ClearParsedCache => {
                        stack.clear();
                        parsed_maml_files.clear();
                        fallback_scan_exhausted = false;
                    }
                    PsHelpRequest::Lookup {
                        cmd_key,
                        cmd_name,
                        help_file,
                        allow_subprocess,
                        skip_maml,
                        generation,
                    } => {
                        let mut merged_allow = allow_subprocess;
                        let mut merged_help_file = help_file;
                        let mut merged_skip_maml = skip_maml;
                        if let Some(pos) = stack.iter().position(|existing| {
                            matches!(existing, PsHelpRequest::Lookup { cmd_key: k, .. } if k == &cmd_key)
                        }) {
                            if let PsHelpRequest::Lookup {
                                help_file: prev_hf,
                                allow_subprocess: prev_sub,
                                skip_maml: prev_skip,
                                ..
                            } = stack.remove(pos)
                            {
                                merged_allow |= prev_sub;
                                merged_skip_maml &= prev_skip;
                                if merged_help_file.is_none() {
                                    merged_help_file = prev_hf;
                                }
                            }
                        }
                        stack.push(PsHelpRequest::Lookup {
                            cmd_key,
                            cmd_name,
                            help_file: merged_help_file,
                            allow_subprocess: merged_allow,
                            skip_maml: merged_skip_maml,
                            generation,
                        });
                        if stack.len() > MAX_WORKER_STACK_SIZE {
                            stack.remove(0);
                        }
                    }
                }
            }
            if let Some(req) = stack.pop() {
                match req {
                    PsHelpRequest::ClearParsedCache => {
                        parsed_maml_files.clear();
                        fallback_scan_exhausted = false;
                    }
                    PsHelpRequest::Lookup {
                        cmd_key,
                        cmd_name,
                        help_file,
                        allow_subprocess,
                        skip_maml,
                        generation,
                    } => {
                        let (mut help, extra_entries) = if skip_maml {
                            (None, Vec::new())
                        } else {
                            lookup_ps_maml_help_in_dirs_cached(
                                &cmd_name,
                                help_file.as_deref(),
                                &ps_help_roots,
                                &mut parsed_maml_files,
                                &mut fallback_scan_exhausted,
                            )
                        };
                        let mut tried_subprocess = false;
                        if help.is_none() && allow_subprocess {
                            if let Some(ref ps_runner) = ps_help_runner {
                                tried_subprocess = true;
                                if let Some(json_str) = ps_runner(&cmd_name) {
                                    help = parse_get_help_json(&json_str);
                                }
                            }
                        }
                        let resp = PsHelpResponse {
                            cmd_key,
                            help,
                            extra_entries,
                            tried_subprocess,
                            allow_subprocess,
                            generation,
                        };
                        if tx.send(resp).is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });
}

/// Synchronously pre-warms and persists the CLI introspection cache for installed
/// priority tools in `dialect` using Rayon without spawning an extra worker thread,
/// honoring `UserConfig.priority_tools`, `UserConfig.disabled_tools`, and `introspect_timeout_ms`.
/// Returns the number of tools warmed.
pub fn warm_cli_cache(dialect: ShellDialect) -> usize {
    let user_cfg = load_user_config();
    let col1_entries = load_catalog(dialect, &RuntimeContext::default());
    let mut introspector = CliIntrospector::new_for_warm_with_timeout(
        dialect,
        user_cfg.effective_introspect_timeout(),
    );
    let warmed = introspector.warm_priority_tools_with_config(&col1_entries, &user_cfg);
    introspector.flush();
    warmed
}

/// Machine- and human-readable snapshot produced by synchronous command inspection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InspectReport {
    pub dialect: String,
    pub chain: Vec<String>,
    pub command: Option<Entry>,
    pub entries: Vec<Entry>,
}

fn entries_eq(a: &Entry, b: &Entry) -> bool {
    a.text == b.text
        && a.label == b.label
        && a.kind == b.kind
        && a.role == b.role
        && a.desc == b.desc
        && a.parameter_sets == b.parameter_sets
        && a.mandatory_sets == b.mandatory_sets
        && a.position == b.position
        && a.accepts_pipeline == b.accepts_pipeline
        && a.accepts_pipeline_by_property_name == b.accepts_pipeline_by_property_name
        && a.validate_range == b.validate_range
        && a.help_file == b.help_file
        && a.aliases == b.aliases
        && a.has_literal == b.has_literal
        && a.children.len() == b.children.len()
        && a.children
            .iter()
            .zip(&b.children)
            .all(|(ca, cb)| entries_eq(ca, cb))
}

impl PartialEq for InspectReport {
    fn eq(&self, other: &Self) -> bool {
        self.dialect == other.dialect
            && self.chain == other.chain
            && match (&self.command, &other.command) {
                (Some(a), Some(b)) => entries_eq(a, b),
                (None, None) => true,
                _ => false,
            }
            && self.entries.len() == other.entries.len()
            && self
                .entries
                .iter()
                .zip(&other.entries)
                .all(|(a, b)| entries_eq(a, b))
    }
}

impl Eq for InspectReport {}

fn parse_inspect_chain(raw_chain: &[String]) -> anyhow::Result<Vec<String>> {
    if raw_chain.is_empty() {
        anyhow::bail!("Command chain must not be empty");
    }

    let mut total_bytes = 0usize;
    let mut tokens = Vec::new();
    for raw in raw_chain {
        total_bytes = total_bytes.saturating_add(raw.len());
        if total_bytes > MAX_INSPECT_INPUT_BYTES {
            anyhow::bail!(
                "Command chain exceeds maximum input length of {MAX_INSPECT_INPUT_BYTES} bytes"
            );
        }
        if has_shell_metachar_or_control(raw) {
            anyhow::bail!(
                "Unsafe command token '{}': contains disallowed shell metacharacters or control characters",
                sanitize_single_line(raw).trim()
            );
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            anyhow::bail!("Command chain must not contain empty tokens");
        }
        for part in trimmed.split_whitespace() {
            if tokens.len() >= MAX_CHAIN_DEPTH {
                anyhow::bail!("Command chain exceeds maximum depth of {MAX_CHAIN_DEPTH} tokens");
            }
            tokens.push(part.to_string());
        }
    }

    if tokens.is_empty() {
        anyhow::bail!("Command chain must not be empty");
    }

    let exe = &tokens[0];
    if exe.len() > 260
        || exe.starts_with('-')
        || exe.starts_with('.')
        || exe.contains("..")
        || (!Path::new(exe).is_absolute() && exe.contains(['/', '\\']))
    {
        anyhow::bail!(
            "Unsafe command token '{}'",
            sanitize_single_line(exe).trim()
        );
    }

    for sub in &tokens[1..] {
        if !is_safe_sub_arg(sub) {
            anyhow::bail!(
                "Unsafe subcommand argument '{}'",
                sanitize_single_line(sub).trim()
            );
        }
    }

    Ok(tokens)
}

fn find_catalog_root<'a>(catalog: &'a [Entry], root: &str) -> Option<&'a Entry> {
    catalog
        .iter()
        .find(|e| {
            e.is_emittable() && e.kind != EntryKind::History && e.text.eq_ignore_ascii_case(root)
        })
        .or_else(|| {
            catalog
                .iter()
                .find(|e| e.is_emittable() && e.text.eq_ignore_ascii_case(root))
        })
}

fn has_discovered_cli_entries(chain_len: usize, exe: &str, entries: &[Entry]) -> bool {
    if entries.is_empty() {
        return false;
    }
    if chain_len >= 2 {
        return entries.iter().any(|e| e.kind != EntryKind::Var);
    }
    !(entries
        .first()
        .is_some_and(|e| e.text == "--help" && e.desc == format!("Display help for {exe}"))
        && entries[1..].iter().all(|e| e.kind == EntryKind::Var))
}

pub fn inspect_command_chain_with<F>(
    dialect: ShellDialect,
    catalog: &[Entry],
    raw_chain: &[String],
    cache_path: Option<&Path>,
    carapace_enabled: bool,
    runner: &F,
) -> anyhow::Result<InspectReport>
where
    F: Fn(&str, &[&str]) -> Option<String> + ?Sized,
{
    inspect_command_chain_with_fallbacks(
        dialect,
        catalog,
        raw_chain,
        cache_path,
        carapace_enabled,
        false,
        None,
        runner,
    )
}

#[allow(clippy::too_many_arguments)]
fn inspect_command_chain_with_fallbacks<F>(
    dialect: ShellDialect,
    catalog: &[Entry],
    raw_chain: &[String],
    cache_path: Option<&Path>,
    carapace_enabled: bool,
    man_enabled: bool,
    project_dir: Option<&Path>,
    runner: &F,
) -> anyhow::Result<InspectReport>
where
    F: Fn(&str, &[&str]) -> Option<String> + ?Sized,
{
    let adapter =
        |exe: &str, args: &[&str]| CommandRunOutcome::Output(runner(exe, args).unwrap_or_default());
    inspect_command_chain_with_outcomes(
        dialect,
        catalog,
        raw_chain,
        cache_path,
        carapace_enabled,
        man_enabled,
        project_dir,
        None,
        &[],
        &adapter,
    )
}

#[cfg(test)]
fn inspect_command_chain_with_ps_help(
    dialect: ShellDialect,
    catalog: &[Entry],
    raw_chain: &[String],
    ps_help_roots: &[PathBuf],
) -> anyhow::Result<InspectReport> {
    let adapter = |_exe: &str, _args: &[&str]| CommandRunOutcome::Output(String::new());
    inspect_command_chain_with_outcomes(
        dialect,
        catalog,
        raw_chain,
        None,
        false,
        false,
        None,
        None,
        ps_help_roots,
        &adapter,
    )
}

#[allow(clippy::too_many_arguments)]
fn inspect_command_chain_with_outcomes<F>(
    dialect: ShellDialect,
    catalog: &[Entry],
    raw_chain: &[String],
    cache_path: Option<&Path>,
    carapace_enabled: bool,
    man_enabled: bool,
    project_dir: Option<&Path>,
    precollected_path_dirs: Option<Arc<[PathBuf]>>,
    ps_help_roots: &[PathBuf],
    runner: &F,
) -> anyhow::Result<InspectReport>
where
    F: Fn(&str, &[&str]) -> CommandRunOutcome + ?Sized,
{
    let chain = parse_inspect_chain(raw_chain)?;
    let root_tok = &chain[0];
    let matched_root = find_catalog_root(catalog, root_tok);
    let chain_refs: Vec<&str> = chain.iter().map(String::as_str).collect();

    let is_catalog_cmd = matched_root.is_some_and(|e| {
        matches!(
            e.kind,
            EntryKind::Cmdlet | EntryKind::Func | EntryKind::Alias
        )
    });
    if !is_safe_exe_token(root_tok) && !(is_catalog_cmd && is_safe_catalog_command_token(root_tok))
    {
        anyhow::bail!(
            "Unsafe command token '{}'",
            sanitize_single_line(root_tok).trim()
        );
    }

    let mut command = matched_root.map(|entry| {
        let mut clean = entry.clone();
        clean.children.clear();
        clean
    });

    if let Some(root_entry) = matched_root {
        let target = if chain.len() == 1 {
            Some(root_entry)
        } else {
            root_entry.walk_chain(&chain[1..])
        };
        if let Some(node) = target {
            if !node.children.is_empty() {
                let mut enriched_node = node.clone();
                if chain.len() == 1 && is_catalog_cmd && !ps_help_roots.is_empty() {
                    if let Some((help, _)) = lookup_ps_maml_help_in_dirs(
                        &root_entry.text,
                        root_entry.help_file.as_deref(),
                        ps_help_roots,
                    ) {
                        apply_ps_help_to_entry(&mut enriched_node, &help);
                        if let Some(ref mut cmd_meta) = command {
                            cmd_meta.desc = enriched_node.desc.clone();
                        }
                    }
                }
                let mut entries = enriched_node.children;
                if let Some(dir) = project_dir {
                    merge_task_entries_front(
                        &mut entries,
                        project_task_entries_for_chain(dir, &chain_refs),
                    );
                }
                return Ok(InspectReport {
                    dialect: dialect_cache_tag(dialect).to_string(),
                    chain,
                    command,
                    entries,
                });
            }
        }
    }

    let key = CliIntrospector::chain_key(&chain_refs);
    let mut cache = cache_path
        .map(|p| load_cli_disk_cache_from(p, dialect))
        .unwrap_or_default();

    let mut path_dirs_lazy = precollected_path_dirs;
    let mut probe_root = |exe: &str, cached_resolved: Option<&Path>| {
        let dirs = path_dirs_lazy.get_or_insert_with(collect_session_path_dirs);
        if let Some(resolved) = resolve_executable_in_dirs(exe, dirs) {
            if let Some((fp, _)) = fingerprint_executable_with_nanos(&resolved) {
                return Some((resolved, fp));
            }
        }
        let resolved = cached_resolved.filter(|p| is_safe_resolved_exe_path(p))?;
        let (fp, _) = fingerprint_executable_with_nanos(resolved)?;
        Some((resolved.to_path_buf(), fp))
    };

    let mut cached_hit: Option<Vec<Entry>> = None;
    let mut probed_root_cache: Option<Option<(PathBuf, (u64, u64))>> = None;
    if let Some(cached) = cache.get(&key) {
        let is_fresh = match cached.exe_fingerprint {
            None => true,
            Some(saved_fp) => {
                let probed = probe_root(chain_refs[0], cached.resolved_exe.as_deref());
                let matched = probed.as_ref().is_some_and(|(_, fp)| *fp == saved_fp);
                probed_root_cache = Some(probed);
                matched
            }
        };
        if is_fresh {
            cached_hit = Some(cached.entries.clone());
        } else {
            cache.remove(&key);
        }
    }

    let mut entries = if let Some(hit) = cached_hit {
        hit
    } else if is_safe_exe_token(root_tok) {
        let outcome = introspect_cli_chain_with_fallbacks(
            &chain_refs,
            dialect,
            carapace_enabled,
            man_enabled,
            runner,
        );
        if !outcome.timed_out
            && has_discovered_cli_entries(chain_refs.len(), chain_refs[0], &outcome.entries)
        {
            if let Some(path) = cache_path {
                let probed = probed_root_cache.unwrap_or_else(|| probe_root(chain_refs[0], None));
                let (resolved_exe, exe_fingerprint) = match probed {
                    Some((p, fp)) => (Some(p), Some(fp)),
                    None => (None, None),
                };
                let modified_nanos = resolved_exe
                    .as_deref()
                    .and_then(|p| fingerprint_executable_with_nanos(p).map(|(_, n)| n));
                cache.insert(
                    key,
                    CachedChainEntry {
                        resolved_exe,
                        exe_fingerprint,
                        modified_nanos,
                        entries: outcome.entries.clone(),
                        verified: true,
                    },
                );
                save_cli_disk_cache_to(path, dialect, &cache);
            }
        }
        outcome.entries
    } else {
        Vec::new()
    };

    if let Some(dir) = project_dir {
        merge_task_entries_front(
            &mut entries,
            project_task_entries_for_chain(dir, &chain_refs),
        );
    }

    Ok(InspectReport {
        dialect: dialect_cache_tag(dialect).to_string(),
        chain,
        command,
        entries,
    })
}

/// Synchronously inspects a command or subcommand chain against the Command Catalog,
/// persisted CLI introspection cache, and live `--help`/`-h`/carapace/`man` introspection.
pub fn inspect_command_chain(
    dialect: ShellDialect,
    runtime_ctx: &RuntimeContext,
    raw_chain: &[String],
) -> anyhow::Result<InspectReport> {
    let _ = parse_inspect_chain(raw_chain)?;
    let catalog = load_catalog(dialect, runtime_ctx);
    let timeout = load_user_config().effective_introspect_timeout();
    let cache_path = cli_cache_path_for(dialect);
    let path_dirs = collect_session_path_dirs();
    let carapace_enabled = is_carapace_installed_in(&path_dirs);
    let man_enabled = is_man_fallback_enabled_in(&path_dirs);
    let project_dir = std::env::current_dir().ok();
    let runner = default_command_runner(Arc::clone(&path_dirs), timeout);
    let ps_help_roots = if dialect.is_powershell() {
        collect_ps_help_roots()
    } else {
        Vec::new()
    };
    inspect_command_chain_with_outcomes(
        dialect,
        &catalog,
        raw_chain,
        Some(&cache_path),
        carapace_enabled,
        man_enabled,
        project_dir.as_deref(),
        Some(path_dirs),
        &ps_help_roots,
        &*runner,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    #[test]
    fn test_cli_introspector_cache_miss_background_poll_and_persistence() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp_path = env::temp_dir().join(format!(
            "zpane_test_cli_cache_{}_{}.json",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = fs::remove_file(&temp_path);

        let call_count = Arc::new(AtomicUsize::new(0));
        let call_count_runner = Arc::clone(&call_count);

        let mut introspector = CliIntrospector::with_runner(
            ShellDialect::Posix,
            Some(temp_path.clone()),
            move |exe, args| {
                call_count_runner.fetch_add(1, Ordering::SeqCst);
                match (exe.to_ascii_lowercase().as_str(), args) {
                    ("cargo", ["--help"]) => Some(
                        "\
Usage: cargo [OPTIONS] [COMMAND]

Commands:
  build    Compile the current package
  test     Execute all unit and integration tests

Options:
  -V, --version    Print version info and exit
  -h, --help       Print help
"
                        .to_string(),
                    ),
                    ("cargo", ["build", "--help"]) => Some(
                        "\
Usage: cargo build [OPTIONS]

Options:
  -r, --release          Build artifacts in release mode, with optimizations
      --target <TRIPLE>  Build for the target triple
"
                        .to_string(),
                    ),
                    _ => None,
                }
            },
        );

        assert!(!introspector.dirty);
        assert!(!introspector.flush(), "Clean cache must not write to disk");
        assert!(!temp_path.exists());

        // 1. First query for top-level command is a cache miss returning a Loading placeholder
        let miss = introspector.query(&["cargo"]);
        assert_eq!(miss.len(), 1);
        assert!(miss[0].is_loading());
        assert!(miss[0].is_placeholder());

        // Duplicate query while in-flight remains deduplicated
        let miss_dup = introspector.query(&["CARGO"]);
        assert_eq!(miss_dup.len(), 1);
        assert!(miss_dup[0].is_loading());

        // 2. Poll drains background worker completion and marks cache dirty
        assert!(introspector.poll_blocking());
        assert!(introspector.dirty);
        assert!(
            !introspector.poll_blocking(),
            "Second poll with no pending jobs returns false"
        );
        assert_eq!(call_count.load(Ordering::SeqCst), 1);

        // 3. Subsequent queries (regardless of casing) hit the populated cache
        let cached = introspector.query(&["Cargo"]);
        let texts: Vec<&str> = cached.iter().map(|i| i.text.as_str()).collect();
        assert!(texts.contains(&"build"));
        assert!(texts.contains(&"test"));
        assert!(texts.contains(&"--version"));

        // 4. Subcommand chain query (`cargo build`)
        let sub_miss = introspector.query(&["cargo", "build"]);
        assert_eq!(sub_miss.len(), 1);
        assert!(sub_miss[0].is_loading());

        assert!(introspector.poll_blocking());
        let sub_cached = introspector.query(&["CARGO", "BUILD"]);
        let sub_texts: Vec<&str> = sub_cached.iter().map(|i| i.text.as_str()).collect();
        assert!(sub_texts.contains(&"--release"));
        assert!(sub_texts.contains(&"--target"));
        assert!(
            sub_texts.contains(&"$PWD"),
            "Subcommand level appends dialect common variables"
        );

        // 5. Flush writes to disk once and clears dirty flag
        assert!(introspector.flush());
        assert!(!introspector.dirty);
        assert!(temp_path.exists());
        assert!(!introspector.flush());

        // 6. New introspector loads persisted cache from disk without invoking command runner
        let mut reloaded = CliIntrospector::with_runner(
            ShellDialect::Posix,
            Some(temp_path.clone()),
            |_exe, _args| {
                panic!("Reloaded cache should satisfy queries without invoking runner");
            },
        );
        let from_disk = reloaded.query(&["cargo", "build"]);
        assert!(from_disk.iter().any(|i| i.text == "--release"));

        let _ = fs::remove_file(&temp_path);
    }

    #[test]
    fn test_cli_introspector_help_to_short_h_fallback_and_git_short_h() {
        use std::sync::Mutex;
        type RecordedCalls = Arc<Mutex<Vec<(String, Vec<String>)>>>;

        let calls: RecordedCalls = Arc::new(Mutex::new(Vec::new()));
        let calls_runner = Arc::clone(&calls);

        let mut introspector =
            CliIntrospector::with_runner(ShellDialect::Posix, None, move |exe, args| {
                calls_runner.lock().unwrap().push((
                    exe.to_string(),
                    args.iter().map(|s| (*s).to_string()).collect(),
                ));

                match (exe, args) {
                    // Simulates a tool where `--help` fails with a short error and `-h` succeeds
                    ("legacytool", ["--help"]) => Some("unknown option".to_string()),
                    ("legacytool", ["-h"]) => Some(
                        "\
Options:
  -v, --verbose    Enable verbose output
  -f, --file <F>   Specify input file
"
                        .to_string(),
                    ),
                    // Git must query `-h` directly without trying `--help`
                    ("git", ["-h"]) => Some(
                        "\
start a working area
   clone      Clone a repository into a new directory
   init       Create an empty Git repository
"
                        .to_string(),
                    ),
                    _ => None,
                }
            });

        assert!(introspector.query(&["legacytool"])[0].is_loading());
        assert!(introspector.query(&["git"])[0].is_loading());
        assert!(introspector.poll_blocking());

        let legacy_items = introspector.query(&["legacytool"]);
        let legacy_texts: Vec<&str> = legacy_items.iter().map(|i| i.text.as_str()).collect();
        assert!(legacy_texts.contains(&"--verbose"));
        assert!(legacy_texts.contains(&"--file"));

        let git_items = introspector.query(&["git"]);
        let git_texts: Vec<&str> = git_items.iter().map(|i| i.text.as_str()).collect();
        assert!(git_texts.contains(&"clone"));
        assert!(git_texts.contains(&"init"));

        let recorded = calls.lock().unwrap();
        assert!(
            recorded.contains(&("legacytool".to_string(), vec!["--help".to_string()])),
            "legacytool should try --help first"
        );
        assert!(
            recorded.contains(&("legacytool".to_string(), vec!["-h".to_string()])),
            "legacytool should fall back to -h when --help output is too short"
        );
        assert!(
            recorded.contains(&("git".to_string(), vec!["-h".to_string()])),
            "git should use -h directly"
        );
        assert!(
            !recorded.contains(&("git".to_string(), vec!["--help".to_string()])),
            "git must never invoke --help"
        );
    }

    #[test]
    fn test_canonical_priority_tools_and_warm_cache_key_matching() {
        assert!(
            PRIORITY_CLI_TOOLS.contains(&"gh"),
            "Canonical priority tool list must include gh"
        );
        assert!(PRIORITY_CLI_TOOLS.contains(&"git"));
        assert!(PRIORITY_CLI_TOOLS.contains(&"cargo"));

        let col1_entries = vec![
            Entry::new("Git", "Git", EntryKind::Cli, "/usr/bin/git"),
            Entry::new("gh", "gh", EntryKind::Cli, "/usr/bin/gh"),
            Entry::new(
                "unlisted-cli",
                "unlisted-cli",
                EntryKind::Cli,
                "/usr/bin/unlisted-cli",
            ),
        ];

        let mut introspector = CliIntrospector::build(
            ShellDialect::Posix,
            HashMap::new(),
            None,
            Arc::new(
                |exe: &str, _args: &[&str]| match exe.to_ascii_lowercase().as_str() {
                    "git" => Some(
                        "\
start a working area
   clone      Clone a repository into a new directory
"
                        .to_string(),
                    ),
                    "gh" => Some(
                        "\
CORE COMMANDS
  pr:            Manage pull requests
  issue:         Manage issues
"
                        .to_string(),
                    ),
                    _ => panic!("Unexpected non-priority tool warmed: {exe}"),
                },
            ),
            false,
            None,
        );

        assert!(
            introspector.req_tx.is_none(),
            "Synchronous warm builder must not spawn a background worker thread"
        );

        let warmed = introspector.warm_priority_tools(&col1_entries);
        assert_eq!(warmed, 2);
        assert!(introspector.dirty);

        // Interactive queries using any casing hit the warmed cache immediately (no Loading state)
        let git_entries = introspector.query(&["git"]);
        assert!(git_entries.iter().all(|i| !i.is_loading()));
        assert!(git_entries.iter().any(|i| i.text == "clone"));

        let git_upper = introspector.query(&["GIT"]);
        assert!(git_upper.iter().any(|i| i.text == "clone"));

        let gh_entries = introspector.query(&["gh"]);
        assert!(gh_entries.iter().all(|i| !i.is_loading()));
        assert!(gh_entries.iter().any(|i| i.text == "pr"));
        assert!(gh_entries.iter().any(|i| i.text == "issue"));

        assert_eq!(
            CliIntrospector::chain_key(&["Git", "Commit"]),
            "git::commit"
        );
    }

    #[test]
    fn test_curated_priority_cli_tools_and_config_aware_warm_merges_and_excludes() {
        // Personal aliases must not appear in the universal default PRIORITY_CLI_TOOLS
        for personal in [
            "fkill", "fgs", "fscoop", "pkr", "pki", "pku", "ep", "mkcd", "ports", "myip",
            "extract", "reload", "z", "zi",
        ] {
            assert!(
                !PRIORITY_CLI_TOOLS.contains(&personal),
                "Personal alias '{personal}' must not be in default PRIORITY_CLI_TOOLS"
            );
        }
        for standard in ["git", "gh", "cargo", "docker", "python", "node"] {
            assert!(
                PRIORITY_CLI_TOOLS.contains(&standard),
                "Standard CLI '{standard}' should remain in default PRIORITY_CLI_TOOLS"
            );
        }

        let nonce = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let cache_path = env::temp_dir().join(format!(
            "zpane_test_warm_cfg_{}_{nonce}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&cache_path);

        let user_cfg = UserConfig {
            priority_tools: vec![
                "mycustom".to_string(),
                "gh".to_string(), // overlaps with default; should dedup
                "blockedcustom".to_string(),
            ],
            disabled_tools: vec!["GIT".to_string(), "blockedcustom".to_string()],
            ..UserConfig::default()
        };

        let col1_entries = vec![
            Entry::new("git", "git", EntryKind::Cli, "/usr/bin/git"),
            Entry::new("gh", "gh", EntryKind::Cli, "/usr/bin/gh"),
            Entry::new("mycustom", "mycustom", EntryKind::Cli, "/usr/bin/mycustom"),
            Entry::new(
                "blockedcustom",
                "blockedcustom",
                EntryKind::Cli,
                "/usr/bin/blockedcustom",
            ),
            Entry::new("unlisted", "unlisted", EntryKind::Cli, "/usr/bin/unlisted"),
        ];

        let warmed_tools = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let warmed_ref = Arc::clone(&warmed_tools);

        let mut introspector = CliIntrospector::build(
            ShellDialect::Posix,
            HashMap::new(),
            Some(cache_path.clone()),
            Arc::new(move |exe: &str, _args: &[&str]| {
                warmed_ref.lock().unwrap().push(exe.to_ascii_lowercase());
                match exe.to_ascii_lowercase().as_str() {
                    "mycustom" => Some("Commands:\n  deploy    Deploy app\n".to_string()),
                    "gh" => Some("CORE COMMANDS\n  pr:    Manage PRs\n".to_string()),
                    other => panic!("Disabled or non-priority tool must not be warmed: {other}"),
                }
            }),
            false,
            None,
        );

        // Verify user priority tools are ordered ahead of universal defaults, deduplicated, and disabled excluded
        assert_eq!(
            CliIntrospector::select_warm_priority_tools(&col1_entries, &user_cfg),
            vec!["mycustom", "gh"]
        );

        let warmed = introspector.warm_priority_tools_with_config(&col1_entries, &user_cfg);
        assert_eq!(warmed, 2);
        assert!(introspector.flush());

        let mut called = warmed_tools.lock().unwrap().clone();
        called.sort();
        assert_eq!(called, vec!["gh".to_string(), "mycustom".to_string()]);

        // Verify persisted cache has mycustom and gh, and neither git nor blockedcustom
        let mut reloaded = CliIntrospector::with_runner(
            ShellDialect::Posix,
            Some(cache_path.clone()),
            |exe, _| panic!("warmed cache should satisfy query without runner: {exe}"),
        );
        assert!(reloaded
            .query(&["mycustom"])
            .iter()
            .any(|e| e.text == "deploy"));
        assert!(reloaded.query(&["gh"]).iter().any(|e| e.text == "pr"));

        let _ = fs::remove_file(&cache_path);
    }

    #[test]
    fn test_empty_chain_query_and_poll_updates_catalog_reload() {
        let (tx, rx) = mpsc::channel();
        let mut introspector = CliIntrospector::build(
            ShellDialect::PowerShell,
            HashMap::new(),
            None,
            Arc::new(|_, _| None),
            false,
            Some(rx),
        );
        assert!(introspector.query(&[]).is_empty());

        let empty_poll = introspector.poll_updates();
        assert!(!empty_poll.any());

        tx.send(vec![Entry::new(
            "Get-Process",
            "Get-Process",
            EntryKind::Cmdlet,
            "Module",
        )])
        .unwrap();

        let loaded = introspector.poll_updates();
        assert!(!loaded.introspected);
        assert!(loaded.any());
        let catalog = loaded.catalog_reloaded.expect("reloaded catalog");
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0].text, "Get-Process");

        // Second poll after channel consumption returns no update
        assert!(!introspector.poll_updates().any());
    }

    #[test]
    fn test_carapace_bridge_fallback_when_help_empty_and_skipped_when_help_succeeds() {
        use std::sync::Mutex;

        let calls = Arc::new(Mutex::new(Vec::<(String, Vec<String>)>::new()));
        let calls_ref = Arc::clone(&calls);

        let mut introspector = CliIntrospector::with_runner_and_carapace(
            ShellDialect::Posix,
            None,
            true,
            move |exe, args| {
                calls_ref.lock().unwrap().push((
                    exe.to_string(),
                    args.iter().map(|s| (*s).to_string()).collect(),
                ));
                match (exe, args) {
                    ("carapace", ["fd", "export", "fd", ""]) => Some(
                        r#"{
  "version": "1.0.0",
  "nospace": "=",
  "values": [
    { "value": "--extension=", "display": "-e, --extension=", "description": "Filter by file extension", "tag": "flags" },
    { "value": "--hidden", "description": "Search hidden files", "tag": "flags" },
    { "value": "src/", "description": "Source directory", "tag": "directories" },
    { "value": "build", "description": "Build command", "tag": "commands" }
  ]
}"#
                        .to_string(),
                    ),
                    ("git", ["-h"]) => Some(
                        "\
start a working area
   clone      Clone a repository
"
                        .to_string(),
                    ),
                    _ => None,
                }
            },
        );

        // 1. Tool with empty --help/-h falls back to carapace export
        let _ = introspector.query(&["fd"]);
        assert!(introspector.poll_blocking());
        let fd_entries = introspector.query(&["fd"]);
        let ext = fd_entries
            .iter()
            .find(|e| e.text == "--extension=")
            .expect("--extension= from carapace");
        assert_eq!(ext.kind, EntryKind::Param);
        assert_eq!(ext.label, "-e, --extension=");

        let hidden = fd_entries
            .iter()
            .find(|e| e.text == "--hidden")
            .expect("--hidden from carapace");
        assert_eq!(hidden.kind, EntryKind::Flag);

        let dir_entry = fd_entries
            .iter()
            .find(|e| e.text == "src/")
            .expect("src/ path from carapace");
        assert_eq!(dir_entry.kind, EntryKind::Path);

        let cmd_entry = fd_entries
            .iter()
            .find(|e| e.text == "build")
            .expect("build subcmd from carapace");
        assert_eq!(cmd_entry.kind, EntryKind::Subcmd);

        // 2. Tool with working primary help does NOT invoke carapace
        let _ = introspector.query(&["git"]);
        assert!(introspector.poll_blocking());
        let recorded = calls.lock().unwrap();
        assert!(recorded
            .iter()
            .any(|(exe, args)| exe == "carapace" && args == &["fd", "export", "fd", ""]));
        assert!(!recorded.iter().any(
            |(exe, args)| exe == "carapace" && args.first().map(String::as_str) == Some("git")
        ));
    }

    #[test]
    fn test_subcommand_merges_carapace_dynamic_values_when_help_has_only_flags() {
        let mut introspector = CliIntrospector::with_runner_and_carapace(
            ShellDialect::Posix,
            None,
            true,
            |exe, args| match (exe, args) {
                ("docker", ["exec", "--help"]) => Some(
                    "\
Options:
  -i, --interactive    Keep STDIN open
  -t, --tty            Allocate a pseudo-TTY
"
                    .to_string(),
                ),
                ("carapace", ["docker", "export", "docker", "exec", ""]) => Some(
                    r#"{
  "values": [
    { "value": "web-api", "description": "Running container", "tag": "containers" },
    { "value": "--detach", "description": "Detached mode", "tag": "flags" }
  ]
}"#
                    .to_string(),
                ),
                _ => None,
            },
        );

        let _ = introspector.query(&["docker", "exec"]);
        assert!(introspector.poll_blocking());
        let entries = introspector.query(&["docker", "exec"]);
        let texts: Vec<&str> = entries.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(texts[0], "web-api");
        assert!(texts.contains(&"--interactive"));
        assert!(texts.contains(&"--detach"));
    }

    #[test]
    fn test_invalidate_command_and_cache_freshness_rejects_stale_records() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp_path = env::temp_dir().join(format!(
            "zpane_test_fresh_cache_{}_{}.json",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = fs::remove_file(&temp_path);

        // 1. Write stale schema_version, mismatched dialect, missing binary, and mismatched exe_fingerprint records
        let mut raw_records = HashMap::new();
        raw_records.insert(
            "stale_ver".to_string(),
            CachedChainRecord {
                schema_version: CLI_CACHE_SCHEMA_VERSION - 1,
                dialect: Some("posix".to_string()),
                resolved_exe: None,
                exe_fingerprint: Some((100, 200)),
                modified_nanos: None,
                entries: vec![Entry::new("old", "old", EntryKind::Subcmd, "")],
            },
        );
        raw_records.insert(
            "wrong_dialect".to_string(),
            CachedChainRecord {
                schema_version: CLI_CACHE_SCHEMA_VERSION,
                dialect: Some("pwsh".to_string()),
                resolved_exe: None,
                exe_fingerprint: Some((555, 999)),
                modified_nanos: None,
                entries: vec![Entry::new("$env:TEMP", "$env:TEMP", EntryKind::Var, "")],
            },
        );
        raw_records.insert(
            "uninstalled_bin".to_string(),
            CachedChainRecord {
                schema_version: CLI_CACHE_SCHEMA_VERSION,
                dialect: Some("posix".to_string()),
                resolved_exe: Some(PathBuf::from("/fake/bin/uninstalled_bin")),
                exe_fingerprint: Some((100, 200)),
                modified_nanos: None,
                entries: vec![Entry::new("gone", "gone", EntryKind::Subcmd, "")],
            },
        );
        raw_records.insert(
            "upgraded_bin".to_string(),
            CachedChainRecord {
                schema_version: CLI_CACHE_SCHEMA_VERSION,
                dialect: Some("posix".to_string()),
                resolved_exe: Some(PathBuf::from("/fake/bin/upgraded_bin")),
                exe_fingerprint: Some((100, 200)),
                modified_nanos: None,
                entries: vec![Entry::new("old-bin", "old-bin", EntryKind::Subcmd, "")],
            },
        );
        raw_records.insert(
            "fresh_bin::sub".to_string(),
            CachedChainRecord {
                schema_version: CLI_CACHE_SCHEMA_VERSION,
                dialect: Some("posix".to_string()),
                resolved_exe: Some(PathBuf::from("/fake/bin/fresh_bin")),
                exe_fingerprint: Some((555, 999)),
                modified_nanos: None,
                entries: vec![Entry::new("ok", "ok", EntryKind::Subcmd, "")],
            },
        );
        fs::write(&temp_path, serde_json::to_vec(&raw_records).unwrap()).unwrap();

        // Schema version and dialect mismatches are rejected immediately on load (no PATH probes)
        let loaded = load_cli_disk_cache_from(&temp_path, ShellDialect::Posix);
        assert!(!loaded.contains_key("stale_ver"));
        assert!(!loaded.contains_key("wrong_dialect"));
        assert!(loaded.contains_key("fresh_bin::sub"));

        // Missing or upgraded binaries are rejected lazily on query()
        let mut lazy = CliIntrospector::with_runner_and_probe(
            ShellDialect::Posix,
            Some(temp_path.clone()),
            |exe, _| match exe {
                "upgraded_bin" => Some((PathBuf::from("/fake/bin/upgraded_bin"), (101, 200))),
                "fresh_bin" => Some((PathBuf::from("/fake/bin/fresh_bin"), (555, 999))),
                _ => None,
            },
            |_exe, _args| None,
        );
        assert!(lazy.query(&["stale_ver"])[0].is_loading());
        assert!(lazy.query(&["wrong_dialect"])[0].is_loading());
        assert!(lazy.query(&["uninstalled_bin"])[0].is_loading());
        assert!(lazy.query(&["upgraded_bin"])[0].is_loading());
        assert!(lazy
            .query(&["fresh_bin", "sub"])
            .iter()
            .any(|e| e.text == "ok"));
        let _ = fs::remove_file(&temp_path);

        // 2. invalidate_command drops root and subcommand chains and triggers re-introspection
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let mut introspector =
            CliIntrospector::with_runner(ShellDialect::Posix, None, move |exe, args| {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                match (exe, args) {
                    ("cargo", ["--help"]) => {
                        Some("Commands:\n  build    Compile package\n".to_string())
                    }
                    ("cargo", ["build", "--help"]) => {
                        Some("Options:\n  --release    Release build\n".to_string())
                    }
                    ("other", ["--help"]) => Some("Options:\n  --flag    Other\n".to_string()),
                    _ => None,
                }
            });

        let _ = introspector.query(&["cargo"]);
        let _ = introspector.query(&["cargo", "build"]);
        let _ = introspector.query(&["other"]);
        assert!(introspector.poll_blocking());
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        introspector.invalidate_command("cargo");
        assert!(introspector
            .query(&["other"])
            .iter()
            .any(|e| e.text == "--flag"));
        assert!(introspector.query(&["cargo"])[0].is_loading());
        assert!(introspector.query(&["cargo", "build"])[0].is_loading());
        assert!(introspector.poll_blocking());
        assert_eq!(calls.load(Ordering::SeqCst), 5);
    }

    #[test]
    fn test_invalidate_command_discards_inflight_stale_response() {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = std::sync::Mutex::new(release_rx);
        let call_num = std::sync::atomic::AtomicUsize::new(0);

        let mut introspector =
            CliIntrospector::with_runner(ShellDialect::Posix, None, move |_exe, _args| {
                let idx = call_num.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if idx == 0 {
                    let _ = entered_tx.send(());
                    let _ = release_rx.lock().unwrap().recv();
                    Some("Options:\n  --stale-flag    Old version\n".to_string())
                } else {
                    Some("Options:\n  --fresh-flag    New version\n".to_string())
                }
            });

        assert!(introspector.query(&["tool"])[0].is_loading());
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        introspector.invalidate_command("tool");
        let _ = release_tx.send(());

        // Allow worker to send the stale response and ensure poll rejects it
        for _ in 0..20 {
            let poll = introspector.poll_updates();
            assert!(!poll.introspected, "Stale response must not be recorded");
            thread::sleep(Duration::from_millis(5));
        }

        // Re-querying triggers generation 1 and returns fresh entries
        assert!(introspector.query(&["tool"])[0].is_loading());
        assert!(introspector.poll_blocking());
        let fresh = introspector.query(&["tool"]);
        assert!(fresh.iter().any(|e| e.text == "--fresh-flag"));
        assert!(!fresh.iter().any(|e| e.text == "--stale-flag"));
    }

    #[test]
    fn test_long_help_error_falls_back_to_short_h_and_carapace_dedups_aliases() {
        use std::sync::Mutex;

        let calls = Arc::new(Mutex::new(Vec::<(String, Vec<String>)>::new()));
        let calls_ref = Arc::clone(&calls);

        let mut introspector = CliIntrospector::with_runner_and_carapace(
            ShellDialect::Posix,
            None,
            true,
            move |exe, args| {
                calls_ref.lock().unwrap().push((
                    exe.to_string(),
                    args.iter().map(|s| (*s).to_string()).collect(),
                ));
                match (exe, args) {
                    ("errtool", ["--help"]) => Some(
                        "Error: unrecognized long option '--help'. Try 'errtool -h' for usage."
                            .to_string(),
                    ),
                    ("errtool", ["-h"]) => {
                        Some("Options:\n  -v, --verbose    Enable verbose logs\n".to_string())
                    }
                    ("git.exe", ["-h"]) => {
                        Some("start a working area\n   clone   Clone repo\n".to_string())
                    }
                    ("docker", ["exec", "--help"]) => {
                        Some("Options:\n  -i, --interactive    Keep STDIN open\n".to_string())
                    }
                    ("carapace", ["docker", "export", "docker", "exec", ""]) => Some(
                        r#"{
  "values": [
    { "value": "web", "description": "Container", "tag": "containers" },
    { "value": "-i", "description": "Duplicate short", "tag": "flags" },
    { "value": "-d", "description": "Detached", "tag": "flags" }
  ]
}"#
                        .to_string(),
                    ),
                    _ => None,
                }
            },
        );

        let _ = introspector.query(&["errtool"]);
        let _ = introspector.query(&["git.exe"]);
        let _ = introspector.query(&["docker", "exec"]);
        assert!(introspector.poll_blocking());

        assert!(introspector
            .query(&["errtool"])
            .iter()
            .any(|e| e.text == "--verbose"));
        assert!(introspector
            .query(&["git.exe"])
            .iter()
            .any(|e| e.text == "clone"));

        let docker_entries = introspector.query(&["docker", "exec"]);
        let docker_texts: Vec<&str> = docker_entries.iter().map(|e| e.text.as_str()).collect();
        assert!(docker_texts.contains(&"web"));
        assert!(docker_texts.contains(&"--interactive"));
        assert!(docker_texts.contains(&"-d"));
        assert!(!docker_texts.contains(&"-i"));

        let recorded = calls.lock().unwrap();
        assert!(!recorded
            .iter()
            .any(|(exe, args)| exe == "git.exe" && args == &["--help"]));
    }

    #[test]
    fn test_argument_option_and_path_traversal_injection_never_spawns_runner() {
        use std::sync::Mutex;

        let calls = Arc::new(Mutex::new(Vec::<(String, Vec<String>)>::new()));
        let calls_ref = Arc::clone(&calls);

        let mut introspector = CliIntrospector::with_runner_and_carapace(
            ShellDialect::Posix,
            None,
            true,
            move |exe, args| {
                calls_ref.lock().unwrap().push((
                    exe.to_string(),
                    args.iter().map(|s| (*s).to_string()).collect(),
                ));
                Some("Options:\n  --ok    Ok\n".to_string())
            },
        );

        let hostile_chains: &[&[&str]] = &[
            &["-rf"],
            &["--upload-pack=calc"],
            &["git", "--exec-path=/tmp/evil"],
            &["git", "-c"],
            &["cmd", "/c"],
            &["git", "--upload-pack=id"],
            &["./evil"],
            &["../evil"],
            &["sub/evil"],
            &["C:evil.exe"],
            &["git;id"],
            &["git$(whoami)"],
            &["git\n--help"],
            &["git\0evil"],
            &["tool", "../sub"],
            &["a", "b", "c", "d", "e", "f", "g", "h", "i"],
        ];

        for chain in hostile_chains {
            assert!(
                introspector.query(chain).is_empty(),
                "query should reject hostile chain {chain:?}"
            );
            assert!(
                introspect_cli_chain_with(chain, ShellDialect::Posix, true, &|exe, _| {
                    panic!("direct runner invoked for hostile exe: {exe}");
                })
                .is_empty(),
                "introspect_cli_chain_with should reject {chain:?}"
            );
        }

        assert!(!introspector.poll_blocking());
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn test_resolve_executable_blocks_relative_paths_and_reads_bounded_output_and_cache() {
        use std::io::Cursor;

        let nonce = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = env::temp_dir().join(format!(
            "zpane_test_introspect_sec_{}_{nonce}",
            std::process::id()
        ));
        let bin_dir = root.join("zpane");
        fs::create_dir_all(&bin_dir).unwrap();

        #[cfg(windows)]
        let fake_exe_name = "mybin.exe";
        #[cfg(not(windows))]
        let fake_exe_name = "mybin";

        let fake_exe = bin_dir.join(fake_exe_name);
        fs::write(&fake_exe, b"echo ok\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_exe, fs::Permissions::from_mode(0o755)).unwrap();
            let non_exec = bin_dir.join("readme");
            fs::write(&non_exec, b"not exec").unwrap();
            fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(resolve_executable_in_dirs("readme", std::slice::from_ref(&bin_dir)).is_none());
        }

        assert!(resolve_executable_in_dirs("mybin", std::slice::from_ref(&bin_dir)).is_some());
        assert!(resolve_executable_in_dirs("./mybin", std::slice::from_ref(&bin_dir)).is_none());
        assert!(resolve_executable_in_dirs("-mybin", std::slice::from_ref(&bin_dir)).is_none());

        let huge_stream = vec![b'a'; 1_000_000];
        let bounded = read_pipe_bounded(Cursor::new(huge_stream), MAX_CMD_OUTPUT_BYTES);
        assert_eq!(bounded.len(), MAX_CMD_OUTPUT_BYTES);

        // Cache key sanitization + zero-probe load + 0600 save permissions
        let cache_path = bin_dir.join("cli_cache_posix.json");
        let valid_rec = CachedChainRecord {
            schema_version: CLI_CACHE_SCHEMA_VERSION,
            dialect: Some("posix".to_string()),
            resolved_exe: Some(fake_exe.clone()),
            exe_fingerprint: Some((10, 20)),
            modified_nanos: None,
            entries: vec![Entry::new("--help", "--help", EntryKind::Flag, "Help")],
        };
        let poisoned = HashMap::from([
            ("cargo", valid_rec.clone()),
            ("cargo::build", valid_rec.clone()),
            ("-rf", valid_rec.clone()),
            ("../evil", valid_rec.clone()),
            ("git::--exec-path=sh", valid_rec),
        ]);
        fs::write(&cache_path, serde_json::to_vec(&poisoned).unwrap()).unwrap();

        let loaded = load_cli_disk_cache_from(&cache_path, ShellDialect::Posix);
        assert_eq!(loaded.len(), 2);
        assert!(loaded.contains_key("cargo"));
        assert!(loaded.contains_key("cargo::build"));

        save_cli_disk_cache_to(&cache_path, ShellDialect::Posix, &loaded);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(&bin_dir).unwrap().permissions().mode() & 0o777;
            let file_mode = fs::metadata(&cache_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_inspect_command_chain_prepopulated_catalog_and_nested_subcommands() {
        let mut ps_cmd = Entry::new(
            "Get-Process",
            "Get-Process",
            EntryKind::Cmdlet,
            "Module: Microsoft.PowerShell.Management",
        );
        ps_cmd.children = vec![
            Entry::new(
                "-Id",
                "-Id (-PID)",
                EntryKind::Param,
                "[Int32[]] Process ID",
            ),
            Entry::new(
                "-Name",
                "-Name",
                EntryKind::Param,
                "[String[]] Process name",
            ),
        ];

        let mut deploy_sub = Entry::new("deploy", "deploy", EntryKind::Subcmd, "Deploy app");
        deploy_sub.children = vec![Entry::new(
            "--dry-run",
            "--dry-run",
            EntryKind::Flag,
            "Preview changes",
        )];

        let mut mycli = Entry::new("mycli", "mycli", EntryKind::Cli, "My CLI");
        mycli.children = vec![
            deploy_sub,
            Entry::new("status", "status", EntryKind::Subcmd, "Show status"),
        ];

        let mut db_migrate = Entry::new(
            "db:migrate",
            "db:migrate",
            EntryKind::Func,
            "Run DB migrations",
        );
        db_migrate.children = vec![Entry::new(
            "--step",
            "--step",
            EntryKind::Param,
            "Migration step count",
        )];

        let catalog = vec![
            Entry::scope_root("$env:", "$env:Variables", EntryKind::Env, "Env scope"),
            Entry::placeholder("Loading...", EntryKind::Loading, "Loading"),
            Entry::new("git", "git", EntryKind::History, "Recent shell history"),
            Entry::new("git", "git", EntryKind::Cli, "/usr/bin/git"),
            ps_cmd,
            mycli,
            db_migrate,
        ];

        // 1. Pre-populated PowerShell cmdlet matches case-insensitively and skips runner
        let ps_report = inspect_command_chain_with(
            ShellDialect::PowerShell,
            &catalog,
            &["get-process".to_string()],
            None,
            false,
            &|exe, _| panic!("pre-populated cmdlet should not invoke runner: {exe}"),
        )
        .unwrap();
        assert_eq!(ps_report.dialect, "pwsh");
        assert_eq!(ps_report.chain, vec!["get-process"]);
        let cmd = ps_report.command.as_ref().expect("matched root command");
        assert_eq!(cmd.text, "Get-Process");
        assert!(
            cmd.children.is_empty(),
            "command.children must be cleared to avoid duplicating entries"
        );
        let entry_texts: Vec<&str> = ps_report.entries.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(entry_texts, vec!["-Id", "-Name"]);

        // 2. Nested pre-populated subcommand walks children without spawning runner
        let deploy_report = inspect_command_chain_with(
            ShellDialect::Posix,
            &catalog,
            &["mycli".to_string(), "deploy".to_string()],
            None,
            false,
            &|exe, _| panic!("pre-populated nested subcmd should not invoke runner: {exe}"),
        )
        .unwrap();
        assert_eq!(deploy_report.dialect, "posix");
        assert_eq!(deploy_report.chain, vec!["mycli", "deploy"]);
        assert_eq!(deploy_report.entries.len(), 1);
        assert_eq!(deploy_report.entries[0].text, "--dry-run");
        assert!(deploy_report
            .command
            .as_ref()
            .is_some_and(|c| c.children.is_empty() && c.text == "mycli"));

        // 3. Nested subcommand with empty children falls back to CLI introspection
        let status_report = inspect_command_chain_with(
            ShellDialect::Posix,
            &catalog,
            &["mycli".to_string(), "status".to_string()],
            None,
            false,
            &|exe, args| match (exe, args) {
                ("mycli", ["status", "--help"]) => {
                    Some("Options:\n  -v, --verbose    Verbose status\n".to_string())
                }
                _ => None,
            },
        )
        .unwrap();
        assert!(status_report.entries.iter().any(|e| e.text == "--verbose"));

        // 4. Catalog function with ':' (valid shell ident) resolves safely when present
        let fn_report = inspect_command_chain_with(
            ShellDialect::Posix,
            &catalog,
            &["db:migrate".to_string()],
            None,
            false,
            &|exe, _| panic!("catalog func with children should not invoke runner: {exe}"),
        )
        .unwrap();
        assert_eq!(fn_report.entries[0].text, "--step");

        // 5. History entry does not shadow Cli entry with same text
        let git_report = inspect_command_chain_with(
            ShellDialect::Posix,
            &catalog,
            &["git".to_string()],
            None,
            false,
            &|exe, args| match (exe, args) {
                ("git", ["-h"]) => {
                    Some("start a working area\n   clone    Clone repo\n".to_string())
                }
                _ => None,
            },
        )
        .unwrap();
        let git_cmd = git_report.command.as_ref().expect("git matched");
        assert_eq!(git_cmd.kind, EntryKind::Cli);
        assert_eq!(git_cmd.desc, "/usr/bin/git");
        assert!(git_report.entries.iter().any(|e| e.text == "clone"));

        // 6. InspectReport PartialEq / Eq and JSON serialization shape
        assert_eq!(ps_report, ps_report.clone());
        assert_ne!(ps_report, deploy_report);
        let json_val = serde_json::to_value(&ps_report).unwrap();
        assert_eq!(json_val["dialect"], "pwsh");
        assert_eq!(json_val["command"]["children"], serde_json::json!([]));
        assert_eq!(json_val["entries"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn test_inspect_command_chain_tokenization_cache_hit_and_persistence() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let nonce = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let cache_path = env::temp_dir().join(format!(
            "zpane_test_inspect_cache_{}_{nonce}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&cache_path);

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);

        // Single whitespace-delimited string (`--inspect "  cargo   build  "`)
        let r1 = inspect_command_chain_with(
            ShellDialect::Fish,
            &[],
            &["  cargo   build  ".to_string()],
            Some(&cache_path),
            false,
            &move |exe, args| {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                match (exe, args) {
                    ("cargo", ["build", "--help"]) => {
                        Some("Options:\n  -r, --release    Build in release mode\n".to_string())
                    }
                    _ => None,
                }
            },
        )
        .unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(r1.dialect, "fish");
        assert_eq!(r1.chain, vec!["cargo", "build"]);
        assert!(r1.command.is_none());
        assert!(r1.entries.iter().any(|e| e.text == "--release"));
        assert!(cache_path.exists());

        // Multi-token form (`zpane inspect cargo build`) hits disk cache without calling runner
        let r2 = inspect_command_chain_with(
            ShellDialect::Fish,
            &[],
            &["cargo".to_string(), "build".to_string()],
            Some(&cache_path),
            false,
            &|_exe, _args| panic!("disk cache hit should satisfy inspect without spawning runner"),
        )
        .unwrap();
        assert_eq!(r1, r2);

        // Failed / unknown command must not poison disk cache with fallback entries
        let r_unknown = inspect_command_chain_with(
            ShellDialect::Fish,
            &[],
            &["unknown_nonexistent_tool".to_string()],
            Some(&cache_path),
            false,
            &|_exe, _args| None,
        )
        .unwrap();
        assert!(r_unknown.command.is_none());
        assert!(r_unknown
            .entries
            .iter()
            .any(|e| e.text == "--help" && e.desc.contains("unknown_nonexistent_tool")));

        let persisted = load_cli_disk_cache_from(&cache_path, ShellDialect::Fish);
        assert!(persisted.contains_key("cargo::build"));
        assert!(!persisted.contains_key("unknown_nonexistent_tool"));

        let _ = fs::remove_file(&cache_path);
    }

    #[test]
    fn test_inspect_command_chain_pentest_rejects_injection_traversal_bidi_and_oversized() {
        let oversized = "a".repeat(MAX_INSPECT_INPUT_BYTES + 1);
        let oversized_tokens = "a ".repeat(2500);
        let oversized_exe = "b".repeat(261);
        let oversized_sub = "c".repeat(129);

        let hostile_inputs: Vec<Vec<String>> = vec![
            vec![],
            vec!["".to_string()],
            vec!["   ".to_string()],
            vec!["git".to_string(), "".to_string()],
            vec!["-rf".to_string()],
            vec!["--upload-pack=calc".to_string()],
            vec!["git".to_string(), "-c".to_string()],
            vec!["git".to_string(), "--exec-path=/tmp/evil".to_string()],
            vec!["git --upload-pack=calc".to_string()],
            vec!["cmd".to_string(), "/c".to_string()],
            vec!["../evil".to_string()],
            vec!["./evil".to_string()],
            vec!["sub/evil".to_string()],
            vec!["sub\\evil".to_string()],
            vec!["C:evil.exe".to_string()],
            vec!["/usr/../bin/evil".to_string()],
            vec!["\\\\attacker\\share\\evil.exe".to_string()],
            vec!["\\\\?\\unc\\attacker\\share\\evil.exe".to_string()],
            vec!["\\\\?\\GLOBALROOT\\Device\\HarddiskVolume1\\evil.exe".to_string()],
            vec!["\\??\\C:\\evil.exe".to_string()],
            vec!["//attacker/share/evil".to_string()],
            vec!["git".to_string(), "../sub".to_string()],
            vec!["git;id".to_string()],
            vec!["git|sh".to_string()],
            vec!["git&calc".to_string()],
            vec!["git$(whoami)".to_string()],
            vec!["git`id`".to_string()],
            vec!["git>out".to_string()],
            vec!["git%COMSPEC%".to_string()],
            vec!["git\ncommit".to_string()],
            vec!["git\tcommit".to_string()],
            vec!["git\0evil".to_string()],
            vec!["git\x1b[31m".to_string()],
            vec!["git\u{202e}commit".to_string()],
            vec!["git\u{061c}commit".to_string()],
            vec!["git\u{2028}commit".to_string()],
            vec!["git".to_string(), "sub\u{2066}x".to_string()],
            vec![oversized],
            vec![oversized_tokens],
            vec![oversized_exe],
            vec!["git".to_string(), oversized_sub],
            vec![
                "a".into(),
                "b".into(),
                "c".into(),
                "d".into(),
                "e".into(),
                "f".into(),
                "g".into(),
                "h".into(),
                "i".into(),
            ],
        ];

        for raw_chain in &hostile_inputs {
            let err = inspect_command_chain_with(
                ShellDialect::Posix,
                &[],
                raw_chain,
                None,
                true,
                &|exe, _| panic!("hostile inspect input spawned runner for '{exe}'"),
            )
            .unwrap_err();
            let msg = err.to_string();
            assert!(
                !msg.contains('\x1b') && !msg.contains('\0') && !msg.contains('\u{202e}'),
                "error message leaked unsafe control chars for {raw_chain:?}: {msg:?}"
            );
        }
    }

    #[test]
    fn test_man_fallback_extracts_options_only_when_help_and_carapace_yield_nothing() {
        use std::sync::Mutex;

        let calls = Arc::new(Mutex::new(Vec::<(String, Vec<String>)>::new()));
        let calls_ref = Arc::clone(&calls);

        // Includes groff bold/underline backspace overstrikes, Unicode minus, ANSI SGR, and BiDi chars
        let ls_man_fixture = concat!(
            "LS(1)                           User Commands                          LS(1)\n\n",
            "NAME\n",
            "       ls - list directory contents\n\n",
            "SYNOPSIS\n",
            "       ls [-Z] [OPTION]... [FILE]...\n\n",
            "DESCRIPTION\n",
            "       List information about the FILEs.\n\n",
            "       -\x08-a\x08a, -\x08--\x08-a\x08al\x08ll\x08l\n",
            "              do not ignore entries starting with .\x1b[31m\u{202e}\n\n",
            "       \u{2212}w, \u{2212}\u{2212}width=_\x08C_\x08O_\x08L_\x08S\n",
            "              set output width to COLS\n\n",
            "       --color[=WHEN]\n",
            "              color the output WHEN\n\n",
            "       -1     list one file per line\n\n",
            "EXAMPLES\n",
            "       -X     example flag that must be ignored\n\n",
            "AUTHOR\n",
            "       Written by contributors.\n",
        );

        let mut introspector = CliIntrospector::with_runner_and_fallbacks(
            ShellDialect::Posix,
            None,
            true,
            true,
            move |exe, args| {
                calls_ref.lock().unwrap().push((
                    exe.to_string(),
                    args.iter().map(|s| (*s).to_string()).collect(),
                ));
                match (exe, args) {
                    ("bsdls", ["--help"] | ["-h"]) => None,
                    ("carapace", ["bsdls", ..]) => None,
                    ("man", ["bsdls"]) => Some(ls_man_fixture.to_string()),
                    ("helptool", ["--help"]) => {
                        Some("Options:\n  --native    From --help\n".to_string())
                    }
                    ("man", ["helptool"]) => {
                        panic!("man fallback must not run when --help yielded entries")
                    }
                    ("man", ["man"]) => panic!("man fallback must never invoke man on itself"),
                    _ => None,
                }
            },
        );

        let _ = introspector.query(&["bsdls"]);
        let _ = introspector.query(&["helptool"]);
        let _ = introspector.query(&["man"]);
        assert!(introspector.poll_blocking());

        let ls_entries = introspector.query(&["bsdls"]);
        let all_flag = ls_entries
            .iter()
            .find(|e| e.text == "--all")
            .expect("--all from man page");
        assert_eq!(all_flag.kind, EntryKind::Flag);
        assert_eq!(all_flag.aliases, vec!["-a"]);
        assert!(all_flag.desc.contains("do not ignore entries"));
        assert!(!all_flag.desc.contains('\x1b'));
        assert!(!all_flag.desc.contains('\u{202e}'));

        let width_param = ls_entries
            .iter()
            .find(|e| e.text == "--width")
            .expect("--width from Unicode minus man page");
        assert_eq!(width_param.kind, EntryKind::Param);
        assert_eq!(width_param.aliases, vec!["-w"]);

        let color_param = ls_entries
            .iter()
            .find(|e| e.text == "--color")
            .expect("--color from man page");
        assert_eq!(color_param.kind, EntryKind::Param);

        assert!(ls_entries
            .iter()
            .any(|e| e.text == "-1" && e.kind == EntryKind::Flag));
        assert!(
            !ls_entries.iter().any(|e| e.text == "-X" || e.text == "-Z"),
            "SYNOPSIS and EXAMPLES sections must be ignored by man extractor"
        );

        let recorded = calls.lock().unwrap();
        assert!(recorded
            .iter()
            .any(|(exe, args)| exe == "man" && args == &["bsdls"]));
        assert!(!recorded
            .iter()
            .any(|(exe, args)| exe == "man" && args == &["helptool"]));

        // Pre-populated declarative spec in catalog must bypass man fallback entirely
        let mut spec_entry = Entry::new("bsdls", "bsdls", EntryKind::Cli, "Declarative spec");
        spec_entry.children = vec![Entry::new(
            "--from-spec",
            "--from-spec",
            EntryKind::Flag,
            "",
        )];
        let report = inspect_command_chain_with_fallbacks(
            ShellDialect::Posix,
            &[spec_entry],
            &["bsdls".to_string()],
            None,
            true,
            true,
            None,
            &|exe, _| panic!("pre-populated spec must not invoke runner: {exe}"),
        )
        .unwrap();
        assert_eq!(report.entries[0].text, "--from-spec");
    }

    #[test]
    fn test_parse_man_page_options_ignores_error_output_and_enforces_entry_bounds() {
        assert!(parse_man_page_options("No manual entry for nonexistent").is_empty());

        let mut huge_man = String::from("OPTIONS\n");
        for i in 0..700 {
            huge_man.push_str(&format!("       --opt-{i:04}\n              Option {i}\n"));
        }
        let parsed = parse_man_page_options(&huge_man);
        assert_eq!(parsed.len(), MAX_MAN_ENTRIES);
    }

    #[test]
    fn test_introspector_and_inspect_surface_project_tasks_without_polluting_disk_cache() {
        let nonce = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let proj_dir = env::temp_dir().join(format!(
            "zpane_introspect_proj_{}_{nonce}",
            std::process::id()
        ));
        let cache_path = proj_dir.join("cli_cache_posix.json");
        let _ = fs::remove_dir_all(&proj_dir);
        fs::create_dir_all(&proj_dir).unwrap();

        fs::write(
            proj_dir.join("justfile"),
            "# Build project\nbuild:\n    cargo build\n",
        )
        .unwrap();
        fs::write(
            proj_dir.join("Makefile"),
            "all: ## Build all targets\n\techo all\n",
        )
        .unwrap();
        fs::write(
            proj_dir.join("package.json"),
            r#"{"scripts":{"dev":"vite","test":"vitest"}}"#,
        )
        .unwrap();
        fs::write(
            proj_dir.join("mise.toml"),
            "[tasks.check]\ndescription = \"Run CI checks\"\nrun = \"cargo test\"\n",
        )
        .unwrap();

        let mut introspector = CliIntrospector::with_runner_and_project_dir(
            ShellDialect::Posix,
            Some(cache_path.clone()),
            proj_dir.clone(),
            |exe, args| match (exe, args) {
                ("just", ["--help"]) => {
                    Some("Options:\n  --list    List available recipes\n".to_string())
                }
                ("npm", ["run", "--help"]) => {
                    Some("Options:\n  --if-present    Ignore missing scripts\n".to_string())
                }
                _ => None,
            },
        );

        let _ = introspector.query(&["just"]);
        let _ = introspector.query(&["npm", "run"]);
        assert!(introspector.poll_blocking());

        let just_entries = introspector.query(&["just"]);
        assert_eq!(just_entries[0].text, "build");
        assert!(just_entries.iter().any(|e| e.text == "--list"));

        let npm_run_entries = introspector.query(&["npm", "run"]);
        let npm_texts: Vec<&str> = npm_run_entries.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(npm_texts[0], "dev");
        assert_eq!(npm_texts[1], "test");
        assert!(npm_texts.contains(&"--if-present"));

        // Global disk cache must NOT contain CWD-local project tasks
        assert!(introspector.flush());
        let saved = load_cli_disk_cache_from(&cache_path, ShellDialect::Posix);
        assert!(
            !saved
                .get("just")
                .is_some_and(|v| v.entries.iter().any(|e| e.text == "build")),
            "disk cache must not persist CWD-local justfile recipes"
        );
        assert!(
            !saved
                .get("npm::run")
                .is_some_and(|v| v.entries.iter().any(|e| e.text == "dev")),
            "disk cache must not persist CWD-local package.json scripts"
        );

        // inspect_command_chain_with_fallbacks surfaces project tasks for make, pnpm, bun, mise
        let make_report = inspect_command_chain_with_fallbacks(
            ShellDialect::Posix,
            &[],
            &["make".to_string()],
            None,
            false,
            false,
            Some(&proj_dir),
            &|_, _| None,
        )
        .unwrap();
        assert_eq!(make_report.entries[0].text, "all");

        let pnpm_report = inspect_command_chain_with_fallbacks(
            ShellDialect::Posix,
            &[],
            &["pnpm".to_string()],
            None,
            false,
            false,
            Some(&proj_dir),
            &|_, _| None,
        )
        .unwrap();
        assert!(pnpm_report.entries.iter().any(|e| e.text == "dev"));

        let bun_report = inspect_command_chain_with_fallbacks(
            ShellDialect::Posix,
            &[],
            &["bun".to_string(), "run".to_string()],
            None,
            false,
            false,
            Some(&proj_dir),
            &|_, _| None,
        )
        .unwrap();
        assert_eq!(bun_report.entries[0].text, "dev");

        let mise_report = inspect_command_chain_with_fallbacks(
            ShellDialect::Posix,
            &[],
            &["mise".to_string(), "run".to_string()],
            None,
            false,
            false,
            Some(&proj_dir),
            &|_, _| None,
        )
        .unwrap();
        assert_eq!(mise_report.entries[0].text, "check");

        let _ = fs::remove_dir_all(&proj_dir);
    }

    #[test]
    fn test_lazy_cache_load_and_flush_avoid_eager_path_probes_and_verify_only_queried_root() {
        use std::sync::Mutex;

        let nonce = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let cache_path = env::temp_dir().join(format!(
            "zpane_test_lazy_probe_{}_{nonce}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&cache_path);

        let mut records = HashMap::new();
        for idx in 0..12 {
            records.insert(
                format!("tool_{idx}"),
                CachedChainRecord {
                    schema_version: CLI_CACHE_SCHEMA_VERSION,
                    dialect: Some("posix".to_string()),
                    resolved_exe: Some(PathBuf::from(format!("/fake/bin/tool_{idx}"))),
                    exe_fingerprint: Some((1000 + idx as u64, 500 + idx as u64)),
                    modified_nanos: None,
                    entries: vec![Entry::new(
                        format!("--opt-{idx}"),
                        format!("--opt-{idx}"),
                        EntryKind::Flag,
                        "Cached option",
                    )],
                },
            );
        }
        records.insert(
            "tool_0::sub".to_string(),
            CachedChainRecord {
                schema_version: CLI_CACHE_SCHEMA_VERSION,
                dialect: Some("posix".to_string()),
                resolved_exe: Some(PathBuf::from("/fake/bin/tool_0")),
                exe_fingerprint: Some((1000, 500)),
                modified_nanos: None,
                entries: vec![Entry::new("--sub-opt", "--sub-opt", EntryKind::Flag, "Sub")],
            },
        );
        fs::write(&cache_path, serde_json::to_vec(&records).unwrap()).unwrap();

        let probed = Arc::new(Mutex::new(Vec::<String>::new()));
        let probed_ref = Arc::clone(&probed);

        let mut introspector = CliIntrospector::with_runner_and_probe(
            ShellDialect::Posix,
            Some(cache_path.clone()),
            move |exe, _cached_path| {
                probed_ref.lock().unwrap().push(exe.to_string());
                match exe {
                    "tool_0" => Some((PathBuf::from("/fake/bin/tool_0"), (1000, 500))),
                    "fresh_cmd" => Some((PathBuf::from("/fake/bin/fresh_cmd"), (2000, 777))),
                    other => panic!("Unqueried cached executable must not be probed: {other}"),
                }
            },
            |exe, args| match (exe, args) {
                ("fresh_cmd", ["--help"]) => {
                    Some("Options:\n  --live    Fresh option\n".to_string())
                }
                _ => None,
            },
        );

        // Startup cache load must perform zero executable probes regardless of cached count
        assert!(
            probed.lock().unwrap().is_empty(),
            "startup load must not eagerly probe cached executables"
        );

        // Querying tool_0 lazily probes ONLY tool_0
        let hit = introspector.query(&["tool_0"]);
        assert!(hit.iter().any(|e| e.text == "--opt-0"));
        assert_eq!(*probed.lock().unwrap(), vec!["tool_0".to_string()]);

        // Querying a subcommand of the same root reuses the session verification (0 extra probes)
        let sub_hit = introspector.query(&["tool_0", "sub"]);
        assert!(sub_hit.iter().any(|e| e.text == "--sub-opt"));
        assert_eq!(*probed.lock().unwrap(), vec!["tool_0".to_string()]);

        // Querying an uncached command probes only that command on background introspection
        assert!(introspector.query(&["fresh_cmd"])[0].is_loading());
        assert!(introspector.poll_blocking());
        let probes_before_flush = probed.lock().unwrap().clone();
        assert_eq!(
            probes_before_flush,
            vec!["tool_0".to_string(), "fresh_cmd".to_string()]
        );

        // Exit flush must perform zero per-entry PATH/executable probes
        assert!(introspector.flush());
        assert_eq!(*probed.lock().unwrap(), probes_before_flush);

        let _ = fs::remove_file(&cache_path);
    }

    #[test]
    fn test_lazy_cache_detects_updated_or_removed_binary_on_query_and_persists_resolved_exe() {
        let nonce = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            env::temp_dir().join(format!("zpane_test_lazy_fs_{}_{nonce}", std::process::id()));
        let bin_dir = root.join("bin");
        let cache_path = root.join("cli_cache_posix.json");
        fs::create_dir_all(&bin_dir).unwrap();

        #[cfg(windows)]
        let (alpha_name, beta_name) = ("alpha.exe", "beta.exe");
        #[cfg(not(windows))]
        let (alpha_name, beta_name) = ("alpha", "beta");

        let alpha_path = bin_dir.join(alpha_name);
        let beta_path = bin_dir.join(beta_name);
        fs::write(&alpha_path, b"alpha-v1").unwrap();
        fs::write(&beta_path, b"beta-v1").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&alpha_path, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&beta_path, fs::Permissions::from_mode(0o755)).unwrap();
        }

        // 1. Cold introspection persists resolved_exe and (mtime, len) fingerprint
        let mut first = CliIntrospector::with_runner_and_path_dirs(
            ShellDialect::Posix,
            Some(cache_path.clone()),
            vec![bin_dir.clone()],
            |exe, args| match (exe, args) {
                ("alpha", ["--help"]) => Some("Options:\n  --v1    Alpha v1\n".to_string()),
                ("beta", ["--help"]) => Some("Options:\n  --beta    Beta v1\n".to_string()),
                _ => None,
            },
        );
        let _ = first.query(&["alpha"]);
        let _ = first.query(&["beta"]);
        assert!(first.poll_blocking());
        assert!(first.flush());

        let persisted: HashMap<String, CachedChainRecord> =
            serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
        assert_eq!(
            persisted["alpha"].resolved_exe.as_deref(),
            Some(alpha_path.as_path())
        );
        assert!(persisted["alpha"].exe_fingerprint.is_some());
        assert_eq!(
            persisted["beta"].resolved_exe.as_deref(),
            Some(beta_path.as_path())
        );

        // 2. Update alpha binary on disk (different length guarantees fingerprint change)
        fs::write(&alpha_path, b"alpha-v2-upgraded-binary").unwrap();

        // Reload in a new session: beta stays cached, alpha lazily invalidates on query
        let mut second = CliIntrospector::with_runner_and_path_dirs(
            ShellDialect::Posix,
            Some(cache_path.clone()),
            vec![bin_dir.clone()],
            |exe, args| match (exe, args) {
                ("alpha", ["--help"]) => Some("Options:\n  --v2    Alpha v2\n".to_string()),
                ("beta", _) => panic!("unchanged beta binary must be served from cache"),
                _ => None,
            },
        );
        let beta_cached = second.query(&["beta"]);
        assert!(beta_cached.iter().any(|e| e.text == "--beta"));

        let alpha_stale = second.query(&["alpha"]);
        assert!(
            alpha_stale[0].is_loading(),
            "updated alpha binary must lazily invalidate cached record on query"
        );
        assert!(second.poll_blocking());
        let alpha_fresh = second.query(&["alpha"]);
        assert!(alpha_fresh.iter().any(|e| e.text == "--v2"));
        assert!(!alpha_fresh.iter().any(|e| e.text == "--v1"));
        assert!(second.flush());

        // Direct fs::metadata on stored resolved_exe verifies freshness even with empty PATH dirs
        let mut direct_meta = CliIntrospector::with_runner_and_path_dirs(
            ShellDialect::Posix,
            Some(cache_path.clone()),
            Vec::new(),
            |exe, _| {
                panic!(
                    "direct resolved_exe metadata check should hit cache without PATH scan: {exe}"
                )
            },
        );
        assert!(direct_meta
            .query(&["alpha"])
            .iter()
            .any(|e| e.text == "--v2"));

        // 3. Remove beta from disk and verify lazy invalidation detects uninstalled binary
        fs::remove_file(&beta_path).unwrap();
        let mut third = CliIntrospector::with_runner_and_path_dirs(
            ShellDialect::Posix,
            Some(cache_path.clone()),
            vec![bin_dir.clone()],
            |exe, _| match exe {
                "beta" => None,
                other => panic!("unexpected re-introspection for {other}"),
            },
        );
        assert!(
            third.query(&["beta"])[0].is_loading(),
            "removed binary must invalidate stale cached entry lazily on query"
        );

        // 4. Backward compatibility: legacy v3 record without resolved_exe & hostile UNC resolved_exe
        let mut compat_records: HashMap<String, CachedChainRecord> =
            serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
        compat_records.get_mut("alpha").unwrap().resolved_exe = None;
        fs::write(&cache_path, serde_json::to_vec(&compat_records).unwrap()).unwrap();
        let mut compat = CliIntrospector::with_runner_and_path_dirs(
            ShellDialect::Posix,
            Some(cache_path.clone()),
            vec![bin_dir.clone()],
            |exe, _| {
                panic!("legacy record matching PATH binary must hit cache without runner: {exe}")
            },
        );
        assert!(compat.query(&["alpha"]).iter().any(|e| e.text == "--v2"));

        // Hostile UNC resolved_exe must be stripped safely on load and fall back to session PATH dirs
        compat_records.get_mut("alpha").unwrap().resolved_exe =
            Some(PathBuf::from("\\\\attacker\\share\\alpha.exe"));
        fs::write(&cache_path, serde_json::to_vec(&compat_records).unwrap()).unwrap();
        let loaded_sanitized = load_cli_disk_cache_from(&cache_path, ShellDialect::Posix);
        assert!(loaded_sanitized["alpha"].resolved_exe.is_none());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_transient_timeouts_are_not_persisted_while_genuine_empty_help_and_fallback_recovery_are_cached(
    ) {
        let nonce = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let cache_path = env::temp_dir().join(format!(
            "zpane_test_timeout_cache_{}_{nonce}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&cache_path);

        let mut introspector = CliIntrospector::with_outcome_runner(
            ShellDialect::Posix,
            Some(cache_path.clone()),
            |exe, args| match (exe, args) {
                ("slowtool", ["--help"] | ["-h"]) => CommandRunOutcome::TimedOut,
                ("emptytool", ["--help"] | ["-h"]) => CommandRunOutcome::Output(String::new()),
                ("recovertool", ["--help"]) => CommandRunOutcome::TimedOut,
                ("recovertool", ["-h"]) => CommandRunOutcome::Output(
                    "Options:\n  --fast    Recovered via short -h\n".to_string(),
                ),
                _ => CommandRunOutcome::Output(String::new()),
            },
        );

        // 1. A transient timeout resolves Loading in-session without dirtying or persisting disk cache
        assert!(introspector.query(&["slowtool"])[0].is_loading());
        assert!(introspector.poll_blocking());
        let slow_in_session = introspector.query(&["slowtool"]);
        assert!(slow_in_session.iter().all(|e| !e.is_loading()));
        assert!(
            !introspector.flush(),
            "Transient timeout alone must not mark persistent cache dirty"
        );
        assert!(!cache_path.exists());

        // Explicit invalidate_command clears transient timeout so Ctrl+R retries immediately
        introspector.invalidate_command("slowtool");
        assert!(introspector.query(&["slowtool"])[0].is_loading());
        assert!(introspector.poll_blocking());

        // 2. Genuine empty --help output and -h recovery after --help timeout ARE persisted
        assert!(introspector.query(&["emptytool"])[0].is_loading());
        assert!(introspector.query(&["recovertool"])[0].is_loading());
        assert!(introspector.poll_blocking());
        assert!(introspector.flush());
        assert!(cache_path.exists());

        // 3. Reloading from disk: emptytool & recovertool hit cache, slowtool retries cleanly
        let mut reloaded = CliIntrospector::with_outcome_runner(
            ShellDialect::Posix,
            Some(cache_path.clone()),
            |exe, args| match (exe, args) {
                ("slowtool", ["--help"]) => CommandRunOutcome::Output(
                    "Options:\n  --ready    Now fast enough\n".to_string(),
                ),
                ("emptytool", _) => {
                    panic!("Genuine empty --help result should have been cached on disk")
                }
                ("recovertool", _) => {
                    panic!("Recovered -h result should have been cached on disk")
                }
                _ => CommandRunOutcome::Output(String::new()),
            },
        );
        assert!(reloaded
            .query(&["emptytool"])
            .iter()
            .any(|e| e.text == "--help"));
        assert!(reloaded
            .query(&["recovertool"])
            .iter()
            .any(|e| e.text == "--fast"));
        assert!(
            reloaded.query(&["slowtool"])[0].is_loading(),
            "Timed-out tool must not have been persisted to disk cache"
        );
        assert!(reloaded.poll_blocking());
        assert!(reloaded
            .query(&["slowtool"])
            .iter()
            .any(|e| e.text == "--ready"));

        let _ = fs::remove_file(&cache_path);
    }

    #[test]
    fn test_warm_priority_tools_does_not_cache_timed_out_tools() {
        let nonce = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let cache_path = env::temp_dir().join(format!(
            "zpane_test_warm_timeout_{}_{nonce}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&cache_path);

        let col1_entries = vec![
            Entry::new("git", "git", EntryKind::Cli, "/usr/bin/git"),
            Entry::new("gh", "gh", EntryKind::Cli, "/usr/bin/gh"),
        ];

        let mut introspector = CliIntrospector::build_with_fallbacks(
            ShellDialect::Posix,
            HashMap::new(),
            Some(cache_path.clone()),
            None,
            Arc::new(|exe: &str, _args: &[&str]| match exe {
                "git" => CommandRunOutcome::TimedOut,
                "gh" => {
                    CommandRunOutcome::Output("CORE COMMANDS\n  pr:    Manage PRs\n".to_string())
                }
                _ => CommandRunOutcome::Output(String::new()),
            }),
            noop_exe_probe(),
            false,
            false,
            false,
            None,
        );

        let warmed =
            introspector.warm_priority_tools_with_config(&col1_entries, &UserConfig::default());
        assert_eq!(warmed, 1);
        assert!(introspector.flush());

        let persisted = load_cli_disk_cache_from(&cache_path, ShellDialect::Posix);
        assert!(persisted.contains_key("gh"));
        assert!(!persisted.contains_key("git"));

        let _ = fs::remove_file(&cache_path);
    }

    #[test]
    fn test_lazy_ps_help_lookup_and_inspect_enriches_cmdlet_and_parameter_descriptions() {
        let nonce = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = env::temp_dir().join(format!("zpane_ps_help_it_{}_{nonce}", std::process::id()));
        let help_dir = root.join("Mod").join("en-US");
        fs::create_dir_all(&help_dir).unwrap();
        let maml = r#"<?xml version="1.0" encoding="utf-8"?>
<helpItems schema="maml" xmlns="http://msh">
  <command:command xmlns:maml="http://schemas.microsoft.com/maml/2004/10" xmlns:command="http://schemas.microsoft.com/maml/dev/command/2004/10">
    <command:details>
      <command:name>Get-Widget</command:name>
      <maml:description><maml:para>Retrieves widgets lazily.</maml:para></maml:description>
    </command:details>
    <maml:description><maml:para>Full widget documentation.</maml:para></maml:description>
    <command:parameters>
      <command:parameter>
        <maml:name>Name</maml:name>
        <maml:description><maml:para>Widget filter name.</maml:para></maml:description>
      </command:parameter>
    </command:parameters>
  </command:command>
</helpItems>"#;
        fs::write(help_dir.join("Mod.dll-Help.xml"), maml).unwrap();

        let mut introspector =
            CliIntrospector::with_ps_help_roots(ShellDialect::PowerShell, vec![root.clone()], None);
        // First query queues background MAML lookup and returns Pending immediately
        assert_eq!(
            introspector.query_ps_help("Get-Widget", Some("Mod.dll-Help.xml"), false),
            PsHelpLookup::Pending
        );
        assert!(introspector.poll_blocking_ps_help());
        let cached = match introspector.query_ps_help("Get-Widget", Some("Mod.dll-Help.xml"), false)
        {
            PsHelpLookup::Found(help) => help,
            other => panic!("expected cached MAML help, got {other:?}"),
        };
        assert_eq!(cached.synopsis, "Retrieves widgets lazily.");
        assert_eq!(
            cached.params.get("name").map(String::as_str),
            Some("Widget filter name.")
        );

        // Synchronous inspect enriches both command synopsis and parameter description
        let mut cmd = Entry::new("Get-Widget", "Get-Widget", EntryKind::Cmdlet, "Module: Mod")
            .with_help_file(Some("Mod.dll-Help.xml".to_string()));
        cmd.children = vec![Entry::new(
            "-Name",
            "-Name",
            EntryKind::Param,
            "[String] Parameter -Name",
        )];
        let report = inspect_command_chain_with_ps_help(
            ShellDialect::PowerShell,
            &[cmd],
            &["Get-Widget".to_string()],
            std::slice::from_ref(&root),
        )
        .expect("inspect succeeds");
        let cmd_out = report.command.expect("command metadata");
        assert!(cmd_out.desc.contains("Retrieves widgets lazily."));
        assert!(cmd_out.desc.contains("Full widget documentation."));
        assert_eq!(report.entries[0].desc, "[String] Widget filter name.");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_ps_help_negative_lookup_subprocess_gating_and_cache_invalidation() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let runner_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&runner_calls);
        let runner: Arc<PsHelpRunner> = Arc::new(move |cmd_name: &str| {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            if cmd_name.eq_ignore_ascii_case("Get-Dynamic") {
                Some(
                    r#"{"synopsis":"Dynamic synopsis.","description":"Dynamic details.","params":[]}"#
                        .to_string(),
                )
            } else {
                None
            }
        });

        let mut introspector =
            CliIntrospector::with_ps_help_roots(ShellDialect::PowerShell, Vec::new(), Some(runner));

        // 1. MAML-only lookup (`allow_subprocess = false`) must NOT invoke ps_help_runner
        //    and must NOT set `ps_help_updated = true` on a miss.
        assert_eq!(
            introspector.query_ps_help("Get-Dynamic", None, false),
            PsHelpLookup::Pending
        );
        assert!(
            !introspector.poll_blocking_ps_help(),
            "negative MAML lookup must not report ps_help_updated=true"
        );
        assert_eq!(runner_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            introspector.take_ps_help_misses(),
            vec!["get-dynamic".to_string()]
        );
        assert_eq!(
            introspector.query_ps_help("Get-Dynamic", None, false),
            PsHelpLookup::NotFound
        );

        // 2. Expanding inspector (`allow_subprocess = true`) upgrades MamlMiss to subprocess lookup.
        assert_eq!(
            introspector.query_ps_help("Get-Dynamic", None, true),
            PsHelpLookup::Pending
        );
        assert!(introspector.poll_blocking_ps_help());
        assert_eq!(runner_calls.load(Ordering::SeqCst), 1);
        assert!(matches!(
            introspector.query_ps_help("Get-Dynamic", None, true),
            PsHelpLookup::Found(ref h) if h.synopsis == "Dynamic synopsis."
        ));

        // 3. Subsequent negative lookup after a positive cache hit must STILL return ps_help_updated=false.
        assert_eq!(
            introspector.query_ps_help("Get-Unknown", None, true),
            PsHelpLookup::Pending
        );
        assert!(
            !introspector.poll_blocking_ps_help(),
            "negative lookup must stay false even when ps_help_cache is non-empty"
        );
        assert_eq!(runner_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            introspector.take_ps_help_misses(),
            vec!["get-unknown".to_string()]
        );
        assert_eq!(
            introspector.query_ps_help("Get-Unknown", None, true),
            PsHelpLookup::NotFound
        );

        // 4. clear_ps_help_cache invalidates cached negative and positive entries so Ctrl+R retries.
        introspector.clear_ps_help_cache();
        assert_eq!(
            introspector.query_ps_help("Get-Unknown", None, true),
            PsHelpLookup::Pending
        );
        assert!(!introspector.poll_blocking_ps_help());
        assert_eq!(runner_calls.load(Ordering::SeqCst), 3);
    }

    #[cfg(unix)]
    #[test]
    fn test_run_command_with_timeout_does_not_hang_on_grandchild_holding_pipes() {
        let start = Instant::now();
        let outcome =
            run_command_with_timeout(Path::new("/bin/sh"), &["-c", "(sleep 2) & sleep 2"], 50);
        assert_eq!(outcome, CommandRunOutcome::TimedOut);
        assert!(
            start.elapsed() < Duration::from_millis(800),
            "timeout hung waiting for grandchild pipe: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn test_ps_help_not_found_does_not_downgrade_and_miss_respects_pending_upgrade() {
        let mut introspector =
            CliIntrospector::with_runner(ShellDialect::PowerShell, None, |_, _| None);
        introspector.has_ps_help_runner = true;
        introspector
            .ps_help_pending
            .insert("get-foo".to_string(), true);

        // Earlier MAML miss arriving while an upgraded subprocess request is pending
        assert!(!introspector.record_ps_help(PsHelpResponse {
            cmd_key: "get-foo".to_string(),
            help: None,
            extra_entries: Vec::new(),
            tried_subprocess: false,
            allow_subprocess: false,
            generation: introspector.ps_help_generation,
        }));
        assert!(introspector.take_ps_help_misses().is_empty());

        // Subprocess miss completes and records NotFound
        assert!(!introspector.record_ps_help(PsHelpResponse {
            cmd_key: "get-foo".to_string(),
            help: None,
            extra_entries: Vec::new(),
            tried_subprocess: true,
            allow_subprocess: true,
            generation: introspector.ps_help_generation,
        }));
        assert_eq!(introspector.take_ps_help_misses(), vec!["get-foo"]);
        assert!(matches!(
            introspector.ps_help_cache.get("get-foo"),
            Some(PsHelpCacheEntry::NotFound)
        ));

        // Stale MAML miss must never downgrade NotFound back to MamlMiss
        assert!(!introspector.record_ps_help(PsHelpResponse {
            cmd_key: "get-foo".to_string(),
            help: None,
            extra_entries: Vec::new(),
            tried_subprocess: false,
            allow_subprocess: false,
            generation: introspector.ps_help_generation,
        }));
        assert!(matches!(
            introspector.ps_help_cache.get("get-foo"),
            Some(PsHelpCacheEntry::NotFound)
        ));
    }

    #[test]
    fn test_carapace_basename_dedup_man_depth3_and_cache_cap() {
        let seen_carapace = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_ref = Arc::clone(&seen_carapace);
        let run = move |exe: &str, args: &[&str]| {
            if exe == "carapace" {
                seen_ref.lock().unwrap().push(args.join(" "));
                CommandRunOutcome::Output(
                    r#"{"values":[{"value":"--output=","display":"--output","description":"Out","tag":"flags"},{"value":"--extra","display":"--extra","description":"Extra","tag":"flags"}]}"#.to_string(),
                )
            } else {
                CommandRunOutcome::Output("Options:\n  --output <PATH>  Output path\n".to_string())
            }
        };
        let abs_tool = if cfg!(windows) {
            r"C:\Tools\mytool.exe"
        } else {
            "/usr/bin/mytool"
        };
        let out = introspect_cli_chain_with_fallbacks(
            &[abs_tool, "sub"],
            ShellDialect::Posix,
            true,
            false,
            &run,
        );
        assert_eq!(
            seen_carapace.lock().unwrap().as_slice(),
            &["mytool export mytool sub "]
        );
        assert_eq!(
            out.entries
                .iter()
                .filter(|e| e.text.trim_end_matches('=') == "--output")
                .count(),
            1
        );
        assert!(out.entries.iter().any(|e| e.text == "--extra"));

        assert_eq!(
            man_page_for_chain(&["docker", "compose", "up"]).as_deref(),
            Some("docker-compose-up")
        );
        let man_entries = parse_man_page_options(
            "COMMANDS\n  up    Start containers\nOPTIONS\n  -d    Detached mode\n",
        );
        assert!(man_entries
            .iter()
            .any(|e| e.text == "up" && e.kind == EntryKind::Subcmd));
        assert!(man_entries
            .iter()
            .any(|e| e.text == "-d" && e.kind == EntryKind::Flag));

        let mut big_cache = HashMap::new();
        for i in 0..(MAX_CLI_CACHE_ENTRIES + 50) {
            big_cache.insert(
                format!("cmd_{i}"),
                CachedChainEntry {
                    resolved_exe: None,
                    exe_fingerprint: Some((i as u64, 1)),
                    modified_nanos: None,
                    entries: vec![Entry::new("--x", "--x", EntryKind::Flag, "")],
                    verified: true,
                },
            );
        }
        let temp_dir = env::temp_dir().join(format!("zpane_test_cache_cap_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();
        let cache_file = temp_dir.join("cli_cache_posix.json");
        save_cli_disk_cache_to(&cache_file, ShellDialect::Posix, &big_cache);
        let loaded = load_cli_disk_cache_from(&cache_file, ShellDialect::Posix);
        assert_eq!(loaded.len(), MAX_CLI_CACHE_ENTRIES);
        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_warm_skips_fresh_cached_entries() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let mut introspector = CliIntrospector::with_runner_and_probe(
            ShellDialect::Posix,
            None,
            |exe, _| Some((PathBuf::from(format!("/bin/{exe}")), (42, 100))),
            move |_, _| {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                Some("Options:\n  --help  Show help\n".to_string())
            },
        );
        let tools = vec![Entry::new("git", "git", EntryKind::Cli, "")];
        assert_eq!(introspector.warm_priority_tools(&tools), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(introspector.warm_priority_tools(&tools), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[test]
    fn test_default_exe_probe_prefers_path_order_over_cached_path() {
        use std::os::unix::fs::PermissionsExt;
        let base =
            env::temp_dir().join(format!("zpane_test_exe_probe_order_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let d1 = base.join("d1");
        let d2 = base.join("d2");
        fs::create_dir_all(&d1).unwrap();
        fs::create_dir_all(&d2).unwrap();
        let b1 = d1.join("mybin");
        let b2 = d2.join("mybin");
        fs::write(&b1, b"new").unwrap();
        fs::write(&b2, b"old").unwrap();
        fs::set_permissions(&b1, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&b2, fs::Permissions::from_mode(0o755)).unwrap();
        let probe = default_exe_probe(Arc::from(vec![d1, d2].into_boxed_slice()));
        let (resolved, _) = probe("mybin", Some(&b2)).expect("probe result");
        assert_eq!(resolved, b1);
        let _ = fs::remove_dir_all(&base);
    }
}
