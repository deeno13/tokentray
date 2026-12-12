//! Official Antigravity CLI (`agy`) `/usage` reader, adapted from CodeNotch's Windows port.
//!
//! When the standalone CLI is installed it is the most honest source: it prints the account's own
//! quota without keeping the full IDE running. TokenTray runs the documented headless print
//! `agy --sandbox --print-timeout 30s --print /usage` — a read-only usage print, never an agent
//! turn. The child is created hidden (`CREATE_NO_WINDOW`, `SW_HIDE`, piped stdio) inside a job
//! object that kills all descendants on exit or timeout, and auto-update is disabled for it: an
//! updater is not a usage read and could open a terminal of its own.
//!
//! Output is drained concurrently with a 64 KB bound, stripped of terminal escapes, and parsed
//! defensively. Anything that is not a quota report (an error, an agent reply, a partial print)
//! is an error — never a fabricated 0% quota. Localized family/lane labels are recognised, but
//! no combined total is invented: every reported window is returned as its own `LimitWindow`.

use crate::usage::LimitWindow;
use chrono::TimeZone;
use std::path::{Path, PathBuf};
use std::time::Duration;

const CLI_TIMEOUT: Duration = Duration::from_secs(70);
const MAX_OUTPUT: usize = 65_536;
/// A documented read-only print: sandbox stops tool execution, `--print` is a one-shot answer,
/// and `/usage` asks for quota rows. No prompt, login or agent turn is sent.
const CLI_ARGS: [&str; 5] = ["--sandbox", "--print-timeout", "30s", "--print", "/usage"];

