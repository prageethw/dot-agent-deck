//! The diagnostic log of the status-only hooks — issue #874.
//!
//! One line per hook run in `hook.log`, so the next time a status hook is slow
//! or stuck there is a record of which stage it reached, even when `deck.log`
//! is off. The log is best effort and must never get in the hook's way: every
//! step swallows its error, nothing here panics, and nothing here can block
//! (the file is opened `O_NONBLOCK`, so a FIFO planted at the path fails to
//! open instead of hanging the agent).
//!
//! **Privacy.** A line carries only the fields of [`HookLogEntry`]: the agent,
//! the event name, the tool name, timings and an outcome. It never carries
//! `tool_input`, the Bash command, the prompt, the turn reply, the working
//! directory, the session id, a path or the payload. The names are cut down to
//! `[A-Za-z0-9_.:-]` and 64 bytes, so no value can add a space or a line break.
//!
//! This file initialises no logger and prints nothing: the hook process sets
//! none up, and stderr from a hook that exits non-zero is shown to the user.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::Value;

use crate::hook::STATUS_HOOK_SLOW_RUN;

/// The file name; it sits beside an explicit `DOT_AGENT_DECK_LOG`, else in the
/// per-user state directory.
pub const HOOK_LOG_FILE: &str = "hook.log";
/// A file of at least this many bytes is moved to `hook.log.1` before the next
/// line is appended, so the two files together stay near twice this size.
pub const HOOK_LOG_MAX_BYTES: u64 = 1024 * 1024;
/// One line, newline included, never exceeds this many bytes.
pub const HOOK_LOG_MAX_LINE_BYTES: usize = 512;
/// The cap on `agent`, `event`, `tool` and an io error kind in a line.
const FIELD_MAX_BYTES: usize = 64;
/// The variable that names `deck.log`; `hook.log` goes beside it.
const LOG_ENV: &str = "DOT_AGENT_DECK_LOG";

/// What kind of run it was, decided from the event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookClass {
    /// Reports status only; this is the class the bounds apply to.
    Status,
    /// May hold the agent on the daemon's answer (a question or a permission).
    Gated,
    /// Delivers context back to the agent.
    Context,
    /// Anything else.
    Other,
}

impl HookClass {
    /// The `class=` value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Gated => "gated",
            Self::Context => "context",
            Self::Other => "other",
        }
    }
}

/// The step of a status-hook run that the watchdog found it in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogStage {
    /// Reading the agent's payload from stdin.
    Stdin,
    /// Turning the payload into the event.
    Build,
    /// Connecting to the daemon socket.
    Connect,
    /// Writing the event to the daemon.
    Write,
}

impl LogStage {
    /// The `stage=` value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stdin => "stdin",
            Self::Build => "build",
            Self::Connect => "connect",
            Self::Write => "write",
        }
    }
}

/// How the run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookOutcome {
    /// The event reached the daemon.
    Sent,
    /// The daemon socket could not be connected to.
    ConnectFailed(io::ErrorKind),
    /// The connection was made but the write failed or timed out.
    WriteFailed(io::ErrorKind),
    /// Stdin did not deliver a whole payload before its deadline.
    StdinTimeout,
    /// Stdin held more than the payload cap.
    StdinOverCap,
    /// Stdin was empty.
    Empty,
    /// The payload carried no event the deck reports.
    NoEvent,
    /// The overall budget ran out while the run was in this stage.
    Watchdog(LogStage),
    /// A class the bounds do not apply to ran its unchanged path.
    Passthrough,
}

/// The fields of one hook run, all that ever reaches the line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookLogEntry {
    /// The agent the hook ran for (`claude-code`, `codex`, ...).
    pub agent: String,
    /// The agent's hook event name (`PreToolUse`, ...).
    pub event: String,
    /// The tool name, or empty.
    pub tool: String,
    /// The class of the run.
    pub class: HookClass,
    /// Milliseconds spent reading stdin, `None` when not reached.
    pub stdin_ms: Option<u64>,
    /// Milliseconds spent building the event, `None` when not reached.
    pub build_ms: Option<u64>,
    /// Milliseconds spent connecting, `None` when not reached.
    pub connect_ms: Option<u64>,
    /// Milliseconds spent writing, `None` when not reached.
    pub write_ms: Option<u64>,
    /// Milliseconds from the start of the run to its end.
    pub total_ms: u64,
    /// How the run ended.
    pub outcome: HookOutcome,
    /// The process exit code.
    pub exit: u8,
}

