//! End-to-end TUI integration tests: drives the real `pckr` binary running
//! inside a pane of an isolated, throwaway tmux server (`tmux -L <socket>`,
//! `-f /dev/null` so no user `~/.tmux.conf` leaks in), asserting on
//! `capture-pane -p` output and on `tmux list-sessions` / git worktree
//! state.
//!
//! SAFETY: every session created here gets `-c <fresh temp dir>` as its
//! start directory, NEVER the repo/checkout that this test binary itself
//! lives in. pckr's kill flow removes worktrees at the session path, and a
//! test session rooted in a real checkout could delete it — this exact
//! accident happened once in the predecessor project. `fresh_dir` always
//! allocates a brand-new directory under `std::env::temp_dir()`.
//!
//! Each test uses its own uniquely-named tmux socket (so its own private
//! server), but a process-wide mutex still serializes test bodies: spawning
//! several throwaway tmux servers at once is more prone to flakiness (CI
//! resource contention, tmux server startup races) than running them one at
//! a time, and these tests are not performance-sensitive.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static SERIAL: Mutex<()> = Mutex::new(());

fn pckr_bin() -> &'static str {
    env!("CARGO_BIN_EXE_pckr")
}

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A brand-new, empty directory under `std::env::temp_dir()`. Never the
/// current directory, never any ancestor of this repo — see module-level
/// SAFETY note.
fn fresh_dir(label: &str) -> PathBuf {
    let n = DIR_COUNTER.fetch_add(1, Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!(
        "pckr-tui-it-dir-{label}-{}-{n}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path).expect("failed to create fresh temp dir");
    path
}

/// Runs a git command against `dir`, panicking with stderr on failure. Test
/// fixture setup only.
fn git(dir: &Path, args: &[&str]) -> Output {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("failed to spawn git {args:?}: {e}"));
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn git_commit(dir: &Path, message: &str) {
    git(
        dir,
        &[
            "-c",
            "user.email=test@test",
            "-c",
            "user.name=test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            message,
        ],
    );
}

/// An isolated throwaway tmux server on its own `-L` socket. Every method
/// targets this socket only; `Drop` kills the server (best-effort) so a
/// failing assertion never leaks a server process.
struct TestServer {
    socket: String,
}

static SOCKET_COUNTER: AtomicU64 = AtomicU64::new(0);

impl TestServer {
    fn new(label: &str) -> Self {
        let n = SOCKET_COUNTER.fetch_add(1, Ordering::SeqCst);
        let socket = format!("pckr-tui-it-{label}-{}-{n}", std::process::id());
        TestServer { socket }
    }

    fn tmux(&self) -> Command {
        let mut cmd = Command::new("tmux");
        cmd.args(["-L", &self.socket, "-f", "/dev/null"]);
        cmd
    }

    fn tmux_ok(&self, args: &[&str]) -> Output {
        let out = self
            .tmux()
            .args(args)
            .output()
            .unwrap_or_else(|e| panic!("failed to spawn tmux {args:?}: {e}"));
        assert!(
            out.status.success(),
            "tmux {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    /// Starts (or, after the first call, adds to) a session on this server,
    /// rooted at `dir` (which MUST be a fresh temp directory — see the
    /// module-level SAFETY note), running `argv` as the pane's command
    /// instead of the default shell. Passed as separate argv elements (not
    /// a single shell string) so tmux execs it directly with no shell
    /// quoting to worry about.
    fn new_session(&self, name: &str, dir: &Path, argv: &[&str]) {
        let mut args = vec![
            "new-session",
            "-d",
            "-x",
            "180",
            "-y",
            "40",
            "-s",
            name,
            "-c",
            dir.to_str().expect("non-utf8 temp dir path"),
        ];
        args.extend_from_slice(argv);
        self.tmux_ok(&args);
    }

    fn capture_pane(&self, target: &str) -> String {
        let out = self
            .tmux()
            .args(["capture-pane", "-p", "-t", target])
            .output()
            .expect("capture-pane failed to spawn");
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    /// Sends `text` as literal characters (via `send-keys -l`), i.e. typed
    /// input rather than a key-name lookup.
    fn send_literal(&self, target: &str, text: &str) {
        self.tmux_ok(&["send-keys", "-t", target, "-l", text]);
    }

    /// Sends a named key (e.g. `"Escape"`, `"Enter"`), NOT run through the
    /// literal (`-l`) path.
    fn send_key(&self, target: &str, key: &str) {
        self.tmux_ok(&["send-keys", "-t", target, key]);
    }

    fn set_option(&self, target: &str, option: &str, value: &str) {
        self.tmux_ok(&["set-option", "-t", target, option, value]);
    }

    fn session_names(&self) -> Vec<String> {
        let out = self
            .tmux()
            .args(["list-sessions", "-F", "#{session_name}"])
            .output()
            .expect("list-sessions failed to spawn");
        if !out.status.success() {
            return Vec::new();
        }
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|s| s.to_string())
            .collect()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = self.tmux().arg("kill-server").output();
    }
}

/// Polls `capture()` every 100ms until `predicate` holds, or panics
/// (including the last captured text) after `timeout`.
fn wait_for(
    timeout: Duration,
    mut capture: impl FnMut() -> String,
    predicate: impl Fn(&str) -> bool,
) -> String {
    let start = Instant::now();
    loop {
        let last = capture();
        if predicate(&last) {
            return last;
        }
        if start.elapsed() >= timeout {
            panic!(
                "condition not met within {:?}; last capture-pane output:\n{}",
                timeout, last
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// pckr launches into the tiled view. Flat-view tests need the flat
/// picker on screen before they can drive it, so this waits for the
/// tiles help line to confirm launch landed on `View::Tiles`, sends the `t`
/// toggle, then waits for the flat `NORMAL` help line to confirm the switch
/// completed.
fn enter_flat_view(server: &TestServer, target: &str) {
    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane(target),
        |t| t.contains("TILES —"),
    );
    server.send_literal(target, "t");
    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane(target),
        |t| t.contains("NORMAL — enter:switch"),
    );
}

/// Shell argv that runs pckr inside a pane against `socket`, staying alive
/// (pckr itself blocks in its event loop until quit/switch/kill-and-exit).
fn pckr_argv(socket: &str) -> [String; 3] {
    [
        "sh".to_string(),
        "-c".to_string(),
        format!("TMUX_PICKER_SOCKET={socket} {}", pckr_bin()),
    ]
}

/// Writes a fresh, executable stub binary shell script (mode 0o755) into a new
/// `fresh_dir` and returns that directory. The script body is `#!/bin/sh`
/// followed verbatim by `script_body` (so it can print output and/or `exit <n>`).
/// Callers put this directory FIRST on `PATH` when launching the pckr pane
/// so the pckr process's subprocess calls resolve to this stub rather than
/// any real binary on the host.
fn stub_bin_dir(label: &str, bin_name: &str, script_body: &str) -> PathBuf {
    let dir = fresh_dir(label);
    let script_path = dir.join(bin_name);
    std::fs::write(&script_path, format!("#!/bin/sh\n{script_body}\n")).unwrap();
    let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&script_path, perms).unwrap();
    dir
}

/// Writes a fresh, executable stub `tm` shell script. See `stub_bin_dir`.
fn stub_tm_dir(label: &str, script_body: &str) -> PathBuf {
    stub_bin_dir(label, "tm", script_body)
}

/// Like `pckr_argv`, but prepends `stub_dir` to `PATH` so the pckr process
/// (and anything it shells out to, e.g. `tm runs kill-safety` or `gh`)
/// sees stub binaries such as `tm` or `gh` first. The current process's own
/// `PATH` (which includes the nix dev shell's tmux/git) is preserved after
/// it, via `env PATH=<stub>:<PATH> ...`.
fn pckr_argv_with_stub(socket: &str, stub_dir: &Path) -> [String; 3] {
    let current_path = std::env::var("PATH").unwrap_or_default();
    [
        "sh".to_string(),
        "-c".to_string(),
        format!(
            "TMUX_PICKER_SOCKET={socket} PATH={}:{current_path} {}",
            stub_dir.display(),
            pckr_bin()
        ),
    ]
}

/// Like `pckr_argv`, but writes pckr's exit code to `marker_path` afterward
/// so tests can observe clean process exit by reading a file directly.
///
/// This deliberately does NOT rely on `capture-pane` to observe the exit:
/// on the tmux build this suite was developed against (3.7b), a pane whose
/// process has exited — even with `remain-on-exit on` set well before the
/// process exits — reliably renders as a blank screen plus the "Pane is
/// dead" placeholder, with none of the pane's actual last output visible.
/// Writing straight to a file sidesteps that entirely.
fn pckr_argv_with_exit_marker(socket: &str, marker_path: &Path) -> [String; 3] {
    [
        "sh".to_string(),
        "-c".to_string(),
        format!(
            "TMUX_PICKER_SOCKET={socket} {}; echo $? > {}",
            pckr_bin(),
            marker_path.display()
        ),
    ]
}

/// Finds the column offset of `header_word` in `header_line`, then extracts the
/// substring starting at that offset from `data_line`, verifying it begins with
/// `expected_value`. Panics with context if not found.
fn assert_column_value(
    header_line: &str,
    header_word: &str,
    data_line: &str,
    expected_value: &str,
) {
    let offset = header_line.find(header_word).unwrap_or_else(|| {
        panic!(
            "header word '{}' not found in: {}",
            header_word, header_line
        )
    });
    let data_at_column = data_line.chars().skip(offset).collect::<String>();
    assert!(
        data_at_column.starts_with(expected_value),
        "at column offset {} (header '{}'): expected '{}' but got '{}'",
        offset,
        header_word,
        expected_value,
        data_at_column.split_whitespace().next().unwrap_or("")
    );
}

// --- (a) list rendering ------------------------------------------------

#[test]
fn list_rendering_shows_header_help_sessions_and_current_marker() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("list");

    let dir_a = fresh_dir("list-a");
    let dir_b = fresh_dir("list-b");
    let dir_host = fresh_dir("list-host");

    server.new_session("session-a", &dir_a, &["sh"]);
    server.new_session("session-b", &dir_b, &["sh"]);
    let argv = pckr_argv(&server.socket);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("pckr-host", &dir_host, &argv_ref);

    enter_flat_view(&server, "pckr-host");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("session-a") && t.contains("session-b") && t.contains("pckr-host"),
    );

    assert!(text.contains(
        "NORMAL — enter:switch | x:kill | o:pr | r:refresh | g:root | t:tiles | 1-9:jump | i:filter | q/esc:quit | [merged]=safe to close"
    ));
    assert!(text.contains("SESSION"), "header must be rendered:\n{text}");
    assert!(text.contains("[N] session >"));
    assert!(
        text.contains("* "),
        "current session (pckr-host) must show the marker:\n{text}"
    );

    server.send_key("pckr-host", "q");
}

// --- (b) ATTN contract ---------------------------------------------------

#[test]
fn attn_column_renders_picker_status_and_picker_server() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("attn");

    let dir_a = fresh_dir("attn-a");
    let dir_b = fresh_dir("attn-b");
    let dir_host = fresh_dir("attn-host");

    server.new_session("session-a", &dir_a, &["sh"]);
    server.new_session("session-b", &dir_b, &["sh"]);
    server.set_option("session-a", "@picker_status", "\u{2753}");
    server.set_option("session-b", "@picker_server", "\u{1f525}");

    let argv = pckr_argv(&server.socket);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("pckr-host", &dir_host, &argv_ref);

    enter_flat_view(&server, "pckr-host");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("session-a") && t.contains("session-b"),
    );

    assert!(
        text.contains('\u{2753}'),
        "@picker_status symbol must render:\n{text}"
    );
    assert!(
        text.contains('\u{1f525}'),
        "@picker_server symbol must render:\n{text}"
    );

    server.send_key("pckr-host", "q");
}

#[test]
fn runner_column_renders_picker_runner() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("runner");

    let dir_a = fresh_dir("runner-a");
    let dir_b = fresh_dir("runner-b");
    let dir_host = fresh_dir("runner-host");

    server.new_session("session-a", &dir_a, &["sh"]);
    server.new_session("session-b", &dir_b, &["sh"]);
    server.set_option("session-a", "@picker_runner", "claude");
    server.set_option("session-b", "@picker_runner", "opencode");

    let argv = pckr_argv(&server.socket);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("pckr-host", &dir_host, &argv_ref);

    enter_flat_view(&server, "pckr-host");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("session-a") && t.contains("session-b"),
    );

    assert!(
        text.contains("RUNNER"),
        "RUNNER header must render:\n{text}"
    );
    assert!(
        text.contains("claude"),
        "@picker_runner claude must render:\n{text}"
    );
    assert!(
        text.contains("opencode"),
        "@picker_runner opencode must render:\n{text}"
    );

    // None of the dirs are git repos, so every session shares project `-`
    // and lands in a single tile; drilling in lists all of them.
    server.send_literal("pckr-host", "t");

    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("TILES —"),
    );

    server.send_key("pckr-host", "Enter");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("SESSIONS —") && t.contains("session-a"),
    );

    assert!(
        text.contains("RUNNER"),
        "RUNNER header must render in drilled view:\n{text}"
    );
    assert!(
        text.contains("claude") && text.contains("opencode"),
        "runner tokens must render in drilled view:\n{text}"
    );

    server.send_key("pckr-host", "q");
}

