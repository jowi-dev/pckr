//! Session row model: turns raw tmux + git data into the 11-field row shape
//! described in docs/parity.md.

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::disk;
use crate::gitinfo::{self, MergeState};
use crate::tmux::{SessionEntry, Tmux};

/// One row of the session list. Field order mirrors the table columns; the
/// `--plain` TSV in docs/parity.md uses the same order except `runner`,
/// which is appended last (field 10) so positional consumers are unaffected,
/// the age of `last_active`, appended after it (field 11), and the
/// display-only `phase` (from `@picker_phase`) and `pr` (the `@picker_pr`
/// value verbatim), which `--plain` omits.
/// `name` doubles as both the machine key (field 1) and the display copy
/// (field 4). `last_active` is the parsed @picker_last_active epoch; None
/// when unset or unparseable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    pub name: String,
    pub idx: usize,
    pub marker: char,
    pub display_name: String,
    pub attn: String,
    pub runner: String,
    pub phase: String,
    pub wt: String,
    pub project: String,
    pub branch: String,
    pub status: String,
    /// `@picker_pr` value verbatim; empty when unset. Rendered only, not part of the `--plain` TSV.
    pub pr: String,
    pub last_active: Option<u64>,
}

/// `@picker_status` and `@picker_server` concatenated with no separator;
/// `-` if both are empty.
pub fn attn_string(status: &str, server: &str) -> String {
    if status.is_empty() && server.is_empty() {
        "-".to_string()
    } else {
        format!("{status}{server}")
    }
}

/// Returns `@picker_runner` verbatim, or `-` if empty.
pub fn runner_string(runner: &str) -> String {
    if runner.is_empty() {
        "-".to_string()
    } else {
        runner.to_string()
    }
}

/// `@picker_phase` value, or `-` when empty (no phase set).
pub fn phase_string(phase: &str) -> String {
    if phase.is_empty() {
        "-".to_string()
    } else {
        phase.to_string()
    }
}

/// Ages strictly greater than this render in the stale style.
pub const STALE_AFTER_SECS: u64 = 15 * 60;

/// Formats seconds into age string; whole minutes, truncating.
/// Under one hour: `"{m}m"`; one hour or more: `"{h}h{m}m"` (minutes 0-59, no zero-padding).
pub fn format_age(secs: u64) -> String {
    let minutes = secs / 60;
    let hours = minutes / 60;

    if hours == 0 {
        format!("{minutes}m")
    } else {
        let remainder = minutes % 60;
        format!("{hours}h{remainder}m")
    }
}

/// Returns `""` for None, else formats the age from epoch to now.
pub fn age_cell(last_active: Option<u64>, now: u64) -> String {
    match last_active {
        None => "".to_string(),
        Some(epoch) => format_age(now.saturating_sub(epoch)),
    }
}

/// True only when Some and age is strictly greater than `STALE_AFTER_SECS`.
pub fn is_stale(last_active: Option<u64>, now: u64) -> bool {
    match last_active {
        None => false,
        Some(epoch) => now.saturating_sub(epoch) > STALE_AFTER_SECS,
    }
}

/// Trims and parses as u64. Returns None on failure.
pub fn parse_epoch(raw: &str) -> Option<u64> {
    raw.trim().parse::<u64>().ok()
}

/// Current Unix time in seconds. Returns 0 if the clock is before the epoch.
pub fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Placeholder for the BRANCH and STATUS cells of a session whose git
/// status has not been computed yet. `apply_status` replaces it.
pub const PENDING: &str = "…";

/// One session whose branch and merge status still need computing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusJob {
    /// Session name; matches `SessionRow::name`.
    pub name: String,
    pub path: PathBuf,
    /// Main repo of `path`, used to share one base-branch lookup per repo.
    pub main_repo: Option<PathBuf>,
}

/// Computed BRANCH and STATUS cell values for the session named `name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusResult {
    pub name: String,
    pub branch: String,
    pub status: String,
}