/// The event and tool names of an agent payload, the only two values the log
/// takes from it. Read straight from `hook_event_name` and `tool_name`, so
/// nothing else in the payload (the command, the prompt, the working
/// directory) can reach a line; a missing or non-string value is `-`.
pub fn payload_labels(payload: &Value) -> (String, String) {
    let pick = |key: &str| {
        payload
            .get(key)
            .and_then(Value::as_str)
            .map_or_else(|| "-".to_owned(), sanitize)
    };
    (pick("hook_event_name"), pick("tool_name"))
}

/// Keep `[A-Za-z0-9_.:-]`, turn anything else into `_`, cut at 64 bytes, and
/// give an empty value as `-`, so a value can never hold a space or a newline.
fn sanitize(value: &str) -> String {
    let mut out = String::with_capacity(value.len().min(FIELD_MAX_BYTES));
    for ch in value.chars() {
        if out.len() >= FIELD_MAX_BYTES {
            break;
        }
        out.push(
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | ':' | '-') {
                ch
            } else {
                '_'
            },
        );
    }
    if out.is_empty() {
        out.push('-');
    }
    out
}

fn ms(value: Option<u64>) -> String {
    value.map_or_else(|| "-".to_owned(), |v| v.to_string())
}

fn outcome_text(outcome: HookOutcome) -> String {
    match outcome {
        HookOutcome::Sent => "sent".to_owned(),
        HookOutcome::ConnectFailed(kind) => {
            format!("connect_failed:{}", sanitize(&format!("{kind:?}")))
        }
        HookOutcome::WriteFailed(kind) => {
            format!("write_failed:{}", sanitize(&format!("{kind:?}")))
        }
        HookOutcome::StdinTimeout => "stdin_timeout".to_owned(),
        HookOutcome::StdinOverCap => "stdin_overcap".to_owned(),
        HookOutcome::Empty => "empty".to_owned(),
        HookOutcome::NoEvent => "no_event".to_owned(),
        HookOutcome::Watchdog(_) => "watchdog".to_owned(),
        HookOutcome::Passthrough => "passthrough".to_owned(),
    }
}

/// End `line` with one newline within [`HOOK_LOG_MAX_LINE_BYTES`], cutting the
/// text when it is too long. Always one line: the text holds no newline.
fn cap_line(mut line: String) -> String {
    let max_text = HOOK_LOG_MAX_LINE_BYTES - 1;
    if line.len() > max_text {
        let mut cut = max_text;
        while !line.is_char_boundary(cut) {
            cut -= 1;
        }
        line.truncate(cut);
    }
    line.push('\n');
    line
}

/// One finished log line, newline included, at most 512 bytes:
/// `ts pid agent event tool class stdin_ms build_ms connect_ms write_ms
/// total_ms outcome [stage] exit [slow=1]`, each as `key=value`. `-` stands
/// for a stage not reached; `slow=1` is added when the run took at least
/// [`STATUS_HOOK_SLOW_RUN`].
pub fn format_line(entry: &HookLogEntry, ts: DateTime<Utc>, pid: u32) -> String {
    let mut line = String::with_capacity(256);
    let _ = write!(
        line,
        "ts={} pid={pid} agent={} event={} tool={} class={} stdin_ms={} build_ms={} \
         connect_ms={} write_ms={} total_ms={} outcome={}",
        ts.to_rfc3339_opts(SecondsFormat::Millis, true),
        sanitize(&entry.agent),
        sanitize(&entry.event),
        sanitize(&entry.tool),
        entry.class.as_str(),
        ms(entry.stdin_ms),
        ms(entry.build_ms),
        ms(entry.connect_ms),
        ms(entry.write_ms),
        entry.total_ms,
        outcome_text(entry.outcome),
    );
    if let HookOutcome::Watchdog(stage) = entry.outcome {
        let _ = write!(line, " stage={}", stage.as_str());
    }
    let _ = write!(line, " exit={}", entry.exit);
    if u128::from(entry.total_ms) >= STATUS_HOOK_SLOW_RUN.as_millis() {
        line.push_str(" slow=1");
    }
    cap_line(line)
}