#[test]
fn phase_column_renders_picker_phase_in_flat_and_drilled_views() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("phase");

    let dir_a = fresh_dir("phase-a");
    let dir_b = fresh_dir("phase-b");
    let dir_host = fresh_dir("phase-host");

    server.new_session("session-a", &dir_a, &["sh"]);
    server.new_session("session-b", &dir_b, &["sh"]);
    server.set_option("session-a", "@picker_phase", "started");

    let argv = pckr_argv(&server.socket);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("pckr-host", &dir_host, &argv_ref);

    enter_flat_view(&server, "pckr-host");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("session-a") && t.contains("session-b"),
    );

    let lines: Vec<&str> = text.lines().collect();
    let header = lines
        .iter()
        .find(|l| l.contains("PHASE"))
        .expect("PHASE header must be present");

    // Check phase column values in flat view
    let a_line = lines
        .iter()
        .find(|l| l.contains("session-a"))
        .expect("session-a must be present");
    assert_column_value(header, "PHASE", a_line, "started");

    let b_line = lines
        .iter()
        .find(|l| l.contains("session-b"))
        .expect("session-b must be present");
    assert_column_value(header, "PHASE", b_line, "-");

    // Drill into tiled view and check drilled list
    server.send_literal("pckr-host", "t");
    let _ = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("TILES"),
    );

    server.send_key("pckr-host", "Enter");
    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("SESSIONS") && t.contains("session-a"),
    );

    let lines: Vec<&str> = text.lines().collect();
    let header = lines
        .iter()
        .find(|l| l.contains("PHASE"))
        .expect("PHASE header must be in drilled list");

    let a_line = lines
        .iter()
        .find(|l| l.contains("session-a"))
        .expect("session-a must be in drilled list");
    assert_column_value(header, "PHASE", a_line, "started");

    let b_line = lines
        .iter()
        .find(|l| l.contains("session-b"))
        .expect("session-b must be in drilled list");
    assert_column_value(header, "PHASE", b_line, "-");

    server.send_key("pckr-host", "q");
}

#[test]
fn working_phase_shows_in_row_and_rolls_up_to_tile_active_count() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("phase-active");

    // Both sessions live in the same git repo so they land in one project
    // tile, matching how tiled_view_drill_in_and_switch groups sessions.
    let repo = fresh_dir("phase-active-repo").join("proj-aaa");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("f.txt"), "a\n").unwrap();
    git(&repo, &["add", "f.txt"]);
    git_commit(&repo, "initial");

    let dir_host = fresh_dir("phase-active-host");

    server.new_session("sess-a1", &repo, &["sh"]);
    server.new_session("sess-a2", &repo, &["sh"]);
    server.set_option("sess-a1", "@picker_phase", "working");

    let argv = pckr_argv(&server.socket);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("pckr-host", &dir_host, &argv_ref);
    enter_flat_view(&server, "pckr-host");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("sess-a1") && t.contains("sess-a2"),
    );

    let lines: Vec<&str> = text.lines().collect();
    let header = lines
        .iter()
        .find(|l| l.contains("PHASE"))
        .expect("PHASE header must be present");

    let a1_line = lines
        .iter()
        .find(|l| l.contains("sess-a1"))
        .expect("sess-a1 must be present");
    assert_column_value(header, "PHASE", a1_line, "working");

    let a2_line = lines
        .iter()
        .find(|l| l.contains("sess-a2"))
        .expect("sess-a2 must be present");
    assert_column_value(header, "PHASE", a2_line, "-");

    // Switch to the tiled view and check the roll-up counts the one
    // `working` session as active.
    server.send_literal("pckr-host", "t");
    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("TILES —") && t.contains("proj-aaa") && t.contains("1 active"),
    );
    assert!(
        text.contains("2 sess") && text.contains("0 unmerged") && text.contains("1 active"),
        "tile roll-up must show session, unmerged, and active counts:\n{text}"
    );

    server.send_key("pckr-host", "q");
}

#[test]
fn usage_header_renders_picker_usage_and_rereads_on_refresh() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("usage");

    let stub_dir = stub_tm_dir(
        "usage-safe-stub",
        "echo safe\necho classified as safe by stub\nexit 0",
    );

    let dir_session = fresh_dir("usage-session");
    let dir_host = fresh_dir("usage-host");

    // Create session-a and set the global usage option before starting pckr-host.
    server.new_session("session-a", &dir_session, &["sh"]);
    server.tmux_ok(&["set-option", "-g", "@picker_usage", "claude 62%"]);

    let argv = pckr_argv_with_stub(&server.socket, &stub_dir);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("pckr-host", &dir_host, &argv_ref);

    enter_flat_view(&server, "pckr-host");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("session-a") && t.contains("claude 62%"),
    );

    assert!(
        text.contains("session-a"),
        "session-a must be rendered:\n{text}"
    );
    assert!(
        text.contains("claude 62%"),
        "@picker_usage must be rendered:\n{text}"
    );

    // Update the usage option, then press `r` to refresh the list.
    server.tmux_ok(&["set-option", "-g", "@picker_usage", "claude 40%"]);
    server.send_literal("pckr-host", "r");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("claude 40%"),
    );

    assert!(
        text.contains("claude 40%"),
        "@picker_usage must update to new value after refresh:\n{text}"
    );

    server.send_key("pckr-host", "q");
}

#[test]
fn pr_column_renders_picker_pr_in_flat_and_drilled_views() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("pr-column");

    let dir_a = fresh_dir("pr-a");
    let dir_b = fresh_dir("pr-b");
    let dir_host = fresh_dir("pr-host");

    server.new_session("session-a", &dir_a, &["sh"]);
    server.new_session("session-b", &dir_b, &["sh"]);
    server.set_option("session-a", "@picker_pr", "ci:pass rev:1/1");

    let argv = pckr_argv(&server.socket);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("pckr-host", &dir_host, &argv_ref);

    enter_flat_view(&server, "pckr-host");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("session-a") && t.contains("session-b"),
    );

    // Check PR column is present in flat view
    assert!(
        text.contains("ci:pass rev:1/1"),
        "PR value must render in flat view:\n{text}"
    );
    assert!(
        text.contains("STATUS  PR"),
        "PR column header must appear in flat view:\n{text}"
    );

    // Switch to tiled view
    server.send_literal("pckr-host", "t");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("TILES —"),
    );
    assert!(text.contains("TILES —"));

    // Drill into the first tile (session-a's project)
    server.send_key("pckr-host", "Enter");

    // Wait for drilled view to load and check PR value is present
    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("session-a") && t.contains("SESSIONS —"),
    );

    assert!(
        text.contains("ci:pass rev:1/1"),
        "PR value must render in drilled view:\n{text}"
    );

    // Quit with 'q'
    server.send_key("pckr-host", "q");
}

// --- (b2) AGE column ------

#[test]
fn age_column_renders_minutes_since_picker_last_active() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("age");

    let dir_a = fresh_dir("age-a");
    let dir_b = fresh_dir("age-b");
    let dir_host = fresh_dir("age-host");

    server.new_session("session-a", &dir_a, &["sh"]);
    server.new_session("session-b", &dir_b, &["sh"]);

    // Set @picker_last_active on session-a to 180 seconds ago (3 minutes).
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("time went backwards")
        .as_secs();
    let last_active = now.saturating_sub(180);
    server.set_option("session-a", "@picker_last_active", &last_active.to_string());
    // Leave session-b's @picker_last_active unset.

    let argv = pckr_argv(&server.socket);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("pckr-host", &dir_host, &argv_ref);

    enter_flat_view(&server, "pckr-host");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("session-a") && t.contains("session-b") && t.contains("AGE"),
    );

    // Find the line with session-a and check it contains 3m or 4m.
    let session_a_line = text
        .lines()
        .find(|l| l.contains("session-a"))
        .expect("session-a line must be rendered");
    assert!(
        session_a_line.contains("3m") || session_a_line.contains("4m"),
        "session-a line must show age as 3m or 4m; line: {session_a_line}"
    );

    // Find the line with session-b and check it does NOT contain 3m or 4m.
    let session_b_line = text
        .lines()
        .find(|l| l.contains("session-b"))
        .expect("session-b line must be rendered");
    assert!(
        !session_b_line.contains("3m") && !session_b_line.contains("4m"),
        "session-b line must not show 3m or 4m (age is unset); line: {session_b_line}"
    );

    server.send_key("pckr-host", "q");
}