/// Builds the row list from tmux data and local file reads only. BRANCH and
/// STATUS are `PENDING`.
///
/// This starts no `git` process, so it returns fast. It returns one
/// `StatusJob` per row; pass them to `spawn_status_workers` to fill in the
/// pending cells.
pub fn build_pending_rows(tmux: &Tmux) -> (Vec<SessionRow>, Vec<StatusJob>) {
    let current = tmux.current_session_name();
    let sessions = tmux.list_sessions();
    let mut jobs = Vec::with_capacity(sessions.len());

    let rows = sessions
        .into_iter()
        .enumerate()
        .map(|(i, s)| {
            let idx = i + 1;
            let marker = if current.as_deref() == Some(s.name.as_str()) {
                '*'
            } else {
                '-'
            };
            let attn = attn_string(&s.picker_status, &s.picker_server);
            let runner = runner_string(&s.picker_runner);
            let path = Path::new(&s.path);
            let wt = if gitinfo::is_worktree(path) {
                "wt"
            } else {
                "-"
            }
            .to_string();
            let main_repo = gitinfo::main_repo_of(path);
            let project = main_repo
                .as_deref()
                .and_then(Path::file_name)
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "-".to_string());
            let phase = phase_string(&s.picker_phase);

            jobs.push(StatusJob {
                name: s.name.clone(),
                path: path.to_path_buf(),
                main_repo,
            });

            SessionRow {
                name: s.name.clone(),
                idx,
                marker,
                display_name: s.name,
                attn,
                runner,
                phase,
                wt,
                project,
                branch: PENDING.to_string(),
                status: PENDING.to_string(),
                pr: s.picker_pr,
                last_active: parse_epoch(&s.picker_last_active),
            }
        })
        .collect();
    (rows, jobs)
}

/// Turns the git branch status of `path` into the (BRANCH, STATUS) cells.
/// `base` supplies the base branch and runs only when the worktree is on a
/// branch.
fn status_cells(path: &Path, base: impl FnOnce() -> Option<String>) -> (String, String) {
    match gitinfo::branch_status_with_base(path, base) {
        None => ("-".to_string(), "-".to_string()),
        Some(bs) => {
            let branch = if bs.state == MergeState::Detached {
                "-".to_string()
            } else {
                bs.branch
            };
            let status = match bs.state {
                MergeState::Merged => "merged",
                MergeState::Unmerged => "unmerged",
                MergeState::Detached => "detached",
            }
            .to_string();
            (branch, status)
        }
    }
}

/// Most worker threads `spawn_status_workers` starts.
const MAX_STATUS_WORKERS: usize = 8;

/// Computes branch and merge status for `jobs` on a small pool of threads
/// and sends one `StatusResult` per job on the returned channel.
///
/// The base branch is resolved at most once per main repo across all
/// workers, since every worktree of a repo shares its refs. A worker stops
/// as soon as a send fails, so dropping the receiver cancels the remaining
/// jobs. The threads are never joined. With no jobs, the channel is already
/// disconnected.
pub fn spawn_status_workers(jobs: Vec<StatusJob>) -> mpsc::Receiver<StatusResult> {
    let (tx, rx) = mpsc::channel();
    if jobs.is_empty() {
        return rx;
    }

    let mut bases: HashMap<PathBuf, Arc<OnceLock<Option<String>>>> = HashMap::new();
    for root in jobs.iter().filter_map(|j| j.main_repo.as_ref()) {
        bases.entry(root.clone()).or_default();
    }
    let bases = Arc::new(bases);

    let parallelism = thread::available_parallelism().map_or(1, |n| n.get());
    let workers = jobs.len().min(parallelism).clamp(1, MAX_STATUS_WORKERS);
    let queue = Arc::new(Mutex::new(VecDeque::from(jobs)));

    for _ in 0..workers {
        let tx = tx.clone();
        let queue = Arc::clone(&queue);
        let bases = Arc::clone(&bases);
        thread::spawn(move || loop {
            let job = match queue.lock() {
                Ok(mut q) => q.pop_front(),
                Err(_) => None,
            };
            let Some(job) = job else { break };
            let (branch, status) = status_cells(&job.path, || {
                let root = job.main_repo.as_ref()?;
                bases
                    .get(root)?
                    .get_or_init(|| gitinfo::resolve_base(root))
                    .clone()
            });
            let result = StatusResult {
                name: job.name,
                branch,
                status,
            };
            if tx.send(result).is_err() {
                break;
            }
        });
    }
    rx
}

/// Sets BRANCH and STATUS on the row named `result.name`. Returns false and
/// changes nothing when no row has that name, for example after the session
/// was killed while its status was computing.
pub fn apply_status(rows: &mut [SessionRow], result: StatusResult) -> bool {
    match rows.iter_mut().find(|r| r.name == result.name) {
        Some(row) => {
            row.branch = result.branch;
            row.status = result.status;
            true
        }
        None => false,
    }
}