/// Discover the installed official CLI: `%LOCALAPPDATA%\agy\bin\agy.exe` and `PATH` only.
/// The IDE-bundled `~/.gemini/bin/agy.exe` is deliberately not a CLI install: while that IDE is
/// open its local bridge is the source, and TokenTray does not start it just to read a quota.
pub fn find_agy() -> Option<PathBuf> {
    if let Some(local) = dirs::data_local_dir() {
        let candidate = local.join("agy").join("bin").join("agy.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        return find_agy_in(&std::env::split_paths(&path_var).filter(|p| p.is_absolute()).collect::<Vec<_>>());
    }
    None
}

fn find_agy_in(dirs: &[PathBuf]) -> Option<PathBuf> {
    for dir in dirs {
        let candidate = dir.join("agy.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Strips ANSI escape sequences (CSI, OSC, 2-character escapes) and normalizes line endings.
fn sanitize_terminal_output(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek() {
                Some(&'[') => {
                    chars.next();
                    while let Some(&next) = chars.peek() {
                        chars.next();
                        if ('\x40'..='\x7e').contains(&next) {
                            break;
                        }
                    }
                }
                Some(&']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(&next) if ('\x40'..='\x5f').contains(&next) => {
                    chars.next();
                }
                _ => {}
            }
        } else if c == '\r' {
            if chars.peek() != Some(&'\n') {
                out.push('\n');
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq)]
enum Family {
    Gemini,
    Claude,
}

#[derive(Clone, Copy, PartialEq)]
enum Lane {
    FiveHour,
    Weekly,
    Argon,
}

/// Lowercases, folds the accented vowels used in localized labels, and collapses whitespace
/// (the CLI prints both space-separated and tab-separated quota tables).
fn normalize_label(label: &str) -> String {
    label
        .to_lowercase()
        .chars()
        .map(|c| match c {
            'á' | 'à' => 'a',
            'é' | 'è' => 'e',
            'í' | 'ì' => 'i',
            'ó' | 'ò' => 'o',
            'ú' | 'ù' => 'u',
            'ñ' => 'n',
            _ => c,
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The family phrase comes first in a quota row; everything after it names the lane. Argon is
/// the Claude/GPT family's own weekly allowance (the CLI may label its group "Gemini 4 Argon"),
/// so it is assigned to that family even when the group name says Gemini.
fn family_and_lane(raw: &str) -> Option<(Family, Lane)> {
    let label = normalize_label(raw);
    const FAMILIES: [(&str, Family); 10] = [
        ("claude, gpt and argon models", Family::Claude),
        ("claude, gpt y argon models", Family::Claude),
        ("modelos claude, gpt y argon", Family::Claude),
        ("modelos claude, gpt e argon", Family::Claude),
        ("modelos claude y gpt", Family::Claude),
        ("claude and gpt models", Family::Claude),
        ("claude and gpt", Family::Claude),
        ("gemini models", Family::Gemini),
        ("modelos gemini", Family::Gemini),
        ("gemini 4", Family::Gemini),
    ];
    let (family, lane_text): (Family, &str) = if let Some(found) = FAMILIES.iter().find_map(|(prefix, family)| {
        label.strip_prefix(prefix).map(|rest| (*family, rest.trim()))
    }) {
        found
    } else if label.contains("claude") || label.contains("gpt") || label.contains("3p") {
        (Family::Claude, label.as_str())
    } else if label.contains("gemini") {
        (Family::Gemini, label.as_str())
    } else {
        return None;
    };
    let lane = if lane_text.contains("argon") {
        Lane::Argon
    } else if lane_text.contains("weekly") || lane_text.contains("semanal") {
        Lane::Weekly
    } else if ["5h", "5-hour", "5 h", "five hour", "hourly", "cinco horas", "5 horas"]
        .iter().any(|k| lane_text.contains(k)) {
        Lane::FiveHour
    } else {
        return None;
    };
    // Argon is a single window of its own, not another name for the Claude/GPT weekly lane.
    Some((if lane == Lane::Argon { Family::Claude } else { family }, lane))
}

fn window(family: Family, lane: Lane, used: f64, resets_at: u64) -> LimitWindow {
    let (id, label) = match (family, lane) {
        (Family::Gemini, Lane::FiveHour) => ("gemini-5h", "Gemini Models · 5-hour Limit"),
        (Family::Gemini, Lane::Weekly) => ("gemini-weekly", "Gemini Models · Weekly Limit"),
        (Family::Claude, Lane::FiveHour) => ("3p-5h", "Claude/GPT Models · 5-hour Limit"),
        (Family::Claude, Lane::Weekly) => ("3p-weekly", "Claude/GPT Models · Weekly Limit"),
        (Family::Claude, Lane::Argon) => ("3p-argon", "Claude/GPT Models · Argon"),
        (Family::Gemini, Lane::Argon) => ("3p-argon", "Claude/GPT Models · Argon"),
    };
    LimitWindow { id: id.into(), label: label.into(), used, resets_at: Some(resets_at), ..Default::default() }
}

/// Parses the official quota print. Returns an error on an unrecognised format: a failed sign-in
/// or an agent reply must never be drawn as a 0% quota.
pub fn parse_quota(text: &str) -> Result<Vec<LimitWindow>, String> {
    parse_quota_with(text, |local| {
        chrono::Local.from_local_datetime(local).map(|dt| dt.fixed_offset())
    })
}

fn parse_quota_with(
    text: &str,
    resolve_local: impl Fn(&chrono::NaiveDateTime) -> chrono::LocalResult<chrono::DateTime<chrono::FixedOffset>>,
) -> Result<Vec<LimitWindow>, String> {
    let clean = sanitize_terminal_output(text);
    let has_header = clean.lines().any(|line| line.trim() == "Quota:");
    let has_rows = clean.lines().any(quota_row_shape);
    if !has_header && !has_rows {
        return Err("CLI did not return a quota report".into());
    }
    let mut out: Vec<LimitWindow> = Vec::new();
    for line in clean.lines().filter(|line| quota_row_shape(line)) {
        let (left, reset) = line.rsplit_once('%').ok_or("Invalid CLI quota row")?;
        let (label, remaining_str) = left.trim().rsplit_once(char::is_whitespace).ok_or("Missing quota percentage")?;
        let remaining = remaining_str.parse::<f64>().map_err(|_| "Invalid quota percentage")?;
        if !remaining.is_finite() || !(0.0..=100.0).contains(&remaining) {
            return Err("Quota percentage is out of range".into());
        }
        let reset = parse_reset_time_with(reset, &resolve_local)?;
        if reset <= 0 {
            return Err("Invalid quota reset time".into());
        }
        let Some((family, lane)) = family_and_lane(label) else {
            continue; // a recognized quota row for a lane TokenTray does not chart
        };
        let w = window(family, lane, ((100.0 - remaining) / 100.0).clamp(0.0, 1.0), reset as u64);
        if !out.iter().any(|existing| existing.id == w.id) {
            out.push(w);
        }
    }
    if out.is_empty() {
        return Err("CLI returned no recognised quota windows".into());
    }
    // The tile's headline is the first window: the near-term 5-hour limit, as CodeNotch's card shows it.
    let rank = |w: &LimitWindow| match w.id.as_str() {
        "gemini-5h" => 0,
        "gemini-weekly" => 1,
        "3p-5h" => 2,
        "3p-weekly" => 3,
        "3p-argon" => 4,
        _ => 5,
    };
    out.sort_by_key(rank);
    Ok(out)
}

/// A row ends in `<percentage>% <reset time>`; the label in front of it must still name a family
/// and a lane (checked by `family_and_lane`). This keeps arbitrary CLI text out of the quota view.
fn quota_row_shape(line: &str) -> bool {
    let line = line.trim();
    let Some((left, reset)) = line.rsplit_once('%') else { return false };
    let Some((label, pct)) = left.trim().rsplit_once(char::is_whitespace) else { return false };
    if pct.parse::<f64>().is_err() || reset.trim().is_empty() || !has_family_and_lane(label) {
        return false;
    }
    true
}

fn has_family_and_lane(label: &str) -> bool {
    family_and_lane(label).is_some()
}

/// CLI 1.2.16 prints wall-clock times with a display timezone abbreviation; 1.3.0 uses a numeric
/// offset. Abbreviations are resolved in the host timezone at the reset date, not today's offset.

fn parse_reset_time_with(
    text: &str,
    resolve_local: impl FnOnce(&chrono::NaiveDateTime) -> chrono::LocalResult<chrono::DateTime<chrono::FixedOffset>>,
) -> Result<i64, String> {
    use chrono::{DateTime, LocalResult, NaiveDateTime};

    let text = text.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(text) {
        return Ok(dt.timestamp_millis());
    }

    let parts: Vec<_> = text.split_whitespace().collect();
    if parts.len() != 3 {
        return Err("Invalid quota reset time".into());
    }
    let local_text = format!("{} {}", parts[0], parts[1]);
    let local = NaiveDateTime::parse_from_str(&local_text, "%Y-%m-%d %H:%M").map_err(|_| "Invalid quota reset time")?;
    if local.format("%Y-%m-%d %H:%M").to_string() != local_text {
        return Err("Invalid quota reset time".into());
    }
    let zone = parts[2];
    if matches!(zone, "UTC" | "GMT" | "Z") {
        return Ok(local.and_utc().timestamp_millis());
    }
    if zone.starts_with(['+', '-']) {
        let offset = numeric_zone_offset(zone).ok_or("Invalid quota reset timezone")?;
        return match local.and_local_timezone(offset) {
            LocalResult::Single(dt) => Ok(dt.timestamp_millis()),
            _ => Err("Invalid quota reset time".into()),
        };
    }
    if !zone.bytes().all(|c| c.is_ascii_alphabetic()) {
        return Err("Invalid quota reset timezone".into());
    }
    match resolve_local(&local) {
        LocalResult::Single(dt) => Ok(dt.timestamp_millis()),
        LocalResult::Ambiguous(_, _) => Err("Ambiguous local quota reset time".into()),
        LocalResult::None => Err("Invalid local quota reset time".into()),
    }
}

/// Reads a `±HH` or `±HHMM` zone label. No real zone is further than 14 hours from UTC.
fn numeric_zone_offset(zone: &str) -> Option<chrono::FixedOffset> {
    let (sign, digits) = match zone.strip_prefix('+') {
        Some(digits) => (1, digits),
        None => (-1, zone.strip_prefix('-')?),
    };
    if !matches!(digits.len(), 2 | 4) || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let hours: i32 = digits[..2].parse().ok()?;
    let minutes: i32 = digits[2..].parse().unwrap_or(0);
    if hours > 14 || minutes > 59 || (hours == 14 && minutes != 0) {
        return None;
    }
    chrono::FixedOffset::east_opt(sign * (hours * 3600 + minutes * 60))
}

/// Quotes a command line argument according to Windows `CommandLineToArgvW` rules.
fn quote_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }
    if !arg.contains([' ', '\t', '\n', '\x0b', '\"']) {
        return arg.to_string();
    }
    let mut res = String::with_capacity(arg.len() + 2);
    res.push('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        if c == '\\' {
            backslashes += 1;
        } else {
            for _ in 0..(if c == '"' { backslashes * 2 + 1 } else { backslashes }) {
                res.push('\\');
            }
            backslashes = 0;
            res.push(c);
        }
    }
    for _ in 0..backslashes * 2 {
        res.push('\\');
    }
    res.push('"');
    res
}

/// An updater is not a usage read, and started from a GUI process it can open a terminal window.
const NO_AUTO_UPDATE: (&str, &str) = ("AGY_CLI_DISABLE_AUTO_UPDATE", "true");

#[cfg_attr(not(windows), allow(dead_code))]
fn environment_block(vars: impl IntoIterator<Item = (String, String)>, extra: (&str, &str)) -> Vec<u16> {
    let mut vars: Vec<(String, String)> = vars
        .into_iter()
        .filter(|(k, _)| !k.is_empty() && !k.eq_ignore_ascii_case(extra.0))
        .chain(std::iter::once((extra.0.to_string(), extra.1.to_string())))
        .collect();
    vars.sort_by_key(|(k, _)| k.to_uppercase());
    let mut block: Vec<u16> = vars
        .iter()
        .flat_map(|(k, v)| format!("{k}={v}").encode_utf16().chain(std::iter::once(0)).collect::<Vec<_>>())
        .collect();
    block.push(0);
    block
}

/// Runs the CLI hidden, with piped stdio, inside a job object whose close kills its whole tree.
/// Output is drained concurrently (bounded), and the process is reaped on exit or timeout.
#[cfg(windows)]
fn run_hidden(program: &Path, args: &[&str], cwd: Option<&Path>, timeout: Duration) -> Result<String, String> {
    use std::io::Read;
    use std::os::windows::io::FromRawHandle;
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, WAIT_OBJECT_0,
    };
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, SetInformationJobObject, TerminateJobObject,
        JobObjectExtendedLimitInformation, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows::Win32::System::Pipes::CreatePipe;
    use windows::Win32::System::Threading::{
        CreateProcessW, GetExitCodeProcess, ResumeThread, TerminateProcess, WaitForSingleObject,
        CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, PROCESS_INFORMATION,
        STARTF_USESHOWWINDOW, STARTF_USESTDHANDLES, STARTUPINFOW,
    };

    if !program.is_file() {
        return Err(format!("Program not found: {}", program.display()));
    }

    struct Job(HANDLE);
    impl Drop for Job {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    let job = unsafe {
        let h = CreateJobObjectW(None, PCWSTR::null()).map_err(|e| format!("Cannot create CLI process job: {e}"))?;
        let job = Job(h);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            &limits as *const _ as *const _,
            std::mem::size_of_val(&limits) as u32,
        )
        .map_err(|e| format!("Cannot configure CLI process job limits: {e}"))?;
        job
    };

    let mut in_read = HANDLE::default();
    let mut in_write = HANDLE::default();
    let mut out_read = HANDLE::default();
    let mut out_write = HANDLE::default();
    unsafe {
        CreatePipe(&mut in_read, &mut in_write, None, 0).map_err(|e| format!("CreatePipe(in) failed: {e}"))?;
        if let Err(e) = CreatePipe(&mut out_read, &mut out_write, None, 0) {
            let _ = CloseHandle(in_read);
            let _ = CloseHandle(in_write);
            return Err(format!("CreatePipe(out) failed: {e}"));
        }
        let _ = SetHandleInformation(in_read, HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT);
        let _ = SetHandleInformation(out_write, HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT);
    }
    let _input_guard = Job(in_write);
    let mut file = unsafe { std::fs::File::from_raw_handle(out_read.0 as _) };
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        while let Ok(n) = file.read(&mut chunk) {
            if n == 0 {
                break;
            }
            let keep = n.min(MAX_OUTPUT.saturating_add(1).saturating_sub(buf.len()));
            buf.extend_from_slice(&chunk[..keep]);
        }
        buf
    });

    let mut cmd_line = quote_arg(&program.to_string_lossy());
    let program_u16: Vec<u16> = program.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    for arg in args {
        cmd_line.push(' ');
        cmd_line.push_str(&quote_arg(arg));
    }
    let mut cmd_line_u16: Vec<u16> = cmd_line.encode_utf16().chain(std::iter::once(0)).collect();
    use std::os::windows::ffi::OsStrExt;
    let cwd_u16: Option<Vec<u16>> = cwd.map(|p| p.as_os_str().encode_wide().chain(std::iter::once(0)).collect());

    let mut si = STARTUPINFOW::default();
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    si.dwFlags = STARTF_USESTDHANDLES | STARTF_USESHOWWINDOW;
    si.wShowWindow = 0;
    si.hStdInput = in_read;
    si.hStdOutput = out_write;
    si.hStdError = out_write;

    let mut proc_info = PROCESS_INFORMATION::default();
    let env_u16 = environment_block(
        std::env::vars_os().map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned())),
        NO_AUTO_UPDATE,
    );
    let spawn = unsafe {
        CreateProcessW(
            PCWSTR(program_u16.as_ptr()),
            Some(PWSTR(cmd_line_u16.as_mut_ptr())),
            None,
            None,
            true,
            CREATE_NO_WINDOW | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT,
            Some(env_u16.as_ptr() as *const core::ffi::c_void),
            cwd_u16.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
            &si,
            &mut proc_info,
        )
    };
    unsafe {
        let _ = CloseHandle(in_read);
        let _ = CloseHandle(out_write);
    }
    if let Err(e) = spawn {
        return Err(format!("CreateProcessW failed: {e}"));
    }
    if unsafe { AssignProcessToJobObject(job.0, proc_info.hProcess).is_err() } {
        unsafe {
            let _ = TerminateProcess(proc_info.hProcess, 1);
            let _ = CloseHandle(proc_info.hThread);
            let _ = CloseHandle(proc_info.hProcess);
        }
        return Err("Cannot attach CLI process to job object".into());
    }
    let resumed = unsafe {
        let result = ResumeThread(proc_info.hThread);
        let _ = CloseHandle(proc_info.hThread);
        result != u32::MAX
    };
    let _process_guard = Job(proc_info.hProcess);
    if !resumed {
        drop(job);
        return Err("Cannot resume CLI process".into());
    }

    let started = std::time::Instant::now();
    let mut exit_code = 0u32;
    let mut timed_out = false;
    loop {
        if unsafe { WaitForSingleObject(proc_info.hProcess, 100) } == WAIT_OBJECT_0 {
            let _ = unsafe { GetExitCodeProcess(proc_info.hProcess, &mut exit_code) };
            break;
        }
        if started.elapsed() >= timeout {
            timed_out = true;
            unsafe {
                let _ = TerminateJobObject(job.0, 1);
            }
            break;
        }
    }
    drop(job); // kills anything the CLI left behind
    let raw_bytes = reader.join().map_err(|_| "CLI output reader thread panicked".to_string())?;
    if timed_out {
        return Err("Antigravity CLI quota request timed out".into());
    }
    if exit_code != 0 {
        return Err(format!("Antigravity CLI failed with exit code {exit_code}"));
    }
    if raw_bytes.len() > MAX_OUTPUT {
        return Err("CLI quota output is too large".into());
    }
    Ok(sanitize_terminal_output(&String::from_utf8_lossy(&raw_bytes)))
}