#[test]
fn blocked_phase_shows_in_row_and_marks_the_tile() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("phase-blocked");

    // Both sessions live in the same git repo so they land in one project
    // tile, matching how tiled_view_drill_in_and_switch groups sessions.
    let repo = fresh_dir("phase-blocked-repo").join("proj-bbb");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("f.txt"), "b\n").unwrap();
    git(&repo, &["add", "f.txt"]);
    git_commit(&repo, "initial");

    let dir_host = fresh_dir("phase-blocked-host");

    server.new_session("sess-b1", &repo, &["sh"]);
    server.new_session("sess-b2", &repo, &["sh"]);
    server.set_option("sess-b1", "@picker_phase", "blocked");

    let argv = pckr_argv(&server.socket);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("pckr-host", &dir_host, &argv_ref);
    enter_flat_view(&server, "pckr-host");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("sess-b1") && t.contains("sess-b2"),
    );

    let lines: Vec<&str> = text.lines().collect();
    let header = lines
        .iter()
        .find(|l| l.contains("PHASE"))
        .expect("PHASE header must be present");

    let b1_line = lines
        .iter()
        .find(|l| l.contains("sess-b1"))
        .expect("sess-b1 must be present");
    assert_column_value(header, "PHASE", b1_line, "blocked");

    let b2_line = lines
        .iter()
        .find(|l| l.contains("sess-b2"))
        .expect("sess-b2 must be present");
    assert_column_value(header, "PHASE", b2_line, "-");

    // Switch to the tiled view and check the tile shows [1 blocked] marker.
    server.send_literal("pckr-host", "t");
    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("TILES —") && t.contains("[1 blocked]"),
    );

    // Assert [1 blocked] appears exactly once
    assert_eq!(
        text.matches("blocked").count(),
        1,
        "tile must show [1 blocked] exactly once:\n{text}"
    );

    // Assert no active sessions (blocked is not active) and two sessions total
    assert!(
        text.contains("2 sess") && text.contains("0 active"),
        "tile roll-up must show 2 sessions and 0 active:\n{text}"
    );

    server.send_key("pckr-host", "q");
}

// --- (c) modal safety -----------------------------------------------------

#[test]
fn insert_mode_edits_filter_and_never_kills_a_session() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("modal");

    let dir_a = fresh_dir("modal-a");
    let dir_host = fresh_dir("modal-host");

    server.new_session("session-a", &dir_a, &["sh"]);
    let argv = pckr_argv(&server.socket);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("pckr-host", &dir_host, &argv_ref);

    enter_flat_view(&server, "pckr-host");

    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("[N] session >"),
    );

    server.send_literal("pckr-host", "i");
    server.send_literal("pckr-host", "x");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("[I] filter > x"),
    );
    assert!(text.contains("[I] filter > x"));
    assert!(text.contains("INSERT — type to filter | enter:switch | esc:normal mode"));

    let sessions = server.session_names();
    assert!(
        sessions.contains(&"session-a".to_string()),
        "typing 'x' in insert mode must not kill a session; sessions: {sessions:?}"
    );
    assert!(
        sessions.contains(&"pckr-host".to_string()),
        "typing 'x' in insert mode must not kill the host session; sessions: {sessions:?}"
    );

    // tmux `capture-pane` trims trailing whitespace from each line, so the
    // trailing space in the literal prompt text (`"[N] session > "`) never
    // survives capture — match without it.
    server.send_key("pckr-host", "Escape");
    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("[N] session >"),
    );
    assert!(text.contains("[N] session >"));

    server.send_key("pckr-host", "q");
}

// --- (d) kill + worktree cleanup -------------------------------------------

#[test]
fn kill_removes_session_worktree_directory_and_worktree_registration_when_tier_is_safe() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("kill");

    let stub_dir = stub_tm_dir(
        "kill-safe-stub",
        "echo safe\necho classified as safe by stub\nexit 0",
    );

    // A real git repo + linked worktree, both under fresh temp dirs — never
    // this test binary's own checkout (see module-level SAFETY note).
    let main_repo = fresh_dir("kill-main-repo");
    git(&main_repo, &["init", "-q", "-b", "main"]);
    std::fs::write(main_repo.join("f.txt"), "x\n").unwrap();
    git(&main_repo, &["add", "f.txt"]);
    git_commit(&main_repo, "initial");

    let worktree_dir = fresh_dir("kill-worktree");
    // `worktree add` requires the target not already exist as a non-empty
    // dir when created fresh by git itself, so remove the placeholder first.
    std::fs::remove_dir(&worktree_dir).unwrap();
    git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-q",
            worktree_dir.to_str().unwrap(),
            "-b",
            "wt-branch",
        ],
    );
    assert!(worktree_dir.join(".git").is_file());

    let dir_host = fresh_dir("kill-host");
    server.new_session("wt-target", &worktree_dir, &["sh"]);
    let argv = pckr_argv_with_stub(&server.socket, &stub_dir);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("pckr-host", &dir_host, &argv_ref);

    enter_flat_view(&server, "pckr-host");

    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("wt-target"),
    );

    // Selection starts on row 0 (pckr-host, the current session). Move down
    // once to select wt-target, then kill it. Killing the current session
    // is a silent no-op in pckr, so we must not select row 0.
    server.send_literal("pckr-host", "j");
    server.send_literal("pckr-host", "x");

    wait_for(
        DEFAULT_TIMEOUT,
        || server.session_names().join(","),
        |names| !names.split(',').any(|n| n == "wt-target"),
    );

    let sessions = server.session_names();
    assert!(
        !sessions.contains(&"wt-target".to_string()),
        "wt-target session must be gone after kill; sessions: {sessions:?}"
    );
    // pckr kills the tmux session before it runs `git worktree remove`, so
    // the directory can outlive the session by a moment.
    wait_for(
        DEFAULT_TIMEOUT,
        || worktree_dir.exists().to_string(),
        |exists| exists == "false",
    );

    let worktree_list =
        String::from_utf8_lossy(&git(&main_repo, &["worktree", "list"]).stdout).to_string();
    assert!(
        !worktree_list.contains(worktree_dir.to_str().unwrap()),
        "git worktree list must no longer show the removed worktree:\n{worktree_list}"
    );

    // The safe tier must not leave a confirmation prompt on screen after
    // the kill completes (the full capture history isn't observable, so
    // this is the closest available "never prompted" assertion).
    let text = server.capture_pane("pckr-host");
    assert!(
        !text.contains("y=kill"),
        "safe tier must never enter confirmation mode:\n{text}"
    );

    server.send_key("pckr-host", "q");
}

#[test]
fn slow_kill_safety_check_does_not_freeze_the_picker() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("killslowtm");

    // A `tm` that takes 3s, the way the real one does while it asks GitHub
    // about the session's pull request.
    let stub_dir = stub_tm_dir("kill-slow-stub", "sleep 3\necho safe\necho merged\nexit 0");

    let dir_target = fresh_dir("killslowtm-target");
    let dir_host = fresh_dir("killslowtm-host");
    server.new_session("slow-target", &dir_target, &["sh"]);
    let argv = pckr_argv_with_stub(&server.socket, &stub_dir);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("pckr-host", &dir_host, &argv_ref);

    enter_flat_view(&server, "pckr-host");
    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("slow-target"),
    );

    server.send_literal("pckr-host", "j");
    server.send_literal("pckr-host", "x");
    // The picker still answers keys while the check runs: i enters INSERT
    // mode well before tm returns.
    server.send_literal("pckr-host", "i");
    wait_for(
        Duration::from_millis(1500),
        || server.capture_pane("pckr-host"),
        |t| t.contains("[I] filter >"),
    );
    assert!(
        server.session_names().contains(&"slow-target".to_string()),
        "nothing is killed before the check says safe"
    );
    server.send_key("pckr-host", "Escape");

    // Once tm says safe, the session is killed with no prompt.
    wait_for(
        DEFAULT_TIMEOUT,
        || server.session_names().join(","),
        |names| !names.split(',').any(|n| n == "slow-target"),
    );
    assert!(!server
        .capture_pane("pckr-host")
        .contains("any other key=cancel"));

    server.send_key("pckr-host", "q");
}

#[test]
fn kill_runs_in_background_so_several_sessions_close_without_waiting() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("killbg");

    let stub_dir = stub_tm_dir(
        "killbg-safe-stub",
        "echo safe\necho classified as safe by stub\nexit 0",
    );

    let dir_a = fresh_dir("killbg-a");
    let dir_b = fresh_dir("killbg-b");
    let dir_c = fresh_dir("killbg-c");
    let dir_host = fresh_dir("killbg-host");
    server.new_session("bg-a", &dir_a, &["sh"]);
    server.new_session("bg-b", &dir_b, &["sh"]);
    server.new_session("bg-c", &dir_c, &["sh"]);
    let argv = pckr_argv_with_stub(&server.socket, &stub_dir);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("pckr-host", &dir_host, &argv_ref);

    enter_flat_view(&server, "pckr-host");
    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("bg-c"),
    );

    // Rows sort alphabetically: bg-a, bg-b, bg-c, pckr-host. Mark bg-a and
    // bg-b one after the other, without waiting for either kill to finish.
    server.send_literal("pckr-host", "x");
    server.send_literal("pckr-host", "j");
    server.send_literal("pckr-host", "x");

    wait_for(
        DEFAULT_TIMEOUT,
        || server.session_names().join(","),
        |names| !names.split(',').any(|n| n == "bg-a" || n == "bg-b"),
    );
    let sessions = server.session_names();
    assert!(
        sessions.contains(&"bg-c".to_string()),
        "only the marked sessions may be killed; sessions: {sessions:?}"
    );

    // The picker does not reload after a kill, so the closed rows stay on
    // screen until `r`.
    let text = server.capture_pane("pckr-host");
    assert!(
        text.contains("bg-a") && text.contains("bg-b"),
        "closed rows must stay listed until a refresh:\n{text}"
    );

    server.send_literal("pckr-host", "r");
    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| !t.contains("bg-a") && !t.contains("bg-b"),
    );
    assert!(
        text.contains("bg-c"),
        "refresh must keep the session that was not killed:\n{text}"
    );

    server.send_key("pckr-host", "q");
}