/// Copies the `@picker_*` option fields from `entries` into the rows with
/// the same session name: ATTN, RUNNER, PHASE, PR, and the parsed
/// last-active epoch. BRANCH and STATUS are left as they are, so git results
/// already computed stay on the row. Entries with no matching row are ignored.
pub fn apply_session_options(rows: &mut [SessionRow], entries: &[SessionEntry]) {
    for row in rows.iter_mut() {
        let Some(e) = entries.iter().find(|e| e.name == row.name) else {
            continue;
        };
        row.attn = attn_string(&e.picker_status, &e.picker_server);
        row.runner = runner_string(&e.picker_runner);
        row.phase = phase_string(&e.picker_phase);
        row.pr = e.picker_pr.clone();
        row.last_active = parse_epoch(&e.picker_last_active);
    }
}

/// Builds the full row list from the current tmux session list, resolving
/// git branch/project info for each session's path.
///
/// Blocks until every session's git status is computed. It runs
/// `build_pending_rows`, then `spawn_status_workers`, then applies each
/// result. The TUI uses the two steps separately to draw before git is done.
pub fn build_rows(tmux: &Tmux) -> Vec<SessionRow> {
    let (mut rows, jobs) = build_pending_rows(tmux);
    for result in spawn_status_workers(jobs) {
        apply_status(&mut rows, result);
    }
    rows
}

/// Reads the global `@picker_refresh_cmd` tmux option and, if non-empty,
/// runs it via `sh -c`, swallowing all output and errors. This is the
/// generic plugin-refresh hook; pckr has no built-in knowledge of what it
/// invokes.
pub fn run_refresh_hook(tmux: &Tmux) {
    if let Some(cmd) = tmux.show_global_option("@picker_refresh_cmd") {
        if !cmd.is_empty() {
            run_hook_cmd(&cmd);
        }
    }
}

/// Runs one hook command via `sh -c` and waits for it to exit. Output and
/// errors are discarded, and the exit status is ignored.
fn run_hook_cmd(cmd: &str) {
    let _ = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Reads `@picker_refresh_cmd` and, if it is set and non-empty, runs it on a
/// background thread. The returned receiver gets one message when the hook
/// exits. The caller re-reads the per-session options and usage then. The
/// thread is never joined, so a slow hook never blocks the caller. Returns
/// None when the option is unset or empty.
pub fn spawn_refresh_hook(tmux: &Tmux) -> Option<mpsc::Receiver<()>> {
    let cmd = tmux.show_global_option("@picker_refresh_cmd")?;
    if cmd.is_empty() {
        return None;
    }
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        run_hook_cmd(&cmd);
        let _ = tx.send(());
    });
    Some(rx)
}

/// Shared wall-clock budget for one batch of `@picker_tile_cmd` runs, so a
/// slow tracker call can never freeze the popup.
pub const TILE_CMD_TIMEOUT: Duration = Duration::from_secs(1);

/// Fields parsed from one `@picker_tile_cmd` run. `None` means the field is
/// missing (never printed, or printed with an empty value).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TileFields {
    pub ready: Option<String>,
    pub spend: Option<String>,
}

/// Parses one tile command's result under the `key=value` contract: each
/// stdout line shaped `key=value` sets a field, splitting at the FIRST `=`
/// with the key and value trimmed; if a key repeats, the last line wins.
/// Unknown keys, blank lines, and later lines with no `=` are ignored. An
/// empty value counts as missing. Recognized keys are `ready` and `spend`.
/// As a legacy form, if the first non-empty line has no `=`, it is used as
/// the `ready` value. A failed command returns `TileFields::default()`.
pub fn parse_tile_output(success: bool, stdout: &str) -> TileFields {
    if !success {
        return TileFields::default();
    }

    let mut fields = TileFields::default();
    let mut lines = stdout.lines().map(str::trim).filter(|l| !l.is_empty());

    let Some(first) = lines.next() else {
        return fields;
    };

    match first.split_once('=') {
        Some((key, value)) => set_tile_field(&mut fields, key, value),
        None => fields.ready = Some(first.to_string()),
    }

    for line in lines {
        if let Some((key, value)) = line.split_once('=') {
            set_tile_field(&mut fields, key, value);
        }
    }

    fields
}

/// Sets the recognized field named by `key` (trimmed) to `value` (trimmed),
/// treating an empty trimmed value as missing. Unknown keys are ignored.
fn set_tile_field(fields: &mut TileFields, key: &str, value: &str) {
    let key = key.trim();
    let value = value.trim();
    let value = if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    };
    match key {
        "ready" => fields.ready = value,
        "spend" => fields.spend = value,
        _ => {}
    }
}