/// Where the log goes, and whether that is the per-user state directory (which
/// the caller then creates owner-only). `log_env` is `DOT_AGENT_DECK_LOG`:
/// an explicit path with a non-empty parent puts `hook.log` in that parent;
/// anything else (unset, empty, `1`, or a bare file name, which would land in
/// the agent's working directory) puts it in the state directory.
fn destination(log_env: Option<&OsStr>, state_dir: impl FnOnce() -> PathBuf) -> (PathBuf, bool) {
    let explicit_parent = log_env
        .filter(|value| !value.is_empty() && *value != OsStr::new("1"))
        .and_then(|value| Path::new(value).parent())
        .filter(|parent| !parent.as_os_str().is_empty());
    match explicit_parent {
        Some(parent) => (parent.join(HOOK_LOG_FILE), false),
        None => (state_dir().join(HOOK_LOG_FILE), true),
    }
}

/// The path of `hook.log` for this process. Creates nothing.
pub fn hook_log_path() -> PathBuf {
    destination(
        std::env::var_os(LOG_ENV).as_deref(),
        crate::config::state_dir,
    )
    .0
}

/// Move a regular file of at least `max` bytes to `<path>.1`, replacing the old
/// one. A symlink or anything else is left for the open to refuse. Two hooks
/// rotating at once can lose a few lines; that is accepted for a best-effort
/// log.
fn rotate_if_full(path: &Path, max: u64) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if !(meta.file_type().is_file() && meta.len() >= max) {
        return;
    }
    let mut rotated = path.as_os_str().to_owned();
    rotated.push(".1");
    let rotated = PathBuf::from(rotated);
    // Windows does not let a rename replace an existing file.
    #[cfg(windows)]
    let _ = std::fs::remove_file(&rotated);
    let _ = std::fs::rename(path, rotated);
}

/// Open for append without following a symlink, without blocking on a FIFO
/// and owner-only, the same hardening as the `deck.log` open plus `O_NONBLOCK`.
fn open_append(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .mode(0o600);
    }
    options.open(path)
}

/// Rotate when full, then append `line` with one `write(2)`, so lines from
/// parallel hook processes never interleave. Swallows every error.
fn append_best_effort(path: &Path, line: &str, max_bytes: u64) {
    rotate_if_full(path, max_bytes);
    if let Ok(mut file) = open_append(path) {
        // One call on purpose: `write_all` could split the line in two.
        let _ = file.write(line.as_bytes());
    }
}