#[test]
fn kill_prompts_and_respects_decline_then_confirm_when_tier_is_live_run() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("killliverun");

    let stub_dir = stub_tm_dir(
        "kill-liverun-stub",
        "echo live-run\necho a test is running in this session\nexit 0",
    );

    // A real git repo + linked worktree, both under fresh temp dirs — never
    // this test binary's own checkout (see module-level SAFETY note).
    let main_repo = fresh_dir("killliverun-main-repo");
    git(&main_repo, &["init", "-q", "-b", "main"]);
    std::fs::write(main_repo.join("f.txt"), "x\n").unwrap();
    git(&main_repo, &["add", "f.txt"]);
    git_commit(&main_repo, "initial");

    let worktree_dir = fresh_dir("killliverun-worktree");
    std::fs::remove_dir(&worktree_dir).unwrap();
    git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-q",
            worktree_dir.to_str().unwrap(),
            "-b",
            "wt-branch",
        ],
    );
    assert!(worktree_dir.join(".git").is_file());

    let dir_host = fresh_dir("killliverun-host");
    server.new_session("wt-target", &worktree_dir, &["sh"]);
    let argv = pckr_argv_with_stub(&server.socket, &stub_dir);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("pckr-host", &dir_host, &argv_ref);

    enter_flat_view(&server, "pckr-host");

    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("wt-target"),
    );

    // Row 0 is pckr-host (the current session, never selectable for kill);
    // move down once to select wt-target.
    server.send_literal("pckr-host", "j");
    server.send_literal("pckr-host", "x");

    // The check runs in the background. A tier that is not safe unstrikes
    // the row and asks for a second x instead of opening a prompt by itself.
    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("press x again to confirm") && t.contains("live run"),
    );
    assert!(!server
        .capture_pane("pckr-host")
        .contains("any other key=cancel"));
    server.send_literal("pckr-host", "x");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("y=kill  any other key=cancel") && t.contains("[live run]"),
    );
    assert!(
        text.contains("Kill 'wt-target' + worktree? [live run]"),
        "confirm prompt must show the live-run label:\n{text}"
    );

    // Decline with 'n' (one of "any other key"): must cancel back to NORMAL,
    // leaving the session and worktree untouched.
    server.send_literal("pckr-host", "n");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("NORMAL — enter:switch"),
    );
    assert!(
        !text.contains("y=kill"),
        "declining must return to NORMAL mode, not linger in confirm mode:\n{text}"
    );

    let sessions = server.session_names();
    assert!(
        sessions.contains(&"wt-target".to_string()),
        "declining the kill must leave wt-target alive; sessions: {sessions:?}"
    );
    assert!(
        worktree_dir.exists(),
        "declining the kill must leave the worktree directory in place"
    );
    let worktree_list =
        String::from_utf8_lossy(&git(&main_repo, &["worktree", "list"]).stdout).to_string();
    assert!(
        worktree_list.contains(worktree_dir.to_str().unwrap()),
        "declining the kill must leave the worktree registered:\n{worktree_list}"
    );

    // Now confirm: press x again, wait for the prompt, then 'y'.
    server.send_literal("pckr-host", "x");
    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("y=kill  any other key=cancel") && t.contains("[live run]"),
    );
    server.send_literal("pckr-host", "y");

    wait_for(
        DEFAULT_TIMEOUT,
        || server.session_names().join(","),
        |names| !names.split(',').any(|n| n == "wt-target"),
    );

    let sessions = server.session_names();
    assert!(
        !sessions.contains(&"wt-target".to_string()),
        "confirming the kill must remove wt-target; sessions: {sessions:?}"
    );
    // The kill runs in a background process that removes the worktree after
    // it kills the session, so the directory can outlive the session.
    wait_for(
        DEFAULT_TIMEOUT,
        || worktree_dir.exists().to_string(),
        |exists| exists == "false",
    );
    let worktree_list =
        String::from_utf8_lossy(&git(&main_repo, &["worktree", "list"]).stdout).to_string();
    assert!(
        !worktree_list.contains(worktree_dir.to_str().unwrap()),
        "confirming the kill must deregister the worktree:\n{worktree_list}"
    );

    server.send_key("pckr-host", "q");
}

#[test]
fn kill_prompts_with_root_session_label_and_escape_cancels() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("killroot");

    let stub_dir = stub_tm_dir(
        "kill-root-stub",
        "echo root-session\necho this is the root checkout\nexit 0",
    );

    let dir_target = fresh_dir("killroot-target");
    let dir_host = fresh_dir("killroot-host");

    server.new_session("root-target", &dir_target, &["sh"]);
    let argv = pckr_argv_with_stub(&server.socket, &stub_dir);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("pckr-host", &dir_host, &argv_ref);

    enter_flat_view(&server, "pckr-host");

    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("root-target"),
    );

    server.send_literal("pckr-host", "j");
    server.send_literal("pckr-host", "x");

    // The check runs in the background. A tier that is not safe unstrikes
    // the row and asks for a second x instead of opening a prompt by itself.
    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("press x again to confirm") && t.contains("root session"),
    );
    assert!(!server
        .capture_pane("pckr-host")
        .contains("any other key=cancel"));
    server.send_literal("pckr-host", "x");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("y=kill  any other key=cancel") && t.contains("[root session]"),
    );
    assert!(
        text.contains("Kill 'root-target' + worktree? [root session]"),
        "confirm prompt must show the root-session label:\n{text}"
    );

    server.send_key("pckr-host", "Escape");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("NORMAL — enter:switch"),
    );
    assert!(
        !text.contains("y=kill"),
        "Escape must return to NORMAL mode:\n{text}"
    );

    let sessions = server.session_names();
    assert!(
        sessions.contains(&"root-target".to_string()),
        "cancelling via Escape must leave root-target alive; sessions: {sessions:?}"
    );

    server.send_key("pckr-host", "q");
}

#[test]
fn kill_defaults_to_unclassified_label_when_tm_fails() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("killunknown");

    // A `tm` that exits non-zero must be treated as `unknown` regardless of
    // what (if anything) it printed.
    let stub_dir = stub_tm_dir("kill-unknown-stub", "exit 1");

    let dir_target = fresh_dir("killunknown-target");
    let dir_host = fresh_dir("killunknown-host");

    server.new_session("unknown-target", &dir_target, &["sh"]);
    let argv = pckr_argv_with_stub(&server.socket, &stub_dir);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("pckr-host", &dir_host, &argv_ref);

    enter_flat_view(&server, "pckr-host");

    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("unknown-target"),
    );

    server.send_literal("pckr-host", "j");
    server.send_literal("pckr-host", "x");

    // The check runs in the background. A tier that is not safe unstrikes
    // the row and asks for a second x instead of opening a prompt by itself.
    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("press x again to confirm") && t.contains("unclassified"),
    );
    assert!(!server
        .capture_pane("pckr-host")
        .contains("any other key=cancel"));
    server.send_literal("pckr-host", "x");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("y=kill  any other key=cancel") && t.contains("[unclassified]"),
    );
    assert!(
        text.contains("Kill 'unknown-target' + worktree? [unclassified]"),
        "a failing tm must default to the unclassified label:\n{text}"
    );

    server.send_key("pckr-host", "Escape");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("NORMAL — enter:switch"),
    );
    assert!(
        !text.contains("y=kill"),
        "cancel must return to NORMAL:\n{text}"
    );

    let sessions = server.session_names();
    assert!(
        sessions.contains(&"unknown-target".to_string()),
        "cancelling must leave the session alive; sessions: {sessions:?}"
    );

    server.send_key("pckr-host", "q");
}

#[test]
fn kill_preserves_dirty_worktree() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("killdirty");

    // A real git repo + linked worktree, both under fresh temp dirs — never
    // this test binary's own checkout (see module-level SAFETY note).
    let main_repo = fresh_dir("killdirty-main-repo");
    git(&main_repo, &["init", "-q", "-b", "main"]);
    std::fs::write(main_repo.join("f.txt"), "x\n").unwrap();
    git(&main_repo, &["add", "f.txt"]);
    git_commit(&main_repo, "initial");

    let worktree_dir = fresh_dir("killdirty-worktree");
    // `worktree add` requires the target not already exist as a non-empty
    // dir when created fresh by git itself, so remove the placeholder first.
    std::fs::remove_dir(&worktree_dir).unwrap();
    git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-q",
            worktree_dir.to_str().unwrap(),
            "-b",
            "wt-dirty-branch",
        ],
    );
    assert!(worktree_dir.join(".git").is_file());

    // Dirty the worktree: modify the tracked file and add an untracked one.
    std::fs::write(worktree_dir.join("f.txt"), "dirty contents\n").unwrap();
    std::fs::write(worktree_dir.join("scratch.txt"), "scratch\n").unwrap();

    server.new_session("wt-dirty", &worktree_dir, &["sh"]);
    // A decoy session created AFTER wt-dirty. Absent any attached client,
    // tmux's notion of "current session" (which the refuse-to-kill-the-
    // current-session guard consults) resolves to the most recently created
    // session — without this, wt-dirty itself would look "current" and the
    // kill would be a silent no-op, never reaching the worktree-removal
    // code at all.
    let dir_decoy = fresh_dir("killdirty-decoy");
    server.new_session("killdirty-decoy", &dir_decoy, &["sh"]);

    let output = Command::new(pckr_bin())
        .env("TMUX_PICKER_SOCKET", &server.socket)
        .args(["kill", "wt-dirty"])
        .output()
        .expect("failed to run pckr kill");
    assert!(
        output.status.success(),
        "pckr kill must always exit 0 per docs/parity.md; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    wait_for(
        DEFAULT_TIMEOUT,
        || server.session_names().join(","),
        |names| !names.split(',').any(|n| n == "wt-dirty"),
    );

    let sessions = server.session_names();
    assert!(
        !sessions.contains(&"wt-dirty".to_string()),
        "wt-dirty session must be gone after kill; sessions: {sessions:?}"
    );

    assert!(
        worktree_dir.exists(),
        "worktree directory with uncommitted/untracked changes must NOT be removed after kill"
    );

    let f_txt_contents = std::fs::read_to_string(worktree_dir.join("f.txt"))
        .expect("f.txt must still exist in the preserved worktree");
    assert_eq!(
        f_txt_contents, "dirty contents\n",
        "modified tracked file must retain its dirty contents, proving the worktree was not touched"
    );

    assert!(
        worktree_dir.join("scratch.txt").exists(),
        "untracked scratch.txt must survive since the worktree removal must be refused"
    );

    let worktree_list =
        String::from_utf8_lossy(&git(&main_repo, &["worktree", "list"]).stdout).to_string();
    assert!(
        worktree_list.contains(worktree_dir.to_str().unwrap()),
        "git worktree list must still show the dirty worktree since git must have refused removal \
and prune must not drop a worktree whose directory still exists:\n{worktree_list}"
    );
}