/// Runs `cmd` once per project as `sh -c <cmd> sh <project> <root>` (so the
/// command line sees `$1` = project name, `$2` = project root) with the root
/// as working directory and `PICKER_PROJECT` / `PICKER_ROOT` exported, so a
/// script named directly as the command still receives both. All commands run concurrently under one shared
/// `timeout`; any still running at the deadline are killed. Returns project
/// name -> fields (see `parse_tile_output`); failed, empty, or timed-out
/// projects get no entry, and a project only gets an entry when at least one
/// field was parsed.
pub fn run_tile_cmds(
    cmd: &str,
    projects: &[(String, PathBuf)],
    timeout: Duration,
) -> HashMap<String, TileFields> {
    let deadline = Instant::now() + timeout;

    // Each child's stdout is drained on its own thread so a pipe held open
    // (e.g. by a backgrounded grandchild) never blocks this thread.
    let mut running: Vec<(&str, Child, mpsc::Receiver<String>)> = Vec::new();
    for (project, root) in projects {
        let spawned = Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .arg("sh")
            .arg(project)
            .arg(root)
            .current_dir(root)
            .env("PICKER_PROJECT", project)
            .env("PICKER_ROOT", root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut child) = spawned else {
            continue;
        };
        let (tx, rx) = mpsc::channel();
        if let Some(mut stdout) = child.stdout.take() {
            thread::spawn(move || {
                let mut buf = String::new();
                let _ = stdout.read_to_string(&mut buf);
                let _ = tx.send(buf);
            });
        }
        running.push((project.as_str(), child, rx));
    }

    while Instant::now() < deadline
        && running
            .iter_mut()
            .any(|(_, child, _)| matches!(child.try_wait(), Ok(None)))
    {
        thread::sleep(Duration::from_millis(10));
    }

    let mut results = HashMap::new();
    for (project, mut child, rx) in running {
        let Ok(Some(status)) = child.try_wait() else {
            let _ = child.kill();
            let _ = child.wait();
            continue;
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Ok(stdout) = rx.recv_timeout(remaining) else {
            continue;
        };
        let fields = parse_tile_output(status.success(), &stdout);
        if fields.ready.is_some() || fields.spend.is_some() {
            results.insert(project.to_string(), fields);
        }
    }
    results
}

/// Reads the global `@picker_tile_cmd` option and, if set, runs it once per
/// project (first-appearance order in `list-sessions`, keyed by
/// `gitinfo::project_name`, rooted at `gitinfo::main_repo_of`). Returns an
/// empty map without listing sessions when the option is unset. pckr has no
/// built-in knowledge of what the command invokes.
pub fn build_tile_info(tmux: &Tmux) -> HashMap<String, TileFields> {
    let Some(cmd) = tmux.show_global_option("@picker_tile_cmd") else {
        return HashMap::new();
    };

    run_tile_cmds(&cmd, &session_projects(tmux), TILE_CMD_TIMEOUT)
}

/// Distinct projects with a live session, as `(project name, main repo root)`
/// in first-session order. Sessions outside a git repo are skipped.
pub fn session_projects(tmux: &Tmux) -> Vec<(String, PathBuf)> {
    let mut projects: Vec<(String, PathBuf)> = Vec::new();
    for session in tmux.list_sessions() {
        let path = Path::new(&session.path);
        let (Some(project), Some(root)) =
            (gitinfo::project_name(path), gitinfo::main_repo_of(path))
        else {
            continue;
        };
        if !projects.iter().any(|(p, _)| *p == project) {
            projects.push((project, root));
        }
    }
    projects
}

/// Distinct projects among `jobs`, as `(project name, main repo root)` in
/// first-job order. The name is the basename of the main repo. Jobs with no
/// main repo are skipped. This runs no process, so it reads only the jobs.
pub fn projects_of(jobs: &[StatusJob]) -> Vec<(String, PathBuf)> {
    let mut projects: Vec<(String, PathBuf)> = Vec::new();
    for root in jobs.iter().filter_map(|j| j.main_repo.as_ref()) {
        let Some(name) = root.file_name() else {
            continue;
        };
        let project = name.to_string_lossy().to_string();
        if !projects.iter().any(|(p, _)| *p == project) {
            projects.push((project, root.clone()));
        }
    }
    projects
}

/// Disk info for one project tile.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProjectDisk {
    /// Number of git worktrees of the project, including ones with no tmux
    /// session; `None` when the git common dir could not be found.
    pub worktrees: Option<usize>,
    /// Cached disk measurement across all worktrees; `None` before the first
    /// measurement finishes.
    pub usage: Option<disk::DiskUsage>,
}