#[cfg(not(windows))]
fn run_hidden(_program: &Path, _args: &[&str], _cwd: Option<&Path>, _timeout: Duration) -> Result<String, String> {
    Err("Antigravity CLI runner requires Windows".into())
}

/// Runs the installed CLI's read-only usage print and parses its quota table.
pub fn read_quota() -> Result<Vec<LimitWindow>, String> {
    read_quota_with(&find_agy().ok_or("Antigravity CLI is not installed")?)
}

pub fn read_quota_with(agy: &Path) -> Result<Vec<LimitWindow>, String> {
    let dir = crate::config::config_path().with_file_name("quota-work");
    std::fs::create_dir_all(&dir).map_err(|e| format!("Cannot create CLI working directory: {e}"))?;
    let output = run_hidden(agy, &CLI_ARGS, Some(&dir), CLI_TIMEOUT)?;
    parse_quota(&output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn official_sample_and_argon_tsv_are_separate_windows() {
        let text = "Quota:\nGemini Models Weekly Limit Remaining 94% 2026-09-12T01:47:23Z\nGemini Models Five Hour Limit Remaining 78% 2026-09-10T06:12:31Z\nClaude and GPT models Weekly Limit Remaining 100% 2026-09-17T01:47:23Z\nClaude and GPT models Five Hour Limit Remaining 100% 2026-09-10T08:13:44Z";
        let windows = parse_quota(text).expect("official sample");
        assert_eq!(windows.len(), 4);
        assert_eq!(windows[0].id, "gemini-5h");
        assert_eq!(windows[0].label, "Gemini Models · 5-hour Limit");
        assert!((windows[0].used - 0.22).abs() < 1e-5);
        assert_eq!(windows[1].id, "gemini-weekly");
        assert!((windows[1].used - 0.06).abs() < 1e-5);
        assert_eq!(windows[2].id, "3p-5h");
        assert_eq!(windows[2].used, 0.0);
        assert_eq!(windows[3].id, "3p-weekly");
        assert!(windows.iter().all(|w| w.resets_at.is_some()));
        assert!(windows.iter().all(|w| w.count.is_none() && !w.derived)); // no invented total

        let argon = "Gemini Models\tWeekly Limit Remaining\t100%\t2026-10-31T21:02:20Z\nGemini Models\tFive Hour Limit Remaining\t100%\t2026-10-25T02:02:20Z\nClaude and GPT models\tWeekly Limit Remaining\t100%\t2026-10-31T22:31:55Z\nClaude and GPT models\tFive Hour Limit Remaining\t100%\t2026-10-25T03:31:55Z\nGemini 4 Argon\tGemini 4 Argon Weekly Limit\t64%\t2026-10-31T20:59:36Z\n";
        let windows = parse_quota(argon).expect("Argon TSV");
        assert_eq!(windows.len(), 5);
        assert_eq!(windows[4].id, "3p-argon");
        assert_eq!(windows[4].label, "Claude/GPT Models · Argon");
        assert!((windows[4].used - 0.36).abs() < 1e-5);
        assert_eq!(windows[4].resets_at, Some(
            chrono::DateTime::parse_from_rfc3339("2026-10-31T20:59:36Z").unwrap().timestamp_millis() as u64
        ));
    }

    #[test]
    fn localized_family_and_lane_labels_are_recognised() {
        let text = "Quota:\nModelos Gemini\tLímite de Cinco Horas Restante\t22%\t2026-10-25T02:02:20Z\nModelos Gemini\tLímite Semanal Restante\t6%\t2026-10-31T21:02:20Z\nModelos Claude, GPT y Argon\tLímite de Cinco Horas Restante\t100%\t2026-10-25T03:31:55Z\nModelos Claude, GPT y Argon\tLímite Semanal Restante\t37%\t2026-10-31T22:31:55Z\nModelos Claude, GPT y Argon\tArgón Límite Semanal\t36%\t2026-10-31T20:59:36Z\n";
        let windows = parse_quota(text).expect("localized rows");
        assert_eq!(windows.iter().map(|w| w.id.as_str()).collect::<Vec<_>>(),
            ["gemini-5h", "gemini-weekly", "3p-5h", "3p-weekly", "3p-argon"]);
        assert!((windows[4].used - 0.64).abs() < 1e-5);
        assert!((windows[3].used - 0.63).abs() < 1e-5);
    }

    #[test]
    fn local_reset_times_use_the_offset_at_the_reset_date() {
        use chrono::{Datelike, FixedOffset, TimeZone};
        let text = "Quota:\nGemini Models Weekly Limit Remaining 95% 2026-10-10 22:31 AEDT\nGemini Models Five Hour Limit Remaining 100% 2026-10-03 21:01 AEST\n";
        let windows = parse_quota_with(text, |local| {
            let hours = if local.day() < 4 { 10 } else { 11 };
            FixedOffset::east_opt(hours * 3600).unwrap().from_local_datetime(local)
        }).expect("localized reset times");
        let ms = |s: &str| chrono::DateTime::parse_from_rfc3339(s).unwrap().timestamp_millis() as u64;
        assert_eq!(windows[1].resets_at, Some(ms("2026-10-10T11:31:00Z")));
        assert_eq!(windows[0].resets_at, Some(ms("2026-10-03T11:01:00Z")));
    }

    #[test]
    fn numeric_zone_labels_are_the_offset_applied() {
        for (text, expected) in [
            ("2026-10-10 22:31 +07", "2026-10-10T15:31:00Z"),
            ("2026-10-10 22:31 -03", "2026-10-11T01:31:00Z"),
            ("2026-10-10 22:31 +0530", "2026-10-10T17:01:00Z"),
            ("2026-10-10 22:31 +0545", "2026-10-10T16:46:00Z"),
            ("2026-10-10 22:31 +1245", "2026-10-10T09:46:00Z"),
            ("2026-10-10 22:31 +14", "2026-10-10T08:31:00Z"),
        ] {
            let actual = parse_reset_time_with(text, |_| panic!("numeric zone uses no local lookup")).unwrap();
            assert_eq!(actual, chrono::DateTime::parse_from_rfc3339(expected).unwrap().timestamp_millis(), "{text}");
        }
        let text = "Quota:\nGemini Models Weekly Limit Remaining 51% 2026-10-08 07:23 +07\n";
        let windows = parse_quota(text).expect("CLI 1.3.0 numeric zone");
        assert_eq!(windows[0].resets_at, Some(chrono::DateTime::parse_from_rfc3339("2026-10-08T00:23:00Z").unwrap().timestamp_millis() as u64));
    }

    #[test]
    fn explicit_and_malformed_reset_times() {
        let expected = chrono::DateTime::parse_from_rfc3339("2026-10-10T11:31:00Z").unwrap().timestamp_millis();
        for text in [
            "2026-10-10T11:31:00Z", "2026-10-10T22:31:00+11:00", "2026-10-10 11:31 UTC", "2026-10-10 11:31 GMT",
        ] {
            assert_eq!(parse_reset_time_with(text, |_| panic!("explicit zone uses no local lookup")).unwrap(), expected);
        }
        for bad in [
            "2026-10-10 9:31 AEDT", "2026-10-10 22:31", "2026-10-10 22:31 +7", "2026-10-10 22:31 +070",
            "2026-10-10 22:31 +07:00", "2026-10-10 22:31 +15", "2026-10-10 22:31 +1401", "not-a-date",
            "2026-10-10 22:31 07", "2026-10-10 22:31 UTC+7",
        ] {
            assert!(parse_reset_time_with(bad, |_| panic!("malformed text uses no local lookup")).is_err(), "{bad}");
        }
    }

    #[test]
    fn non_quota_output_is_not_drawn_as_zero() {
        let good = "Quota:\nGemini Models Weekly Limit Remaining 94% 2026-09-12T01:47:23Z\n";
        for bad in [
            "", "authentication required", "Quota:\nunknown", "agent turn started: done",
            &good.replace("94%", "101%"), &good.replace("94%", "-5%"), &good.replace("94%", "NaN%"),
            &good.replace("2026-09-12T01:47:23Z", "not-a-date"),
        ] {
            assert!(parse_quota(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn terminal_escapes_are_stripped_before_parsing() {
        let raw = "\x1b[?25h\x1b[32mQuota:\x1b[0m\r\nGemini Models Weekly Limit Remaining 94% 2026-09-12T01:47:23Z\r\n";
        assert_eq!(sanitize_terminal_output(raw), "Quota:\nGemini Models Weekly Limit Remaining 94% 2026-09-12T01:47:23Z\n");
        assert_eq!(parse_quota(raw).expect("sanitized").len(), 1);
    }

    #[test]
    fn discovery_only_accepts_agy_exe() {
        let temp = std::env::temp_dir().join(format!("tokentray-agy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp).unwrap();
        assert_eq!(find_agy_in(std::slice::from_ref(&temp)), None);
        std::fs::write(temp.join("agy.exe"), "").unwrap();
        assert_eq!(find_agy_in(std::slice::from_ref(&temp)), Some(temp.join("agy.exe")));
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn the_cli_only_prints_usage_in_a_sandbox() {
        assert_eq!(CLI_ARGS, ["--sandbox", "--print-timeout", "30s", "--print", "/usage"]);
        assert!(CLI_ARGS.contains(&"--sandbox")); // no tool execution
        assert!(CLI_ARGS.contains(&"--print")); // one-shot print, never an interactive turn
        assert!(CLI_ARGS.contains(&"/usage")); // the quota report, not a prompt
    }

    #[test]
    fn quoted_paths_keep_backslashes() {
        assert_eq!(quote_arg(r"C:\Program Files\agy.exe"), r#""C:\Program Files\agy.exe""#);
        assert_eq!(quote_arg("a\\\"b"), "\"a\\\\\\\"b\"");
    }

    #[test]
    fn auto_update_is_off_without_dropping_the_environment() {
        let vars = [("Path", "C:\\bin"), ("agy_cli_disable_auto_update", "0"), ("APPDATA", "C:\\a")]
            .map(|(k, v)| (k.to_string(), v.to_string()));
        let block = environment_block(vars, NO_AUTO_UPDATE);
        assert_eq!(block[block.len() - 2..], [0, 0]);
        let text = String::from_utf16(&block[..block.len() - 2]).unwrap();
        assert_eq!(text.split('\0').collect::<Vec<_>>(), ["AGY_CLI_DISABLE_AUTO_UPDATE=true", "APPDATA=C:\\a", "Path=C:\\bin"]);
    }
}