// --- (e) switch -------------------------------------------------------------

#[test]
fn digit_jump_switches_and_pckr_exits_cleanly() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("switch");

    let dir_a = fresh_dir("switch-a");
    let dir_host = fresh_dir("switch-host");
    let marker_dir = fresh_dir("switch-marker");
    let marker_path = marker_dir.join("exit-code");

    server.new_session("session-a", &dir_a, &["sh"]);
    let argv = pckr_argv_with_exit_marker(&server.socket, &marker_path);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("pckr-host", &dir_host, &argv_ref);

    enter_flat_view(&server, "pckr-host");

    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("session-a"),
    );

    // Row 1 (1-based) is whichever session sorts first; jumping to "1"
    // always resolves to *some* visible row and exits via Effect::Switch.
    server.send_literal("pckr-host", "1");

    // No client is ever attached to this detached test server, so
    // `tmux switch-client` has nothing to switch (best-effort, silently a
    // no-op per tmux.rs) and `tmux list-clients` is always empty here — not
    // a usable observable in this harness. What *is* observable and proves
    // the digit-jump -> Effect::Switch -> switch_client -> exit path ran to
    // completion is that the pckr process itself exits cleanly afterward,
    // which we detect via the exit-code marker file (see
    // `pckr_argv_with_exit_marker` for why not `capture-pane`).
    let exit_code = wait_for(
        DEFAULT_TIMEOUT,
        || std::fs::read_to_string(&marker_path).unwrap_or_default(),
        |t| !t.trim().is_empty(),
    );
    assert_eq!(
        exit_code.trim(),
        "0",
        "pckr must exit 0 after a digit-jump switch"
    );

    let clients = server
        .tmux()
        .args(["list-clients", "-F", "#{client_session}"])
        .output()
        .expect("list-clients failed to spawn");
    assert!(
        String::from_utf8_lossy(&clients.stdout).trim().is_empty(),
        "no client is ever attached in this harness, so list-clients is expected to be empty"
    );
}

// --- (e2) tiled view ----------------------------------------------------

#[test]
fn tiled_view_drill_in_and_switch() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("tiled");

    // Two git repos with distinct, known basenames so the PROJECT column
    // (basename of the git-common-dir parent) is deterministic.
    let repos_parent = fresh_dir("tiled-repos");
    let repo_a = repos_parent.join("proj-aaa");
    std::fs::create_dir_all(&repo_a).unwrap();
    git(&repo_a, &["init", "-q", "-b", "main"]);
    std::fs::write(repo_a.join("f.txt"), "a\n").unwrap();
    git(&repo_a, &["add", "f.txt"]);
    git_commit(&repo_a, "initial");

    let repo_b = repos_parent.join("proj-bbb");
    std::fs::create_dir_all(&repo_b).unwrap();
    git(&repo_b, &["init", "-q", "-b", "main"]);
    std::fs::write(repo_b.join("f.txt"), "b\n").unwrap();
    git(&repo_b, &["add", "f.txt"]);
    git_commit(&repo_b, "initial");

    let dir_host = fresh_dir("tiled-host");
    let marker_dir = fresh_dir("tiled-marker");
    let marker_path = marker_dir.join("exit-code");

    // Tile row order follows first-appearance order in `list-sessions`
    // (tmux lists sessions alphabetically by name): sess-a1 < sess-a2 <
    // sess-b1 < zz-pckr-host, so tiles appear proj-aaa, proj-bbb, then `-`.
    server.new_session("sess-a1", &repo_a, &["sh"]);
    server.new_session("sess-a2", &repo_a, &["sh"]);
    server.new_session("sess-b1", &repo_b, &["sh"]);
    let argv = pckr_argv_with_exit_marker(&server.socket, &marker_path);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("zz-pckr-host", &dir_host, &argv_ref);

    // Launch lands directly on the tiled view.
    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("zz-pckr-host"),
        |t| {
            t.contains("TILES —")
                && t.contains("proj-aaa")
                && t.contains("proj-bbb")
                && t.contains("2 sess")
        },
    );
    assert!(
        !text.contains("SESSION"),
        "no session table header before drilling in:\n{text}"
    );
    assert!(
        text.contains("TILES — h/l:project | /:search | enter:open | r:refresh | t:flat | g:root | q/esc:quit"),
        "tiled help line must be rendered:\n{text}"
    );
    assert!(text.contains("[T] project >"));

    // Move right to the proj-bbb tile, then drill in.
    server.send_literal("zz-pckr-host", "l");
    server.send_key("zz-pckr-host", "Enter");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("zz-pckr-host"),
        |t| t.contains("SESSIONS —") && t.contains("sess-b1") && t.contains("tiles › proj-bbb"),
    );
    assert!(text.contains(
        "SESSIONS — j/k:move | enter:switch/restore | x:kill/delete | o:pr | r:refresh | h/esc:back | t:flat | q:quit"
    ));
    assert!(text.contains("[T] session >"));
    assert!(
        !text.contains("sess-a1"),
        "proj-bbb's drilled session list must not show proj-aaa's session:\n{text}"
    );
    assert!(
        !text.contains("proj-aaa"),
        "grid hidden while drilled, proj-aaa's tile must not be visible:\n{text}"
    );

    // Round trip: return to tiles and back to drilled view
    server.send_key("zz-pckr-host", "Escape");

    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("zz-pckr-host"),
        |t| t.contains("TILES —") && t.contains("proj-aaa") && t.contains("proj-bbb"),
    );

    server.send_key("zz-pckr-host", "Enter");

    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("zz-pckr-host"),
        |t| t.contains("SESSIONS —") && t.contains("tiles › proj-bbb"),
    );

    // Switch to the selected session.
    server.send_key("zz-pckr-host", "Enter");

    // No client is ever attached to this detached test server (see
    // `digit_jump_switches_and_pckr_exits_cleanly`), so the only
    // observable proof that Effect::Switch ran is pckr exiting cleanly.
    let exit_code = wait_for(
        DEFAULT_TIMEOUT,
        || std::fs::read_to_string(&marker_path).unwrap_or_default(),
        |t| !t.trim().is_empty(),
    );
    assert_eq!(
        exit_code.trim(),
        "0",
        "pckr must exit 0 after a tiled-view switch"
    );
}

#[test]
fn tiled_view_search_narrows_tiles_and_opens_match() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("tiled-search");

    // Five repos, one session each. The search targets the last one,
    // `proj-echo`, and the other four must disappear while searching.
    let repos_parent = fresh_dir("tiled-search-repos");
    let names = ["alpha", "bravo", "charlie", "delta", "echo"];
    let mut repos = Vec::new();
    for name in names {
        let repo = repos_parent.join(format!("proj-{name}"));
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("f.txt"), format!("{name}\n")).unwrap();
        git(&repo, &["add", "f.txt"]);
        git_commit(&repo, "initial");
        repos.push(repo);
    }

    let dir_host = fresh_dir("tiled-search-host");
    let marker_dir = fresh_dir("tiled-search-marker");
    let marker_path = marker_dir.join("exit-code");

    for (name, repo) in names.iter().zip(&repos) {
        server.new_session(&format!("sess-{name}"), repo, &["sh"]);
    }
    let argv = pckr_argv_with_exit_marker(&server.socket, &marker_path);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("zz-pckr-host", &dir_host, &argv_ref);

    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("zz-pckr-host"),
        |t| t.contains("TILES —") && names.iter().all(|n| t.contains(&format!("proj-{n}"))),
    );

    // `/` then a subsequence of proj-echo: only that tile stays visible.
    server.send_literal("zz-pckr-host", "/");
    server.send_literal("zz-pckr-host", "ech");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("zz-pckr-host"),
        |t| t.contains("[/] search > ech") && t.contains("proj-echo"),
    );
    for name in &names[..4] {
        assert!(
            !text.contains(&format!("proj-{name}")),
            "non-matching tile proj-{name} must be hidden while searching:\n{text}"
        );
    }

    // Enter opens the matched project's session list.
    server.send_key("zz-pckr-host", "Enter");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("zz-pckr-host"),
        |t| t.contains("SESSIONS —") && t.contains("sess-echo") && t.contains("tiles › proj-echo"),
    );
    assert!(
        !text.contains("sess-alpha"),
        "drilled list must show only the matched project's sessions:\n{text}"
    );

    // Esc from the drilled list returns to the grid, which shows every tile again.
    server.send_key("zz-pckr-host", "Escape");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("zz-pckr-host"),
        |t| t.contains("TILES —") && names.iter().all(|n| t.contains(&format!("proj-{n}"))),
    );
    assert!(
        text.contains("[T] project >"),
        "tiles prompt expected after returning to the grid:\n{text}"
    );
}

/// Launches pckr over one git repo (`proj-aaa`, session `sess-a1`) with the
/// global `@picker_tile_cmd` set to `tile_cmd` (left unset for `None`) and
/// returns the server plus the rendered tiled pane pckr launches into.
fn launch_tiled_with_tile_cmd(label: &str, tile_cmd: Option<&str>) -> (TestServer, String) {
    let server = TestServer::new(label);

    let repo_a = fresh_dir(&format!("{label}-repos")).join("proj-aaa");
    std::fs::create_dir_all(&repo_a).unwrap();
    git(&repo_a, &["init", "-q", "-b", "main"]);
    std::fs::write(repo_a.join("f.txt"), "a\n").unwrap();
    git(&repo_a, &["add", "f.txt"]);
    git_commit(&repo_a, "initial");
    server.new_session("sess-a1", &repo_a, &["sh"]);

    if let Some(cmd) = tile_cmd {
        server.tmux_ok(&["set-option", "-g", "@picker_tile_cmd", cmd]);
    }

    let argv = pckr_argv(&server.socket);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session(
        "zz-pckr-host",
        &fresh_dir(&format!("{label}-host")),
        &argv_ref,
    );

    // Launch lands directly on the tiled view. A hung tile command must not
    // delay the first render past the timeout.
    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("zz-pckr-host"),
        |t| t.contains("TILES —") && t.contains("proj-aaa"),
    );
    (server, text)
}

#[test]
fn tiled_view_shows_ready_count_from_tile_cmd() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // Named directly as the command, the script sees no positional args, so
    // it reads the project from the environment.
    let stub_dir = stub_tm_dir(
        "tile-cmd-stub",
        "[ \"$PICKER_PROJECT\" = proj-aaa ] && echo 3",
    );
    let stub = stub_dir.join("tm");
    let (_server, text) =
        launch_tiled_with_tile_cmd("tiled-ready-count", Some(stub.to_str().unwrap()));

    assert!(
        text.contains("3 ready"),
        "tile must show the stub's ready count:\n{text}"
    );
}

