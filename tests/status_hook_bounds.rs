#![cfg(unix)]

//! Issue #874 — the status-only Claude Code hooks (`PreToolUse` and the other
//! eight events that only report status) must end with exit code 0 within a
//! bound and log the stage they reached, instead of hanging when the agent's
//! stdin never closes or when the daemon accepts the connection and never
//! reads from it. A held `PermissionRequest` is a different, deliberately
//! long-lived path and is not cut by those bounds.
//!
//! Every test runs the real `dot-agent-deck hook --agent claude-code` binary
//! as a subprocess with the three test overrides that shorten the budgets
//! (`DOT_AGENT_DECK_HOOK_STDIN_MS`, `DOT_AGENT_DECK_HOOK_SEND_MS`,
//! `DOT_AGENT_DECK_HOOK_BUDGET_MS`) and reads the `hook.log` that sits next to
//! the `DOT_AGENT_DECK_LOG` path. Each test also carries its own hard guard,
//! so a hook that hangs fails the test instead of stalling CI.
//!
//! Deliberately not linking `tests/common/mod.rs`: the crate-internal
//! temp-dir resolver is `#[path]`-included, the same shape as
//! `tests/claude_tool_failure.rs`.

#[path = "../src/test_temp.rs"]
mod test_temp;

use std::io::{Read, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use spec::spec;

const PANE: &str = "status-hook-bounds-pane";
const SESSION: &str = "sess-hook-bounds";
const TOOL_USE_ID: &str = "toolu_hook_bounds_1";
/// Text that must never reach `hook.log`: it sits in the Bash command.
const MARKER: &str = "SECRET-COMMAND-MARKER-874";
/// The hook's own hard stop. A test whose hook is still running after this is
/// killed and fails, so a hang can never stall CI.
const HARD_GUARD: Duration = Duration::from_secs(20);
/// Overrides the hook reads (milliseconds). They only ever shorten a budget.
const STDIN_MS: &str = "300";
const SEND_MS: &str = "500";
const BUDGET_MS: &str = "1500";
/// The watchdog budget (1.5 s) plus one second of slack.
const WITHIN_BUDGET: Duration = Duration::from_millis(2500);
/// 1 MiB, more than any socket buffer holds.
const BIG_COMMAND_BYTES: usize = 1024 * 1024;

/// How a fake daemon treats each connection it accepts.
#[derive(Clone, Copy)]
enum Behaviour {
    /// Accept and hold the connection open without ever reading from it.
    NeverRead,
    /// Read at most 64 KiB every 400 ms, so each write of the hook moves
    /// within its idle timeout and only the watchdog can end the run.
    SlowRead,
    /// Read everything the peer sends until it closes.
    Collect,
    /// Read for 800 ms, then close without writing a reply.
    HoldThenClose,
}

struct FakeDaemon {
    stop: Arc<AtomicBool>,
    received: Arc<Mutex<Vec<Vec<u8>>>>,
    handle: Option<JoinHandle<()>>,
}

impl FakeDaemon {
    fn start(socket: &Path, behaviour: Behaviour) -> Self {
        let listener = UnixListener::bind(socket).expect("bind hook socket");
        listener
            .set_nonblocking(true)
            .expect("make hook listener nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let received = Arc::new(Mutex::new(Vec::new()));
        let handle = {
            let stop = Arc::clone(&stop);
            let received = Arc::clone(&received);
            std::thread::spawn(move || {
                let mut handlers = Vec::new();
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let stop = Arc::clone(&stop);
                            let received = Arc::clone(&received);
                            handlers.push(std::thread::spawn(move || {
                                serve(stream, behaviour, &stop, &received);
                            }));
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
                for handler in handlers {
                    let _ = handler.join();
                }
            })
        };
        Self {
            stop,
            received,
            handle: Some(handle),
        }
    }

    /// Every connection that has finished so far, as the text it sent.
    fn wait_for_connections(&self, count: usize, within: Duration) -> Vec<String> {
        let deadline = Instant::now() + within;
        loop {
            let got: Vec<String> = self
                .received
                .lock()
                .expect("received lock")
                .iter()
                .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
                .collect();
            if got.len() >= count || Instant::now() >= deadline {
                return got;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve(
    mut stream: UnixStream,
    behaviour: Behaviour,
    stop: &AtomicBool,
    received: &Mutex<Vec<Vec<u8>>>,
) {
    // On macOS an accepted socket inherits the listener's O_NONBLOCK.
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let began = Instant::now();
    let mut buf = vec![0u8; 64 * 1024];
    let mut data = Vec::new();
    while !stop.load(Ordering::SeqCst) {
        match behaviour {
            Behaviour::NeverRead => std::thread::sleep(Duration::from_millis(20)),
            Behaviour::SlowRead => {
                if let Ok(0) = stream.read(&mut buf) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(400));
            }
            Behaviour::Collect => match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(read) => data.extend_from_slice(&buf[..read]),
                Err(_) => {}
            },
            Behaviour::HoldThenClose => {
                if began.elapsed() >= Duration::from_millis(800) {
                    break;
                }
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(read) => data.extend_from_slice(&buf[..read]),
                    Err(_) => {}
                }
            }
        }
    }
    received.lock().expect("received lock").push(data);
}

/// A `hook --agent claude-code` command sandboxed into `dir`, with the three
/// budget overrides set. Stdout is dropped; stderr is piped for diagnostics.
fn hook_command(dir: &Path, budget_ms: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_dot-agent-deck"));
    command
        .args(["hook", "--agent", "claude-code"])
        .env("HOME", dir)
        .env("DOT_AGENT_DECK_SOCKET", dir.join("hook.sock"))
        // hook.log lands next to this path, so it is `<dir>/hook.log`.
        .env("DOT_AGENT_DECK_LOG", dir.join("deck.log"))
        .env("DOT_AGENT_DECK_STATE_DIR", dir)
        .env("DOT_AGENT_DECK_PANE_ID", PANE)
        .env("DOT_AGENT_DECK_HOOK_STDIN_MS", STDIN_MS)
        .env("DOT_AGENT_DECK_HOOK_SEND_MS", SEND_MS)
        .env("DOT_AGENT_DECK_HOOK_BUDGET_MS", budget_ms)
        .env_remove("DOT_AGENT_DECK_AGENT_ID")
        // No token: from inside a deck pane an inherited one would make the
        // SessionStart hook also send its inbox announce on the connection.
        .env_remove("DOT_AGENT_DECK_PANE_CAPABILITY")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command
}

/// Write `bytes` to the child's stdin from a thread, then close it. A hook
/// that exits before reading it all just ends the write with a broken pipe.
fn feed_stdin(child: &mut Child, bytes: Vec<u8>) -> JoinHandle<()> {
    let mut stdin = child.stdin.take().expect("hook stdin");
    std::thread::spawn(move || {
        let _ = stdin.write_all(&bytes);
        drop(stdin);
    })
}

struct Finished {
    code: Option<i32>,
    elapsed: Duration,
    stderr: String,
}

/// Wait for the hook to exit, killing it and failing the test once the hard
/// guard passes.
fn wait_with_guard(mut child: Child, started: Instant) -> Finished {
    loop {
        match child.try_wait().expect("poll the hook") {
            Some(status) => {
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stderr.take() {
                    let _ = pipe.read_to_string(&mut stderr);
                }
                return Finished {
                    code: status.code(),
                    elapsed: started.elapsed(),
                    stderr,
                };
            }
            None if started.elapsed() >= HARD_GUARD => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the hook was still running after {HARD_GUARD:?}; killed it");
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

fn assert_exit_zero(finished: &Finished) {
    assert_eq!(
        finished.code,
        Some(0),
        "the hook must exit 0, never 2 or a signal; stderr={}",
        finished.stderr
    );
}

/// The lines of `<dir>/hook.log`.
fn hook_log_lines(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("hook.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The single line the run appended to `<dir>/hook.log`.
fn only_hook_log_line(dir: &Path) -> String {
    let mut lines = hook_log_lines(dir);
    assert_eq!(
        lines.len(),
        1,
        "hook.log must hold exactly one line for the run: {lines:?}"
    );
    lines.remove(0)
}

/// The value of `key=` on a hook.log line.
fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split(' ')
        .find_map(|part| part.strip_prefix(key)?.strip_prefix('='))
}

/// What every hook.log line must satisfy: one short line, exit 0, the agent,
/// and nothing from the command.
fn assert_log_shape(line: &str) {
    assert!(line.len() <= 512, "hook.log line is over 512 bytes: {line}");
    assert!(
        !line.contains(MARKER),
        "hook.log leaked command text: {line}"
    );
    assert_eq!(field(line, "agent"), Some("claude-code"), "{line}");
    assert_eq!(field(line, "exit"), Some("0"), "{line}");
}

fn pre_tool_use_bash(command: &str) -> Value {
    json!({
        "session_id": SESSION,
        "transcript_path": format!("/home/user/.claude/projects/wt/{SESSION}.jsonl"),
        "cwd": "/home/user/code/wt",
        "permission_mode": "default",
        "hook_event_name": "PreToolUse",
        "tool_name": "Bash",
        "tool_use_id": TOOL_USE_ID,
        "tool_input": {"command": command, "description": "Run a command"},
    })
}

fn big_command() -> String {
    format!("echo {MARKER}; {}", "x".repeat(BIG_COMMAND_BYTES))
}

/// The captured Claude Code `PermissionRequest` for a Bash command: a question
/// the hook holds on the daemon connection for the answer.
fn permission_request_question() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/agent-questions/claude-permission-bash.json");
    serde_json::from_str(&std::fs::read_to_string(&path).expect("read the captured payload"))
        .expect("parse the captured payload")
}

/// Scenario: Claude Code runs the status-only `PreToolUse` hook and never closes its stdin. The hook gives up reading at its stdin deadline, logs `outcome=stdin_timeout` and exits 0 well inside its budget.
#[spec("hooks/bound/011")]
#[test]
fn hooks_bound_011_a_stdin_that_never_closes_ends_the_hook() {
    let temp = test_temp::tempdir().expect("create hook directory");
    let mut child = hook_command(temp.path(), BUDGET_MS)
        .spawn()
        .expect("spawn hook");
    let started = Instant::now();
    // Held open and never written: the pipe never reaches end-of-file.
    let _held_open = child.stdin.take().expect("hook stdin");

    let finished = wait_with_guard(child, started);

    assert_exit_zero(&finished);
    assert!(
        finished.elapsed < WITHIN_BUDGET,
        "the hook took {:?} to end on a stdin that never closes",
        finished.elapsed
    );
    let line = only_hook_log_line(temp.path());
    assert_log_shape(&line);
    assert_eq!(field(&line, "outcome"), Some("stdin_timeout"), "{line}");
}

/// Scenario: The daemon accepts the hook's connection and never reads from it, while the `PreToolUse` payload carries a 1 MiB Bash command that fills every socket buffer. The send is cut at its idle timeout, the hook exits 0, and hook.log records `write_failed` without any of the command text.
#[spec("hooks/bound/012")]
#[test]
fn hooks_bound_012_a_daemon_that_never_reads_ends_the_hook() {
    let temp = test_temp::tempdir().expect("create hook directory");
    let _daemon = FakeDaemon::start(&temp.path().join("hook.sock"), Behaviour::NeverRead);
    let mut child = hook_command(temp.path(), BUDGET_MS)
        .spawn()
        .expect("spawn hook");
    let started = Instant::now();
    let feeder = feed_stdin(
        &mut child,
        pre_tool_use_bash(&big_command()).to_string().into_bytes(),
    );

    let finished = wait_with_guard(child, started);
    let _ = feeder.join();

    assert_exit_zero(&finished);
    assert!(
        finished.elapsed < WITHIN_BUDGET,
        "the hook took {:?} to end on a daemon that never reads",
        finished.elapsed
    );
    let line = only_hook_log_line(temp.path());
    assert_log_shape(&line);
    let outcome = field(&line, "outcome").unwrap_or_default();
    assert!(outcome.starts_with("write_failed:"), "{line}");
}

/// Scenario: The daemon reads 64 KiB every 400 ms, so every write of the hook moves within its 500 ms idle timeout and only the overall watchdog can end the run. The hook exits 0 at about the 1.5 s budget and hook.log records `outcome=watchdog stage=write`.
#[spec("hooks/bound/013")]
#[test]
fn hooks_bound_013_a_slow_daemon_is_cut_by_the_watchdog() {
    let temp = test_temp::tempdir().expect("create hook directory");
    let _daemon = FakeDaemon::start(&temp.path().join("hook.sock"), Behaviour::SlowRead);
    let mut child = hook_command(temp.path(), BUDGET_MS)
        .spawn()
        .expect("spawn hook");
    let started = Instant::now();
    let feeder = feed_stdin(
        &mut child,
        pre_tool_use_bash(&big_command()).to_string().into_bytes(),
    );

    let finished = wait_with_guard(child, started);
    let _ = feeder.join();

    assert_exit_zero(&finished);
    assert!(
        finished.elapsed < WITHIN_BUDGET,
        "the hook took {:?} to end on a slow daemon",
        finished.elapsed
    );
    let line = only_hook_log_line(temp.path());
    assert_log_shape(&line);
    assert_eq!(field(&line, "outcome"), Some("watchdog"), "{line}");
    assert_eq!(field(&line, "stage"), Some("write"), "{line}");
}

/// Scenario: A live daemon reads the line the status-only `PreToolUse` hook sends. The event arrives unchanged (tool start, tool name, tool use id and the Bash command metadata), the hook exits 0, and hook.log holds one `outcome=sent` line.
#[spec("hooks/bound/014")]
#[test]
fn hooks_bound_014_a_live_daemon_gets_the_event_unchanged() {
    let temp = test_temp::tempdir().expect("create hook directory");
    let daemon = FakeDaemon::start(&temp.path().join("hook.sock"), Behaviour::Collect);
    let command = format!("echo {MARKER}");
    let mut child = hook_command(temp.path(), BUDGET_MS)
        .spawn()
        .expect("spawn hook");
    let started = Instant::now();
    let feeder = feed_stdin(
        &mut child,
        pre_tool_use_bash(&command).to_string().into_bytes(),
    );

    let finished = wait_with_guard(child, started);
    let _ = feeder.join();

    assert_exit_zero(&finished);
    let connections = daemon.wait_for_connections(1, Duration::from_secs(5));
    assert_eq!(
        connections.len(),
        1,
        "the daemon must see exactly one connection: {connections:?}"
    );
    let lines: Vec<&str> = connections[0].lines().collect();
    assert_eq!(lines.len(), 1, "one event line expected: {connections:?}");
    let event: Value = serde_json::from_str(lines[0]).expect("parse the delivered AgentEvent");
    assert_eq!(event["event_type"], json!("tool_start"), "{event}");
    assert_eq!(event["tool_name"], json!("Bash"), "{event}");
    assert_eq!(
        event["metadata"]["tool_use_id"],
        json!(TOOL_USE_ID),
        "{event}"
    );
    assert_eq!(event["metadata"]["bash_command"], json!(command), "{event}");

    let line = only_hook_log_line(temp.path());
    assert_eq!(field(&line, "outcome"), Some("sent"), "{line}");
    assert_eq!(field(&line, "exit"), Some("0"), "{line}");
    assert!(
        !line.contains(MARKER),
        "hook.log leaked command text: {line}"
    );
}

/// Scenario: A `PermissionRequest` that asks a question is held on the daemon connection. With the watchdog budget set to 200 ms, the hook still waits until the daemon closes the connection at 800 ms, then sends the plain event and exits 0. hook.log records `class=gated outcome=passthrough` and no watchdog.
#[spec("hooks/bound/015")]
#[test]
fn hooks_bound_015_a_permission_request_is_not_cut_by_the_watchdog() {
    let temp = test_temp::tempdir().expect("create hook directory");
    let _daemon = FakeDaemon::start(&temp.path().join("hook.sock"), Behaviour::HoldThenClose);
    let mut child = hook_command(temp.path(), "200")
        .spawn()
        .expect("spawn hook");
    let started = Instant::now();
    let feeder = feed_stdin(
        &mut child,
        permission_request_question().to_string().into_bytes(),
    );

    let finished = wait_with_guard(child, started);
    let _ = feeder.join();

    assert_exit_zero(&finished);
    assert!(
        finished.elapsed >= Duration::from_millis(800),
        "the hold ended after {:?}: the watchdog cut a held PermissionRequest",
        finished.elapsed
    );
    let line = only_hook_log_line(temp.path());
    assert_eq!(field(&line, "class"), Some("gated"), "{line}");
    assert_eq!(field(&line, "outcome"), Some("passthrough"), "{line}");
    assert!(!line.contains("watchdog"), "{line}");
}

/// Scenario: A `StopFailure` with `error=rate_limit` makes the hook read the session transcript while it builds the event, and the transcript holds no API-error record, so the read is retried three times, 100 ms apart. With the watchdog budget set to 150 ms the watchdog fires inside that build, so the hook exits 0 and hook.log holds one `outcome=watchdog stage=build` line, with no daemon and no command text.
#[spec("hooks/bound/016")]
#[test]
fn hooks_bound_016_a_slow_event_build_is_cut_by_the_watchdog() {
    let temp = test_temp::tempdir().expect("create hook directory");
    let transcript = temp.path().join("session.jsonl");
    std::fs::write(&transcript, "{\"type\":\"user\"}\n").expect("write the transcript");
    let payload = json!({
        "session_id": SESSION,
        "transcript_path": transcript,
        "cwd": "/home/user/code/wt",
        "permission_mode": "default",
        "hook_event_name": "StopFailure",
        "error": "rate_limit",
    });
    let mut child = hook_command(temp.path(), "150")
        .spawn()
        .expect("spawn hook");
    let started = Instant::now();
    let feeder = feed_stdin(&mut child, payload.to_string().into_bytes());

    let finished = wait_with_guard(child, started);
    let _ = feeder.join();

    assert_exit_zero(&finished);
    assert!(
        finished.elapsed < WITHIN_BUDGET,
        "the hook took {:?} to end while it built the event",
        finished.elapsed
    );
    let line = only_hook_log_line(temp.path());
    assert_log_shape(&line);
    assert_eq!(field(&line, "event"), Some("StopFailure"), "{line}");
    assert_eq!(field(&line, "outcome"), Some("watchdog"), "{line}");
    assert_eq!(field(&line, "stage"), Some("build"), "{line}");
}