/// Append one line for `entry` to `hook.log`. Best effort: it returns with
/// nothing written, and no message, when the destination is refused (a test
/// process outside its owned root), cannot be created or cannot be opened.
pub fn record(entry: &HookLogEntry) {
    let (path, in_state_dir) = destination(
        std::env::var_os(LOG_ENV).as_deref(),
        crate::config::state_dir,
    );
    if !crate::config_write_guard::log_write_allowed(&path) {
        return;
    }
    if in_state_dir
        && let Some(dir) = path.parent()
        && crate::platform::fsperm::ensure_owner_only_dir(dir).is_err()
    {
        return;
    }
    let line = format_line(entry, Utc::now(), std::process::id());
    append_best_effort(&path, &line, HOOK_LOG_MAX_BYTES);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use spec::spec;

    const MARKER: &str = "SECRET-COMMAND-MARKER-874";

    fn ts() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-13T07:12:03.412Z")
            .expect("parse the fixed time")
            .with_timezone(&Utc)
    }

    fn sent() -> HookLogEntry {
        HookLogEntry {
            agent: "claude-code".to_owned(),
            event: "PreToolUse".to_owned(),
            tool: "Bash".to_owned(),
            class: HookClass::Status,
            stdin_ms: Some(1),
            build_ms: Some(0),
            connect_ms: Some(0),
            write_ms: Some(0),
            total_ms: 2,
            outcome: HookOutcome::Sent,
            exit: 0,
        }
    }

    fn value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
        line.trim_end()
            .split(' ')
            .find_map(|part| part.strip_prefix(key)?.strip_prefix('='))
    }

    /// Scenario: Format a finished run and a run the watchdog cut. The first line has every key in the fixed order with millisecond UTC time and no `slow`; the second shows `-` for the stage it never reached, `outcome=watchdog stage=write`, and `slow=1`. A failed connect names the io error kind.
    #[spec("hooks/bound/001")]
    #[test]
    fn hooks_bound_001_line_has_fixed_keys_in_fixed_order() {
        assert_eq!(
            format_line(&sent(), ts(), 48123),
            "ts=2026-12-13T07:12:03.412Z pid=48123 agent=claude-code event=PreToolUse \
             tool=Bash class=status stdin_ms=1 build_ms=0 connect_ms=0 write_ms=0 \
             total_ms=2 outcome=sent exit=0\n"
        );

        let cut = HookLogEntry {
            write_ms: None,
            total_ms: 8001,
            outcome: HookOutcome::Watchdog(LogStage::Write),
            ..sent()
        };
        assert_eq!(
            format_line(&cut, ts(), 48190),
            "ts=2026-12-13T07:12:03.412Z pid=48190 agent=claude-code event=PreToolUse \
             tool=Bash class=status stdin_ms=1 build_ms=0 connect_ms=0 write_ms=- \
             total_ms=8001 outcome=watchdog stage=write exit=0 slow=1\n"
        );

        let refused = HookLogEntry {
            connect_ms: None,
            write_ms: None,
            outcome: HookOutcome::ConnectFailed(io::ErrorKind::NotFound),
            ..sent()
        };
        let line = format_line(&refused, ts(), 1);
        assert_eq!(value(&line, "outcome"), Some("connect_failed:NotFound"));
        assert_eq!(value(&line, "slow"), None, "2 ms is not slow: {line}");
    }

    /// Scenario: Feed the writer names of 10,000 characters full of spaces, newlines and non-ASCII text, and the largest timings. The line is one line of at most 512 bytes, each name is cut to 64 bytes with no space in it, and a too-long text is cut and still ends with one newline.
    #[spec("hooks/bound/002")]
    #[test]
    fn hooks_bound_002_line_is_one_line_of_at_most_512_bytes() {
        let hostile = "a b\nc\u{e9}\t=x".repeat(1000);
        let entry = HookLogEntry {
            agent: hostile.clone(),
            event: hostile.clone(),
            tool: hostile,
            stdin_ms: Some(u64::MAX),
            build_ms: Some(u64::MAX),
            connect_ms: Some(u64::MAX),
            write_ms: Some(u64::MAX),
            total_ms: u64::MAX,
            outcome: HookOutcome::Watchdog(LogStage::Connect),
            ..sent()
        };
        let line = format_line(&entry, ts(), u32::MAX);

        assert!(
            line.len() <= HOOK_LOG_MAX_LINE_BYTES,
            "{} bytes",
            line.len()
        );
        assert!(line.ends_with('\n'));
        assert_eq!(line.matches('\n').count(), 1, "one line only: {line:?}");
        for key in ["agent", "event", "tool"] {
            let text = value(&line, key).unwrap_or_default();
            assert!(
                !text.is_empty() && text.len() <= FIELD_MAX_BYTES,
                "{key}: {text}"
            );
            assert!(
                text.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-')),
                "{key} kept a character outside the safe set: {text}"
            );
        }

        let capped = cap_line("x".repeat(2000));
        assert_eq!(capped.len(), HOOK_LOG_MAX_LINE_BYTES);
        assert!(capped.ends_with('\n'));
        assert_eq!(capped.matches('\n').count(), 1);
    }

    /// Scenario: A Claude Code `PreToolUse` payload carries a marker in the Bash command, the prompt, the turn reply, the working directory, the session id and the transcript path. The only two values the log takes from it are the event and tool names, so the marker is in neither the formatted line nor the file the line is appended to.
    #[spec("hooks/bound/003")]
    #[test]
    fn hooks_bound_003_command_text_cannot_reach_the_line() {
        let payload = json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "tool_input": { "command": format!("echo {MARKER}"), "description": MARKER },
            "prompt": MARKER,
            "last_assistant_message": MARKER,
            "cwd": format!("/home/{MARKER}"),
            "session_id": MARKER,
            "transcript_path": format!("/home/{MARKER}/t.jsonl"),
        });
        let (event, tool) = payload_labels(&payload);
        assert_eq!((event.as_str(), tool.as_str()), ("PreToolUse", "Bash"));

        let entry = HookLogEntry {
            event,
            tool,
            ..sent()
        };
        let line = format_line(&entry, ts(), 7);
        assert!(
            !line.contains(MARKER),
            "command text reached the line: {line}"
        );

        let dir = crate::test_temp::tempdir().expect("create log directory");
        let path = dir.path().join(HOOK_LOG_FILE);
        append_best_effort(&path, &line, HOOK_LOG_MAX_BYTES);
        let written = std::fs::read_to_string(&path).expect("read hook.log");
        assert_eq!(written, line);
        assert!(!written.contains(MARKER));

        // A payload with no names, or names that are not strings, logs `-`.
        let (event, tool) = payload_labels(&json!({ "hook_event_name": 7 }));
        assert_eq!((event.as_str(), tool.as_str()), ("-", "-"));
    }

    /// Scenario: A hook.log one byte under 1 MiB takes the next line without rotating; at 1 MiB the next line moves the file to `hook.log.1` and starts a fresh `hook.log` holding only that line, and a second rotation replaces the old `.1`. A newly created file is owner-only.
    #[spec("hooks/bound/004")]
    #[test]
    fn hooks_bound_004_log_rotates_to_one_dot_one_at_1_mib() {
        let dir = crate::test_temp::tempdir().expect("create log directory");
        let path = dir.path().join(HOOK_LOG_FILE);
        let rotated = dir.path().join("hook.log.1");
        let max = usize::try_from(HOOK_LOG_MAX_BYTES).expect("cap fits usize");

        std::fs::write(&path, vec![b'x'; max - 1]).expect("seed hook.log");
        append_best_effort(&path, "first\n", HOOK_LOG_MAX_BYTES);
        assert!(!rotated.exists(), "a file under the cap must not rotate");
        assert_eq!(
            std::fs::metadata(&path).expect("stat").len(),
            (max + 5) as u64
        );

        append_best_effort(&path, "second\n", HOOK_LOG_MAX_BYTES);
        assert_eq!(
            std::fs::metadata(&rotated).expect("stat .1").len(),
            (max + 5) as u64
        );
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "second\n");

        std::fs::write(&path, vec![b'y'; max]).expect("refill hook.log");
        append_best_effort(&path, "third\n", HOOK_LOG_MAX_BYTES);
        assert_eq!(std::fs::read(&rotated).expect("read .1"), vec![b'y'; max]);
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "third\n");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "hook.log must be owner-only");
        }
    }

    /// Scenario: Resolve where the log goes for an explicit log path, an unset one, an empty one, `1` and a bare file name, then write to a directory that does not exist, to one under a regular file, and through a symlink. Nothing panics, no file appears, and the symlink's target is not written.
    #[spec("hooks/bound/005")]
    #[test]
    fn hooks_bound_005_destination_and_failures_are_swallowed() {
        let state = || PathBuf::from("/state");
        let beside = |value: &str| destination(Some(OsStr::new(value)), state);
        assert_eq!(
            beside("/work/x/deck.log"),
            (PathBuf::from("/work/x/hook.log"), false)
        );
        assert_eq!(
            destination(None, state),
            (PathBuf::from("/state/hook.log"), true)
        );
        for fallback in ["", "1", "deck.log"] {
            assert_eq!(
                beside(fallback),
                (PathBuf::from("/state/hook.log"), true),
                "{fallback:?}"
            );
        }

        let dir = crate::test_temp::tempdir().expect("create log directory");
        let missing = dir.path().join("no-such-dir").join(HOOK_LOG_FILE);
        append_best_effort(&missing, "line\n", HOOK_LOG_MAX_BYTES);
        assert!(!missing.exists() && !missing.parent().expect("parent").exists());

        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"a file, not a directory").expect("create blocker");
        let under_file = blocker.join(HOOK_LOG_FILE);
        append_best_effort(&under_file, "line\n", HOOK_LOG_MAX_BYTES);
        assert!(!under_file.exists());

        #[cfg(unix)]
        {
            let target = dir.path().join("target");
            std::fs::write(&target, b"").expect("create target");
            let link = dir.path().join("linked").join(HOOK_LOG_FILE);
            std::fs::create_dir(link.parent().expect("parent")).expect("create dir");
            std::os::unix::fs::symlink(&target, &link).expect("plant symlink");
            append_best_effort(&link, "line\n", HOOK_LOG_MAX_BYTES);
            assert_eq!(std::fs::read(&target).expect("read target"), b"");
        }
    }
}