#[test]
fn tiled_view_shows_ready_placeholder_without_tile_cmd() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_server, text) = launch_tiled_with_tile_cmd("tiled-no-cmd", None);

    assert!(
        text.contains("- ready"),
        "tile must show '- ready' when @picker_tile_cmd is unset:\n{text}"
    );
}

#[test]
fn tiled_view_ready_placeholder_when_tile_cmd_hangs() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // Prints a value, then outlives the timeout: the value must be dropped.
    let (server, text) = launch_tiled_with_tile_cmd("tiled-hang", Some("echo 3; sleep 30"));

    assert!(
        text.contains("- ready") && !text.contains("3 ready"),
        "a timed-out tile command must leave '- ready':\n{text}"
    );

    // The picker stays responsive after the timeout.
    server.send_literal("zz-pckr-host", "t");
    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("zz-pckr-host"),
        |t| t.contains("NORMAL — enter:switch"),
    );
}

#[test]
fn launch_renders_tiles_and_t_toggles_flat() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("launchtiles");

    // Two git repos with distinct, known basenames so the PROJECT column
    // (basename of the git-common-dir parent) is deterministic.
    let repos_parent = fresh_dir("launchtiles-repos");
    let repo_a = repos_parent.join("proj-aaa");
    std::fs::create_dir_all(&repo_a).unwrap();
    git(&repo_a, &["init", "-q", "-b", "main"]);
    std::fs::write(repo_a.join("f.txt"), "a\n").unwrap();
    git(&repo_a, &["add", "f.txt"]);
    git_commit(&repo_a, "initial");

    let repo_b = repos_parent.join("proj-bbb");
    std::fs::create_dir_all(&repo_b).unwrap();
    git(&repo_b, &["init", "-q", "-b", "main"]);
    std::fs::write(repo_b.join("f.txt"), "b\n").unwrap();
    git(&repo_b, &["add", "f.txt"]);
    git_commit(&repo_b, "initial");

    let dir_host = fresh_dir("launchtiles-host");

    server.new_session("sess-a1", &repo_a, &["sh"]);
    server.new_session("sess-b1", &repo_b, &["sh"]);
    let argv = pckr_argv(&server.socket);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("zz-pckr-host", &dir_host, &argv_ref);

    // Launch lands directly on the tiled view: both project tiles are
    // visible, and none of the flat picker's own markers are on screen.
    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("zz-pckr-host"),
        |t| t.contains("TILES —") && t.contains("proj-aaa") && t.contains("proj-bbb"),
    );
    assert!(text.contains("TILES —"), "tiles help line missing:\n{text}");
    assert!(text.contains("proj-aaa"), "proj-aaa tile missing:\n{text}");
    assert!(text.contains("proj-bbb"), "proj-bbb tile missing:\n{text}");
    assert!(
        !text.contains("[N] session >"),
        "flat picker's prompt line must not render on launch:\n{text}"
    );
    assert!(
        !text.contains("NORMAL —"),
        "flat picker's NORMAL help line must not render on launch:\n{text}"
    );

    // t: tiles -> flat.
    server.send_literal("zz-pckr-host", "t");
    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("zz-pckr-host"),
        |t| t.contains("NORMAL — enter:switch"),
    );
    assert!(text.contains(
        "NORMAL — enter:switch | x:kill | o:pr | r:refresh | g:root | t:tiles | 1-9:jump | i:filter | q/esc:quit | [merged]=safe to close"
    ));

    // t: flat -> tiles.
    server.send_literal("zz-pckr-host", "t");
    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("zz-pckr-host"),
        |t| t.contains("TILES —"),
    );
    assert!(text.contains("TILES —"));

    server.send_key("zz-pckr-host", "q");
}

#[test]
fn tiled_view_shows_ready_and_spend_fields_from_tile_cmd() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // Named directly as the command, the script sees no positional args, so
    // it reads the project from the environment.
    let stub_dir = stub_tm_dir(
        "tile-cmd-stub-spend",
        r#"[ "$PICKER_PROJECT" = proj-aaa ] && printf '%s\n' 'ready=3' 'spend=$4.20/24h'"#,
    );
    let stub = stub_dir.join("tm");
    let (_server, text) =
        launch_tiled_with_tile_cmd("tiled-ready-spend", Some(stub.to_str().unwrap()));

    assert!(
        text.contains("3 ready"),
        "tile must show the stub's ready count:\n{text}"
    );
    assert!(
        text.contains("$4.20/24h spend"),
        "tile must show the stub's spend field:\n{text}"
    );
}

#[test]
fn tiled_view_shows_spend_placeholder_without_spend_field() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_server, text) = launch_tiled_with_tile_cmd("tiled-no-spend", Some("echo ready=3"));

    assert!(
        text.contains("3 ready"),
        "tile must show the stub's ready count:\n{text}"
    );
    assert!(
        text.contains("- spend"),
        "tile must show '- spend' when the tile command omits the spend field:\n{text}"
    );
}

// --- (f) PR open (gh dependency) -----------------------------------------------

#[test]
fn o_opens_pr_via_gh_in_session_path_and_picker_stays_open() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("pr-open");

    let dir_host = fresh_dir("pr-open-host");
    let dir_pr_target = fresh_dir("pr-open-target");
    let logdir = fresh_dir("pr-open-logdir");
    let logfile = logdir.join("gh.log");

    let gh_stub_dir = stub_bin_dir(
        "pr-open-gh-stub",
        "gh",
        &format!("echo \"$(pwd -P) $*\" >> '{}'\nexit 0", logfile.display()),
    );

    server.new_session("pr-target", &dir_pr_target, &["sh"]);
    let argv = pckr_argv_with_stub(&server.socket, &gh_stub_dir);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("pckr-host", &dir_host, &argv_ref);

    enter_flat_view(&server, "pckr-host");

    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("pr-target"),
    );

    server.send_literal("pckr-host", "i");
    server.send_literal("pckr-host", "pr-target");
    server.send_key("pckr-host", "Escape");

    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("[N] session >"),
    );

    server.send_literal("pckr-host", "o");

    let contents = wait_for(
        DEFAULT_TIMEOUT,
        || std::fs::read_to_string(&logfile).unwrap_or_default(),
        |c| !c.is_empty(),
    );

    let expected_dir =
        std::fs::canonicalize(&dir_pr_target).expect("failed to canonicalize pr-target dir");
    let trimmed = contents.trim();
    let expected = format!("{} pr view --web", expected_dir.display());
    assert_eq!(
        trimmed, expected,
        "gh must be called with 'pr view --web' in the session path"
    );

    let text = server.capture_pane("pckr-host");
    assert!(
        text.contains("[N] session >"),
        "picker must stay open after o"
    );
    assert!(
        server.session_names().contains(&"pckr-host".to_string()),
        "pckr-host session must still exist"
    );

    server.send_key("pckr-host", "q");
}

#[test]
fn o_shows_gh_failure_on_status_line_and_stays_open() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("pr-fail");

    let gh_stub_dir = stub_bin_dir(
        "pr-fail-gh-stub",
        "gh",
        "echo 'no pull requests found for branch \"main\"' >&2\nexit 1",
    );

    let dir_host = fresh_dir("pr-fail-host");
    let dir_pr_target = fresh_dir("pr-fail-target");

    server.new_session("pr-target", &dir_pr_target, &["sh"]);
    let argv = pckr_argv_with_stub(&server.socket, &gh_stub_dir);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("pckr-host", &dir_host, &argv_ref);

    enter_flat_view(&server, "pckr-host");

    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("pr-target"),
    );

    server.send_literal("pckr-host", "i");
    server.send_literal("pckr-host", "pr-target");
    server.send_key("pckr-host", "Escape");

    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("[N] session >"),
    );

    server.send_literal("pckr-host", "o");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("pr: no pull requests found for branch"),
    );
    assert!(text.contains("pr: no pull requests found for branch \"main\""));

    assert!(
        server.session_names().contains(&"pckr-host".to_string()),
        "pckr-host session must still exist"
    );

    server.send_literal("pckr-host", "j");

    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("pckr-host"),
        |t| t.contains("[N] session >"),
    );
    assert!(
        !text.contains("pr: no pull requests"),
        "status message must be cleared by the next key press"
    );

    server.send_key("pckr-host", "q");
}

// --- (g) jump-root as CLI ---------------------------------------------------

#[test]
fn jump_root_and_root_session_cli_resolve_across_sessions() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("jumproot");

    let dir_root = fresh_dir("jumproot-root");
    let dir_child = fresh_dir("jumproot-child");

    server.new_session("root-repo", &dir_root, &["sh"]);
    server.new_session("child", &dir_child, &["sh"]);
    server.set_option("child", "@root_session", "root-repo");

    let jump_root_output = Command::new(pckr_bin())
        .env("TMUX_PICKER_SOCKET", &server.socket)
        .args(["jump-root", "child"])
        .output()
        .expect("failed to run pckr jump-root");
    assert!(
        jump_root_output.status.success(),
        "pckr jump-root child must exit 0; stderr: {}",
        String::from_utf8_lossy(&jump_root_output.stderr)
    );

    let root_session_output = Command::new(pckr_bin())
        .env("TMUX_PICKER_SOCKET", &server.socket)
        .args(["root-session", "child"])
        .output()
        .expect("failed to run pckr root-session");
    assert!(root_session_output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&root_session_output.stdout)
            .trim_end()
            .to_string(),
        "root-repo"
    );
}

/// A git repo `proj-disk` (one commit) with one linked worktree created
/// outside the main checkout, plus a tmux session rooted in the main
/// checkout. Returns the server and the main checkout path.
fn disk_fixture(label: &str) -> (TestServer, PathBuf) {
    let server = TestServer::new(label);
    let base = fresh_dir(&format!("{label}-repos"));
    let main = base.join("proj-disk");
    std::fs::create_dir_all(&main).unwrap();
    git(&main, &["init", "-q", "-b", "main"]);
    std::fs::write(main.join("f.txt"), "a\n").unwrap();
    git(&main, &["add", "f.txt"]);
    git_commit(&main, "initial");
    let linked = fresh_dir(&format!("{label}-linked")).join("feat");
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feat",
            linked.to_str().unwrap(),
        ],
    );
    server.new_session("sess-disk", &main, &["sh"]);
    (server, main)
}

fn launch_pckr_host(server: &TestServer, label: &str) {
    let argv = pckr_argv(&server.socket);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session(
        "zz-pckr-host",
        &fresh_dir(&format!("{label}-host")),
        &argv_ref,
    );
}