/// Builds per-project disk info for each `(project, main repo root)` in
/// `projects`, as `projects_of` returns them.
///
/// For regular checkouts and linked worktrees this starts no git process: the
/// common dir comes from the `.git` entry, and the worktree count comes from
/// files in the common dir. Git runs only when `disk::common_dir` falls back to
/// `git rev-parse`. The disk walk runs in a detached `pckr disk-scan` process
/// (started when the cache is missing or stale), and its result shows on a
/// later list build.
pub fn build_disk_info(projects: &[(String, PathBuf)], now: u64) -> HashMap<String, ProjectDisk> {
    let mut info = HashMap::new();
    for (project, root) in projects {
        let common = disk::common_dir(root);
        let worktrees = common.as_deref().map(disk::worktree_count);
        let mut usage = None;
        if let Some(common_dir) = common {
            usage = disk::read_cache(&common_dir);
            if disk::needs_scan(usage, now) {
                disk::spawn_scan(root, &common_dir);
            }
        }
        info.insert(project.clone(), ProjectDisk { worktrees, usage });
    }
    info
}

/// Linked worktrees without a tmux session, per project. For each project
/// in `projects` it finds the git common dir with `disk::common_dir`, lists the
/// linked worktrees from the admin entries in that dir, and drops every
/// worktree that contains the path of one of `jobs` (see
/// `worktree::sessionless`). Projects with no common
/// dir are skipped. This reads files only and runs no git, like
/// `build_disk_info` (except where `disk::common_dir` falls back to
/// `git rev-parse`).
pub fn build_worktree_info(
    projects: &[(String, PathBuf)],
    jobs: &[StatusJob],
) -> HashMap<String, Vec<crate::worktree::LinkedWorktree>> {
    let session_paths: Vec<PathBuf> = jobs.iter().map(|j| j.path.clone()).collect();
    let mut info = HashMap::new();
    for (project, root) in projects {
        let Some(common) = disk::common_dir(root) else {
            continue;
        };
        let linked = crate::worktree::linked_worktrees(&common, root);
        info.insert(
            project.clone(),
            crate::worktree::sessionless(linked, &session_paths),
        );
    }
    info
}