#[test]
fn tiles_show_worktree_count_and_cached_disk_size() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (server, main) = disk_fixture("disk-cached");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    // Fresh cache: no scan is spawned, so the value stays 1.5M.
    std::fs::write(main.join(".git/pckr-disk-usage"), format!("{now} 1536\n")).unwrap();
    launch_pckr_host(&server, "disk-cached");

    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("zz-pckr-host"),
        |t| t.contains("TILES —") && t.contains("2 wt  ~1.5M disk"),
    );
}

#[test]
fn tiles_spawn_background_scan_when_cache_missing() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (server, main) = disk_fixture("disk-scan");
    let cache = main.join(".git/pckr-disk-usage");
    let lock = main.join(".git/pckr-disk-usage.lock");
    assert!(!cache.exists());
    launch_pckr_host(&server, "disk-scan");

    // First render never waits on the scan.
    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("zz-pckr-host"),
        |t| t.contains("TILES —") && t.contains("2 wt  - disk"),
    );

    let contents = wait_for(
        DEFAULT_TIMEOUT,
        || std::fs::read_to_string(&cache).unwrap_or_default(),
        |c| !c.trim().is_empty(),
    );
    let fields: Vec<&str> = contents.split_whitespace().collect();
    assert_eq!(fields.len(), 2, "cache must be two integers: {contents:?}");
    for f in &fields {
        f.parse::<u64>()
            .unwrap_or_else(|_| panic!("non-integer cache field {f:?} in {contents:?}"));
    }
    wait_for(
        DEFAULT_TIMEOUT,
        || lock.exists().to_string(),
        |s| s == "false",
    );
}

/// Writes a `git` wrapper into a fresh dir that appends each invocation's
/// arguments to `log` and then runs the real git. Returns the wrapper's dir.
fn logging_git_dir(label: &str, log: &Path) -> PathBuf {
    let out = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .expect("failed to locate git");
    let real_git = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(!real_git.is_empty(), "git not found on PATH");
    stub_bin_dir(
        label,
        "git",
        &format!(
            "echo \"$*\" >> '{}'\nexec '{}' \"$@\"",
            log.display(),
            real_git
        ),
    )
}

#[test]
fn list_reads_projects_from_dot_git_and_resolves_base_once_per_repo() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("gitcount");

    let root = fresh_dir("gitcount");
    let main_repo = root.join("proj");
    std::fs::create_dir_all(&main_repo).unwrap();
    git(&main_repo, &["init", "-q", "-b", "main"]);
    std::fs::write(main_repo.join("f"), "x").unwrap();
    git(&main_repo, &["add", "f"]);
    git_commit(&main_repo, "init");
    let wt_a = root.join("wt-a");
    let wt_b = root.join("wt-b");
    git(
        &main_repo,
        &["worktree", "add", "-q", "-b", "a", wt_a.to_str().unwrap()],
    );
    git(
        &main_repo,
        &["worktree", "add", "-q", "-b", "b", wt_b.to_str().unwrap()],
    );

    server.new_session("proj", &main_repo, &["sleep", "600"]);
    server.new_session("proj-a", &wt_a, &["sleep", "600"]);
    server.new_session("proj-b", &wt_b, &["sleep", "600"]);

    let log = root.join("git.log");
    let shim = logging_git_dir("gitcount-shim", &log);
    let path = format!("{}:{}", shim.display(), std::env::var("PATH").unwrap());
    let out = Command::new(pckr_bin())
        .args(["list", "--plain"])
        .env("TMUX_PICKER_SOCKET", &server.socket)
        .env("PATH", path)
        .output()
        .expect("failed to run pckr list");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    for name in ["proj", "proj-a", "proj-b"] {
        let row = stdout
            .lines()
            .find(|l| l.split('\t').next() == Some(name))
            .unwrap_or_else(|| panic!("no row for {name} in:\n{stdout}"));
        assert_eq!(row.split('\t').nth(6), Some("proj"), "row: {row}");
    }

    let calls = std::fs::read_to_string(&log).unwrap_or_default();
    let common_dir_calls = calls
        .lines()
        .filter(|l| l.contains("--git-common-dir"))
        .count();
    let base_calls = calls
        .lines()
        .filter(|l| l.contains("symbolic-ref") && l.contains("origin/HEAD"))
        .count();
    assert_eq!(common_dir_calls, 0, "git calls:\n{calls}");
    assert_eq!(base_calls, 1, "git calls:\n{calls}");
}

#[test]
fn tiles_build_disk_info_without_running_git() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (server, main) = disk_fixture("disk-nogit");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    // Fresh cache: no background `pckr disk-scan` starts, and that process
    // would log its own git calls.
    std::fs::write(main.join(".git/pckr-disk-usage"), format!("{now} 1536\n")).unwrap();

    let log_dir = fresh_dir("disk-nogit-log");
    let log = log_dir.join("git.log");
    let shim = logging_git_dir("disk-nogit-shim", &log);
    // The host session is a plain checkout so `gitinfo::main_repo_of` reads its
    // `.git` directory instead of running `git rev-parse --git-common-dir`.
    let host = fresh_dir("disk-nogit-host");
    git(&host, &["init", "-q", "-b", "main"]);
    // The host checkout is a project too. A fresh cache keeps its tile from
    // starting a scan, which would run `git worktree list` through the shim.
    std::fs::write(host.join(".git/pckr-disk-usage"), format!("{now} 1\n")).unwrap();
    let argv = pckr_argv_with_stub(&server.socket, &shim);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("zz-pckr-host", &host, &argv_ref);

    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("zz-pckr-host"),
        |t| t.contains("TILES —") && t.contains("2 wt  ~1.5M disk"),
    );

    let calls = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(
        !calls.lines().any(|l| l.contains("worktree list")),
        "git calls:\n{calls}"
    );
    assert!(
        !calls.lines().any(|l| l.contains("--git-common-dir")),
        "git calls:\n{calls}"
    );
}

/// Writes a `git` wrapper into a fresh dir that sleeps `secs` seconds when
/// any argument is `merge-base`, then runs the real git with all arguments.
fn slow_merge_base_git_dir(label: &str, secs: u32) -> PathBuf {
    let out = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .expect("failed to locate git");
    let real_git = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(!real_git.is_empty(), "git not found on PATH");
    stub_bin_dir(
        label,
        "git",
        &format!(
            "for a in \"$@\"; do\n  if [ \"$a\" = merge-base ]; then sleep {secs}; fi\ndone\nexec '{real_git}' \"$@\""
        ),
    )
}

/// Like `pckr_argv_with_stub`, and also writes pckr's exit code to
/// `marker_path` once it exits.
fn pckr_argv_with_stub_and_exit_marker(
    socket: &str,
    stub_dir: &Path,
    marker_path: &Path,
) -> [String; 3] {
    let current_path = std::env::var("PATH").unwrap_or_default();
    [
        "sh".to_string(),
        "-c".to_string(),
        format!(
            "TMUX_PICKER_SOCKET={socket} PATH={}:{current_path} {}; echo $? > {}",
            stub_dir.display(),
            pckr_bin(),
            marker_path.display()
        ),
    ]
}

/// One repo `proj-slow` with a `main` commit and a linked worktree on branch
/// `feat` that has one extra commit, so its merge check runs `merge-base`.
/// Sessions `proj-slow` and `proj-slow-feat` are rooted in them. Returns the
/// server and a fresh dir for the pckr host session.
fn slow_status_fixture(label: &str) -> (TestServer, PathBuf) {
    let server = TestServer::new(label);
    let root = fresh_dir(label);
    let repo = root.join("proj-slow");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("f"), "x").unwrap();
    git(&repo, &["add", "f"]);
    git_commit(&repo, "init");
    let wt = root.join("wt-feat");
    git(
        &repo,
        &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()],
    );
    std::fs::write(wt.join("g"), "y").unwrap();
    git(&wt, &["add", "g"]);
    git_commit(&wt, "feat work");

    server.new_session("proj-slow", &repo, &["sleep", "600"]);
    server.new_session("proj-slow-feat", &wt, &["sleep", "600"]);
    (server, fresh_dir(&format!("{label}-host")))
}

fn feat_row(text: &str) -> String {
    text.lines()
        .find(|l| l.contains("proj-slow-feat"))
        .unwrap_or("")
        .to_string()
}

#[test]
fn tiles_render_before_merge_check_finishes() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (server, host) = slow_status_fixture("slowtiles");
    let stub = slow_merge_base_git_dir("slowtiles-git", 30);
    let argv = pckr_argv_with_stub(&server.socket, &stub);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("zz-pckr-host", &host, &argv_ref);

    wait_for(
        Duration::from_secs(3),
        || server.capture_pane("zz-pckr-host"),
        |t| t.contains("TILES —") && t.contains("proj-slow"),
    );

    server.send_literal("zz-pckr-host", "t");
    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("zz-pckr-host"),
        |t| t.contains("NORMAL — enter:switch") && t.contains("proj-slow-feat"),
    );
    let row = feat_row(&text);
    assert!(row.contains('…'), "feat row should be pending:\n{text}");

    server.send_key("zz-pckr-host", "q");
}

#[test]
fn rows_fill_in_when_status_arrives() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (server, host) = slow_status_fixture("fillin");
    let stub = slow_merge_base_git_dir("fillin-git", 2);
    let argv = pckr_argv_with_stub(&server.socket, &stub);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("zz-pckr-host", &host, &argv_ref);

    enter_flat_view(&server, "zz-pckr-host");
    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("zz-pckr-host"),
        |t| feat_row(t).contains("unmerged") && !t.contains('…'),
    );
    assert!(feat_row(&text).contains("unmerged"), "{text}");

    server.send_key("zz-pckr-host", "q");
}

#[test]
fn quit_does_not_wait_for_status_workers() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (server, host) = slow_status_fixture("quitfast");
    let stub = slow_merge_base_git_dir("quitfast-git", 30);
    let marker = fresh_dir("quitfast-marker").join("exit");
    let argv = pckr_argv_with_stub_and_exit_marker(&server.socket, &stub, &marker);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("zz-pckr-host", &host, &argv_ref);

    wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("zz-pckr-host"),
        |t| t.contains("TILES —"),
    );
    server.send_literal("zz-pckr-host", "q");
    wait_for(
        Duration::from_secs(3),
        || marker.exists().to_string(),
        |s| s == "true",
    );
}

// --- refresh hook ---

#[test]
fn first_frame_does_not_wait_for_refresh_hook() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("hookfirst");

    let dir_session = fresh_dir("hookfirst-session");
    let dir_host = fresh_dir("hookfirst-host");

    server.new_session("session-a", &dir_session, &["sleep", "600"]);
    let hook = format!(
        "sleep 3; tmux -L {} set-option -g @picker_usage hooked-usage",
        server.socket
    );
    server.tmux_ok(&["set-option", "-g", "@picker_refresh_cmd", &hook]);

    let argv = pckr_argv(&server.socket);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("zz-pckr-host", &dir_host, &argv_ref);

    let text = wait_for(
        Duration::from_millis(1500),
        || server.capture_pane("zz-pckr-host"),
        |t| t.contains("TILES —"),
    );
    assert!(
        !text.contains("hooked-usage"),
        "first frame must not wait for the refresh hook:\n{text}"
    );

    // No key is sent: the hook's effect must reach the screen on its own.
    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("zz-pckr-host"),
        |t| t.contains("hooked-usage"),
    );
    assert!(
        text.contains("hooked-usage"),
        "refresh hook result must apply without a key press:\n{text}"
    );

    server.send_literal("zz-pckr-host", "q");
}

#[test]
fn refresh_hook_row_options_apply_when_hook_exits() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("hookrow");

    let dir_session = fresh_dir("hookrow-session");
    let dir_host = fresh_dir("hookrow-host");

    server.new_session("session-a", &dir_session, &["sleep", "600"]);
    let hook = format!(
        "sleep 1; tmux -L {} set-option -t session-a @picker_runner hookrunner",
        server.socket
    );
    server.tmux_ok(&["set-option", "-g", "@picker_refresh_cmd", &hook]);

    let argv = pckr_argv(&server.socket);
    let argv_ref: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    server.new_session("zz-pckr-host", &dir_host, &argv_ref);

    enter_flat_view(&server, "zz-pckr-host");
    let text = wait_for(
        DEFAULT_TIMEOUT,
        || server.capture_pane("zz-pckr-host"),
        |t| {
            t.lines()
                .any(|l| l.contains("session-a") && l.contains("hookrunner"))
        },
    );
    assert!(
        text.lines()
            .any(|l| l.contains("session-a") && l.contains("hookrunner")),
        "session-a row must show the runner set by the hook:\n{text}"
    );

    server.send_literal("zz-pckr-host", "q");
}

#[test]
fn list_runs_refresh_hook_before_printing() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("hooklist");

    let dir_session = fresh_dir("hooklist-session");
    server.new_session("session-a", &dir_session, &["sleep", "600"]);
    let hook = format!(
        "tmux -L {} set-option -t session-a @picker_runner listrunner",
        server.socket
    );
    server.tmux_ok(&["set-option", "-g", "@picker_refresh_cmd", &hook]);

    let out = Command::new(pckr_bin())
        .args(["list", "--plain"])
        .env("TMUX_PICKER_SOCKET", &server.socket)
        .output()
        .expect("failed to run pckr list");
    assert!(out.status.success(), "pckr list failed: {out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let row = stdout
        .lines()
        .find(|l| l.split('\t').next() == Some("session-a"))
        .unwrap_or_else(|| panic!("no row for session-a in:\n{stdout}"));
    assert_eq!(row.split('\t').nth(9), Some("listrunner"), "row: {row}");
}

/// Adds a linked worktree `name` under `root` for `repo` on a new branch.
fn add_worktree(repo: &Path, root: &Path, name: &str) -> PathBuf {
    let path = root.join(name);
    git(
        repo,
        &[
            "worktree",
            "add",
            "-q",
            path.to_str().unwrap(),
            "-b",
            &format!("br-{name}"),
        ],
    );
    path
}

/// A main repo `root/proj` with one commit, and a fresh `root`.
fn worktree_repo(label: &str) -> (PathBuf, PathBuf) {
    let root = fresh_dir(label);
    let repo = root.join("proj");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("f.txt"), "x\n").unwrap();
    git(&repo, &["add", "f.txt"]);
    git_commit(&repo, "initial");
    (root, repo)
}

/// Text of the capture lines that carry the given row tag.
fn lines_tagged<'a>(text: &'a str, tag: &str) -> Vec<&'a str> {
    text.lines().filter(|l| l.contains(tag)).collect()
}

fn worktree_list(repo: &Path) -> String {
    String::from_utf8_lossy(&git(repo, &["worktree", "list", "--porcelain"]).stdout).to_string()
}

#[test]
fn drilled_list_deletes_sessionless_worktrees() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("wtdelete");
    let (root, repo) = worktree_repo("wtdelete");
    let wt1 = add_worktree(&repo, &root, "wt-1-session");
    let wt2 = add_worktree(&repo, &root, "wt-2-clean");
    let wt3 = add_worktree(&repo, &root, "wt-3-dirty");
    let wt4 = add_worktree(&repo, &root, "wt-4-missing");
    std::fs::write(wt3.join("f.txt"), "dirty\n").unwrap();
    std::fs::write(wt3.join("scratch.txt"), "scratch\n").unwrap();
    std::fs::remove_dir_all(&wt4).unwrap();

    server.new_session("proj", &repo, &["sleep", "600"]);
    server.new_session("proj-wt1", &wt1, &["sleep", "600"]);
    launch_pckr_host(&server, "wtdelete");
    let host = "zz-pckr-host";
    let capture = || server.capture_pane(host);

    wait_for(DEFAULT_TIMEOUT, capture, |t| {
        t.contains("TILES —") && t.contains("proj")
    });
    server.send_key(host, "Enter");
    let text = wait_for(DEFAULT_TIMEOUT, capture, |t| {
        t.contains("SESSIONS —") && t.contains("wt-4-missing")
    });
    let tagged = lines_tagged(&text, "[no session]");
    assert_eq!(tagged.len(), 2, "two sessionless rows expected:\n{text}");
    assert!(tagged.iter().any(|l| l.contains("wt-2-clean")));
    assert!(tagged.iter().any(|l| l.contains("wt-3-dirty")));
    assert!(
        !tagged.iter().any(|l| l.contains("wt-1-session")),
        "worktree with a session must not be a sessionless row:\n{text}"
    );
    assert!(
        !tagged.iter().any(|l| l.contains(repo.to_str().unwrap())),
        "main checkout must not be a worktree row:\n{text}"
    );
    let missing = lines_tagged(&text, "[missing]");
    assert_eq!(missing.len(), 1);
    assert!(missing[0].contains("wt-4-missing"));

    // a. Clean worktree: x deletes it with no prompt.
    server.send_literal(host, "jj");
    server.send_literal(host, "x");
    wait_for(
        DEFAULT_TIMEOUT,
        || worktree_list(&repo),
        |l| !l.contains("wt-2-clean"),
    );
    assert!(!wt2.exists(), "clean worktree dir must be gone");
    assert!(!capture().contains("Force delete worktree"));
    // The deleted row stays listed (struck through) until the next refresh,
    // so the cursor stays on it and the rows below do not shift. x on it does
    // nothing.
    server.send_literal(host, "x");
    std::thread::sleep(Duration::from_millis(300));
    assert!(!capture().contains("Force delete worktree"));
    assert!(capture().contains("wt-2-clean"));
    server.send_literal(host, "j");

    // b. Dirty worktree: x opens the force popup at once.
    server.send_literal(host, "x");
    wait_for(DEFAULT_TIMEOUT, capture, |t| {
        t.contains("Force delete worktree 'wt-3-dirty'?") && t.contains("modified or untracked")
    });
    assert!(capture().contains("[Y] Delete anyway"));
    // The x and j the user taps to delete rows do not force the delete; n
    // cancels.
    server.send_literal(host, "xjx");
    std::thread::sleep(Duration::from_millis(300));
    assert!(capture().contains("[Y] Delete anyway"));
    server.send_literal(host, "n");
    wait_for(DEFAULT_TIMEOUT, capture, |t| {
        !t.contains("Force delete worktree") && t.contains("SESSIONS —")
    });
    assert!(wt3.join("scratch.txt").exists());
    assert_eq!(
        std::fs::read_to_string(wt3.join("f.txt")).unwrap(),
        "dirty\n"
    );
    assert!(worktree_list(&repo).contains("wt-3-dirty"));

    // x reopens the popup, and y forces the delete.
    server.send_literal(host, "x");
    wait_for(DEFAULT_TIMEOUT, capture, |t| {
        t.contains("Force delete worktree 'wt-3-dirty'?")
    });
    server.send_literal(host, "y");
    wait_for(
        DEFAULT_TIMEOUT,
        || worktree_list(&repo),
        |l| !l.contains("wt-3-dirty"),
    );
    assert!(
        !wt3.exists(),
        "forced delete must remove the dirty worktree"
    );

    // c. Missing worktree: x clears the admin entry with no prompt.
    server.send_literal(host, "j");
    server.send_literal(host, "x");
    wait_for(
        DEFAULT_TIMEOUT,
        || worktree_list(&repo),
        |l| !l.contains("wt-4-missing"),
    );

    // A refresh drops the deleted rows.
    server.send_literal(host, "r");
    wait_for(DEFAULT_TIMEOUT, capture, |t| {
        t.contains("SESSIONS —") && !t.contains("[no session]") && !t.contains("[missing]")
    });

    // The worktree with a session and the main checkout are untouched.
    assert!(wt1.exists());
    assert!(worktree_list(&repo).contains("wt-1-session"));
    assert!(repo.exists());
}

#[test]
fn drilled_list_restores_sessionless_worktree_with_collision_free_name() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestServer::new("wtrestore");
    let (root, repo) = worktree_repo("wtrestore");
    let wt5 = add_worktree(&repo, &root, "wt-5.restore");

    server.new_session("proj", &repo, &["sleep", "600"]);
    // Decoy that already owns the name the restore would pick first.
    let decoy_dir = fresh_dir("wtrestore-decoy");
    server.new_session("wt-5-restore", &decoy_dir, &["sleep", "600"]);
    launch_pckr_host(&server, "wtrestore");
    let host = "zz-pckr-host";
    let capture = || server.capture_pane(host);

    wait_for(DEFAULT_TIMEOUT, capture, |t| {
        t.contains("TILES —") && t.contains("proj")
    });
    server.send_key(host, "Enter");
    wait_for(DEFAULT_TIMEOUT, capture, |t| {
        t.contains("SESSIONS —") && t.contains("[no session]") && t.contains("wt-5.restore")
    });
    server.send_literal(host, "j");
    server.send_key(host, "Enter");

    wait_for(
        DEFAULT_TIMEOUT,
        || server.session_names().join(","),
        |names| names.split(',').any(|n| n == "wt-5-restore-2"),
    );
    let path_of = |name: &str| {
        let out = server.tmux_ok(&["display-message", "-p", "-t", name, "#{session_path}"]);
        let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
        std::fs::canonicalize(&raw).unwrap_or_else(|_| PathBuf::from(raw))
    };
    assert_eq!(
        path_of("wt-5-restore-2"),
        std::fs::canonicalize(&wt5).unwrap()
    );
    assert_eq!(
        path_of("wt-5-restore"),
        std::fs::canonicalize(&decoy_dir).unwrap(),
        "decoy session must be untouched"
    );
}