/// Reads the global `@picker_usage` tmux option verbatim. Returns None if
/// unset or empty; the value is rendered on its own line directly under the
/// top help line of the TUI.
pub fn read_usage(tmux: &Tmux) -> Option<String> {
    tmux.show_global_option("@picker_usage")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attn_concatenates_with_no_separator() {
        assert_eq!(attn_string("\u{2753}", "srv"), "\u{2753}srv");
    }

    #[test]
    fn attn_placeholder_when_both_empty() {
        assert_eq!(attn_string("", ""), "-");
    }

    #[test]
    fn attn_one_sided_values_pass_through() {
        assert_eq!(attn_string("\u{23f8}", ""), "\u{23f8}");
        assert_eq!(attn_string("", "srv"), "srv");
    }

    #[test]
    fn parse_tile_output_success_with_content() {
        assert_eq!(
            parse_tile_output(true, "3\n"),
            TileFields {
                ready: Some("3".to_string()),
                spend: None,
            }
        );
    }

    #[test]
    fn parse_tile_output_uses_only_first_line() {
        assert_eq!(
            parse_tile_output(true, "3\nextra"),
            TileFields {
                ready: Some("3".to_string()),
                spend: None,
            }
        );
    }

    #[test]
    fn parse_tile_output_trims_whitespace() {
        assert_eq!(
            parse_tile_output(true, "  3  \n"),
            TileFields {
                ready: Some("3".to_string()),
                spend: None,
            }
        );
    }

    #[test]
    fn parse_tile_output_empty_returns_none() {
        assert_eq!(parse_tile_output(true, ""), TileFields::default());
    }

    #[test]
    fn parse_tile_output_whitespace_only_returns_none() {
        assert_eq!(parse_tile_output(true, "   \n"), TileFields::default());
    }

    #[test]
    fn parse_tile_output_failure_returns_none() {
        assert_eq!(parse_tile_output(false, "3\n"), TileFields::default());
    }

    #[test]
    fn parse_tile_output_ready_and_spend_key_value_lines() {
        assert_eq!(
            parse_tile_output(true, "ready=3\nspend=$4.20/24h"),
            TileFields {
                ready: Some("3".to_string()),
                spend: Some("$4.20/24h".to_string()),
            }
        );
    }

    #[test]
    fn parse_tile_output_unknown_keys_ignored() {
        assert_eq!(
            parse_tile_output(true, "ready=3\nbogus=zzz"),
            TileFields {
                ready: Some("3".to_string()),
                spend: None,
            }
        );
    }

    #[test]
    fn parse_tile_output_last_duplicate_key_wins() {
        assert_eq!(
            parse_tile_output(true, "ready=3\nready=7"),
            TileFields {
                ready: Some("7".to_string()),
                spend: None,
            }
        );
    }

    #[test]
    fn parse_tile_output_value_may_contain_equals() {
        assert_eq!(
            parse_tile_output(true, "spend=a=b"),
            TileFields {
                ready: None,
                spend: Some("a=b".to_string()),
            }
        );
    }

    #[test]
    fn parse_tile_output_empty_value_is_missing() {
        assert_eq!(
            parse_tile_output(true, "ready=3\nspend="),
            TileFields {
                ready: Some("3".to_string()),
                spend: None,
            }
        );
    }

    #[test]
    fn parse_tile_output_later_line_without_equals_ignored() {
        assert_eq!(
            parse_tile_output(true, "ready=3\njunk"),
            TileFields {
                ready: Some("3".to_string()),
                spend: None,
            }
        );
    }

    #[test]
    fn parse_tile_output_trims_key_and_value() {
        assert_eq!(
            parse_tile_output(true, " spend = 12k tok "),
            TileFields {
                ready: None,
                spend: Some("12k tok".to_string()),
            }
        );
    }

    #[test]
    fn run_tile_cmds_echo_returns_value() {
        let root = std::env::temp_dir();
        let projects = vec![("proj1".to_string(), root.clone())];
        let results = run_tile_cmds("echo 3", &projects, Duration::from_secs(5));
        assert_eq!(
            results.get("proj1"),
            Some(&TileFields {
                ready: Some("3".to_string()),
                spend: None,
            })
        );
    }

    #[test]
    fn run_tile_cmds_dollar_one_returns_project_name() {
        let root = std::env::temp_dir();
        let projects = vec![("myproject".to_string(), root.clone())];
        let results = run_tile_cmds("echo $1", &projects, Duration::from_secs(5));
        assert_eq!(
            results.get("myproject"),
            Some(&TileFields {
                ready: Some("myproject".to_string()),
                spend: None,
            })
        );
    }

    #[test]
    fn run_tile_cmds_dollar_two_returns_root() {
        let root = std::env::temp_dir();
        let root_str = root.to_string_lossy().to_string();
        let projects = vec![("proj".to_string(), root.clone())];
        let results = run_tile_cmds("printf '%s' \"$2\"", &projects, Duration::from_secs(5));
        assert_eq!(
            results.get("proj"),
            Some(&TileFields {
                ready: Some(root_str),
                spend: None,
            })
        );
    }

    #[test]
    fn run_tile_cmds_exports_project_and_root_env() {
        let root = std::env::temp_dir();
        let projects = vec![("proj".to_string(), root.clone())];
        let results = run_tile_cmds(
            "printf '%s|%s' \"$PICKER_PROJECT\" \"$PICKER_ROOT\"",
            &projects,
            Duration::from_secs(5),
        );
        let expected = format!("proj|{}", root.to_string_lossy());
        assert_eq!(
            results.get("proj"),
            Some(&TileFields {
                ready: Some(expected),
                spend: None,
            })
        );
    }

    #[test]
    fn run_tile_cmds_nonzero_exit_gives_no_entry() {
        let root = std::env::temp_dir();
        let projects = vec![("proj".to_string(), root)];
        let results = run_tile_cmds("exit 1", &projects, Duration::from_secs(5));
        assert!(!results.contains_key("proj"));
    }

    #[test]
    fn run_tile_cmds_timeout_kills_child_and_returns_no_entry() {
        let root = std::env::temp_dir();
        let projects = vec![("proj".to_string(), root)];
        let start = Instant::now();
        let results = run_tile_cmds("sleep 5", &projects, Duration::from_millis(200));
        let elapsed = start.elapsed();

        // Should complete quickly (well under 2 seconds)
        assert!(elapsed < Duration::from_secs(2));
        // Should not have an entry for the sleeping process
        assert!(!results.contains_key("proj"));
    }

    #[test]
    fn run_tile_cmds_timeout_applies_after_stdout_closes() {
        let root = std::env::temp_dir();
        let projects = vec![("proj".to_string(), root)];
        let start = Instant::now();
        let results = run_tile_cmds(
            "echo 3; exec >&-; sleep 5",
            &projects,
            Duration::from_millis(200),
        );
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(!results.contains_key("proj"));
    }

    #[test]
    fn run_tile_cmds_multiple_projects_concurrent() {
        let root = std::env::temp_dir();
        let projects = vec![
            ("proj1".to_string(), root.clone()),
            ("proj2".to_string(), root.clone()),
            ("proj3".to_string(), root),
        ];
        let results = run_tile_cmds("echo $1", &projects, Duration::from_secs(5));

        assert_eq!(
            results.get("proj1"),
            Some(&TileFields {
                ready: Some("proj1".to_string()),
                spend: None,
            })
        );
        assert_eq!(
            results.get("proj2"),
            Some(&TileFields {
                ready: Some("proj2".to_string()),
                spend: None,
            })
        );
        assert_eq!(
            results.get("proj3"),
            Some(&TileFields {
                ready: Some("proj3".to_string()),
                spend: None,
            })
        );
    }

    #[test]
    fn runner_placeholder_when_empty() {
        assert_eq!(runner_string(""), "-");
    }

    #[test]
    fn runner_passes_through_verbatim_claude() {
        assert_eq!(runner_string("claude"), "claude");
    }

    #[test]
    fn runner_passes_through_verbatim_token() {
        assert_eq!(runner_string("my-agent"), "my-agent");
    }

    #[test]
    fn phase_returns_dash_when_empty() {
        assert_eq!(phase_string(""), "-");
    }

    #[test]
    fn phase_returns_value_verbatim() {
        assert_eq!(phase_string("started"), "started");
        assert_eq!(phase_string("working"), "working");
        assert_eq!(phase_string("review"), "review");
    }

    #[test]
    fn format_age_minutes_under_hour() {
        assert_eq!(format_age(0), "0m");
        assert_eq!(format_age(59), "0m");
        assert_eq!(format_age(180), "3m");
        assert_eq!(format_age(3599), "59m");
    }

    #[test]
    fn format_age_hours_and_minutes() {
        assert_eq!(format_age(3600), "1h0m");
        assert_eq!(format_age(4320), "1h12m");
        assert_eq!(format_age(90000), "25h0m");
    }

    #[test]
    fn age_cell_none_renders_empty() {
        assert_eq!(age_cell(None, 1_000), "");
    }

    #[test]
    fn age_cell_computes_from_epoch() {
        assert_eq!(age_cell(Some(1_000 - 180), 1_000), "3m");
    }

    #[test]
    fn age_cell_clamps_future_epoch() {
        assert_eq!(age_cell(Some(2_000), 1_000), "0m");
    }

    #[test]
    fn is_stale_none_is_not_stale() {
        assert!(!is_stale(None, 10_000));
    }

    #[test]
    fn is_stale_at_threshold_is_not_stale() {
        assert!(!is_stale(Some(10_000 - STALE_AFTER_SECS), 10_000));
    }

    #[test]
    fn is_stale_past_threshold_is_stale() {
        assert!(is_stale(Some(10_000 - STALE_AFTER_SECS - 1), 10_000));
    }

    #[test]
    fn is_stale_future_epoch_is_not_stale() {
        assert!(!is_stale(Some(20_000), 10_000));
    }

    #[test]
    fn parse_epoch_empty_is_none() {
        assert_eq!(parse_epoch(""), None);
    }

    #[test]
    fn parse_epoch_invalid_is_none() {
        assert_eq!(parse_epoch("abc"), None);
        assert_eq!(parse_epoch("-5"), None);
    }

    #[test]
    fn parse_epoch_parses_valid_with_whitespace() {
        assert_eq!(parse_epoch(" 1700000000 "), Some(1_700_000_000));
    }

    fn pending_row(name: &str) -> SessionRow {
        SessionRow {
            name: name.to_string(),
            idx: 1,
            marker: '-',
            display_name: name.to_string(),
            attn: "-".to_string(),
            runner: "-".to_string(),
            phase: "-".to_string(),
            wt: "-".to_string(),
            project: "-".to_string(),
            branch: PENDING.to_string(),
            status: PENDING.to_string(),
            pr: String::new(),
            last_active: None,
        }
    }

    #[test]
    fn apply_status_sets_matching_row_only() {
        let mut rows = vec![pending_row("a"), pending_row("b")];
        let applied = apply_status(
            &mut rows,
            StatusResult {
                name: "b".to_string(),
                branch: "feat".to_string(),
                status: "unmerged".to_string(),
            },
        );
        assert!(applied);
        assert_eq!(rows[0].branch, PENDING);
        assert_eq!(rows[0].status, PENDING);
        assert_eq!(rows[1].branch, "feat");
        assert_eq!(rows[1].status, "unmerged");
    }

    #[test]
    fn apply_status_unknown_name_changes_nothing() {
        let mut rows = vec![pending_row("a")];
        let before = rows.clone();
        let applied = apply_status(
            &mut rows,
            StatusResult {
                name: "gone".to_string(),
                branch: "x".to_string(),
                status: "merged".to_string(),
            },
        );
        assert!(!applied);
        assert_eq!(rows, before);
    }

    #[test]
    fn spawn_status_workers_no_jobs_is_disconnected() {
        let rx = spawn_status_workers(vec![]);
        assert!(rx.recv().is_err());
    }

    #[test]
    fn spawn_status_workers_non_git_dirs_yield_dash_results() {
        let base = std::env::temp_dir().join(format!("pckr-model-test-{}", std::process::id()));
        let mut jobs = Vec::new();
        for i in 0..5 {
            let dir = base.join(format!("s{i}"));
            std::fs::create_dir_all(&dir).unwrap();
            jobs.push(StatusJob {
                name: format!("s{i}"),
                path: dir,
                main_repo: None,
            });
        }
        let rx = spawn_status_workers(jobs);
        let mut results: Vec<StatusResult> = rx.iter().collect();
        results.sort_by(|a, b| a.name.cmp(&b.name));
        let expected: Vec<StatusResult> = (0..5)
            .map(|i| StatusResult {
                name: format!("s{i}"),
                branch: "-".to_string(),
                status: "-".to_string(),
            })
            .collect();
        assert_eq!(results, expected);
        let _ = std::fs::remove_dir_all(&base);
    }

    fn session_entry(name: &str) -> SessionEntry {
        SessionEntry {
            name: name.to_string(),
            path: String::new(),
            picker_status: String::new(),
            picker_server: String::new(),
            picker_runner: String::new(),
            picker_phase: String::new(),
            picker_pr: String::new(),
            picker_last_active: String::new(),
        }
    }

    #[test]
    fn apply_session_options_updates_option_fields_and_keeps_git_fields() {
        let mut rows = vec![pending_row("a")];
        rows[0].branch = "feat".to_string();
        rows[0].status = "unmerged".to_string();
        let entries = vec![SessionEntry {
            picker_status: "\u{2753}".to_string(),
            picker_server: "srv".to_string(),
            picker_runner: "claude".to_string(),
            picker_phase: "building".to_string(),
            picker_pr: "#42".to_string(),
            picker_last_active: "1700000000".to_string(),
            ..session_entry("a")
        }];
        apply_session_options(&mut rows, &entries);
        assert_eq!(rows[0].attn, "\u{2753}srv");
        assert_eq!(rows[0].runner, "claude");
        assert_eq!(rows[0].phase, "building");
        assert_eq!(rows[0].pr, "#42");
        assert_eq!(rows[0].last_active, Some(1_700_000_000));
        assert_eq!(rows[0].name, "a");
        assert_eq!(rows[0].idx, 1);
        assert_eq!(rows[0].marker, '-');
        assert_eq!(rows[0].display_name, "a");
        assert_eq!(rows[0].wt, "-");
        assert_eq!(rows[0].project, "-");
        assert_eq!(rows[0].branch, "feat");
        assert_eq!(rows[0].status, "unmerged");
    }

    #[test]
    fn apply_session_options_leaves_unmatched_rows_and_ignores_extra_entries() {
        let mut rows = vec![pending_row("a")];
        let before = rows.clone();
        let entries = vec![SessionEntry {
            picker_runner: "claude".to_string(),
            ..session_entry("gone")
        }];
        apply_session_options(&mut rows, &entries);
        assert_eq!(rows, before);
    }

    #[test]
    fn apply_session_options_empty_status_and_server_yields_dash_attn() {
        let mut rows = vec![pending_row("a")];
        rows[0].attn = "stale".to_string();
        let entries = vec![session_entry("a")];
        apply_session_options(&mut rows, &entries);
        assert_eq!(rows[0].attn, "-");
        assert_eq!(rows[0].runner, "-");
        assert_eq!(rows[0].phase, "-");
        assert_eq!(rows[0].last_active, None);
    }

    #[test]
    fn projects_of_jobs_dedupes_by_project_in_first_order() {
        let job = |name: &str, main_repo: Option<&str>| StatusJob {
            name: name.to_string(),
            path: PathBuf::from(format!("/wt/{name}")),
            main_repo: main_repo.map(PathBuf::from),
        };
        let jobs = vec![
            job("a1", Some("/r/alpha")),
            job("b1", Some("/r/beta")),
            job("none", None),
            job("a2", Some("/r/alpha")),
        ];
        assert_eq!(
            projects_of(&jobs),
            vec![
                ("alpha".to_string(), PathBuf::from("/r/alpha")),
                ("beta".to_string(), PathBuf::from("/r/beta")),
            ]
        );
    }
}
