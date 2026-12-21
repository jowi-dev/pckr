//! Per-project disk usage helpers.
//!
//! pckr shows per-project disk usage across all git worktrees in the tiled
//! view. Sizes are measured in the background by `du` and cached in a file
//! inside the project's git common dir, so a list build never waits on a disk
//! walk. Most helpers are pure (parsing, formatting); the I/O helpers
//! (`common_dir`, `worktree_paths`, `measure`, the cache read/write, and
//! `scan`) shell out to git and du or touch the cache file. `worktree_count`
//! reads the filesystem, and `common_dir` reads `.git` files before falling
//! back to git.

use std::fs::OpenOptions;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use crate::gitinfo::run_git_ok;

/// Cache file name inside the git common dir.
pub const CACHE_FILE: &str = "pckr-disk-usage";
/// Lock file name inside the git common dir, held while a scan runs.
pub const LOCK_FILE: &str = "pckr-disk-usage.lock";

/// A lock file older than this is treated as left behind by a crashed scan.
pub const LOCK_STALE_AFTER: Duration = Duration::from_secs(3600);
/// Age in seconds at which a cached measurement is refreshed.
pub const RESCAN_AFTER: u64 = 600;

/// A cached disk measurement for one project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskUsage {
    /// Total size across all worktrees, in KiB.
    pub kib: u64,
    /// Unix epoch seconds when the measurement finished.
    pub measured_at: u64,
}

/// Parses `git worktree list --porcelain` output into worktree paths, in order.
pub fn parse_worktree_list(porcelain: &str) -> Vec<PathBuf> {
    porcelain
        .lines()
        .filter_map(|l| l.strip_prefix("worktree "))
        .map(PathBuf::from)
        .collect()
}

/// Serializes a cache record as `"<measured_at> <kib>\n"`.
pub fn format_cache(u: &DiskUsage) -> String {
    format!("{} {}\n", u.measured_at, u.kib)
}

/// Parses a cache record; returns `None` unless it is exactly two u64 fields
/// (`measured_at` then `kib`).
pub fn parse_cache(s: &str) -> Option<DiskUsage> {
    let mut it = s.split_whitespace();
    let measured_at = it.next()?.parse().ok()?;
    let kib = it.next()?.parse().ok()?;
    if it.next().is_some() {
        return None;
    }
    Some(DiskUsage { kib, measured_at })
}

/// Sums the first field (KiB) of every non-empty line of `du -sk` output.
/// Returns `None` when there are no lines or any first field is not a u64.
pub fn parse_du_total(stdout: &str) -> Option<u64> {
    let mut total: u64 = 0;
    let mut any = false;
    for line in stdout.lines().filter(|l| !l.trim().is_empty()) {
        total = total.checked_add(line.split_whitespace().next()?.parse::<u64>().ok()?)?;
        any = true;
    }
    any.then_some(total)
}

/// Compact human size from KiB using 1024 steps (K, M, G, T). Below 10 of a
/// unit shows one decimal, otherwise an integer; rounds half up. K is always
/// an integer.
pub fn format_size(kib: u64) -> String {
    const UNITS: [&str; 4] = ["K", "M", "G", "T"];
    let kib = kib as u128;
    let mut idx = 0;
    while idx < 3 && kib >= 1024u128.pow(idx as u32 + 1) {
        idx += 1;
    }
    // Rounding can carry into the next unit (e.g. 1023.6K), so re-check.
    let whole = |idx: usize| {
        let div = 1024u128.pow(idx as u32);
        (kib + div / 2) / div
    };
    if idx < 3 && whole(idx) >= 1024 {
        idx += 1;
    }
    let div = 1024u128.pow(idx as u32);
    let tenths = (kib * 10 + div / 2) / div;
    if idx > 0 && tenths < 100 {
        format!("{}.{}{}", tenths / 10, tenths % 10, UNITS[idx])
    } else {
        format!("{}{}", whole(idx), UNITS[idx])
    }
}

/// Text of the tile line: worktree count and approximate disk size with age.
/// The `~` is deliberate: `du` counts APFS clones at full size.
pub fn disk_line(worktrees: Option<usize>, usage: Option<DiskUsage>, now: u64) -> String {
    let wt = match worktrees {
        Some(n) => format!("{n} wt"),
        None => "- wt".to_string(),
    };
    let size = match usage {
        Some(u) => format!(
            "~{} disk {} ago",
            format_size(u.kib),
            crate::model::format_age(now.saturating_sub(u.measured_at))
        ),
        None => "- disk".to_string(),
    };
    format!("{wt}  {size}")
}

/// Absolute git common dir of the project containing `path`; `None` when
/// `path` is not in a git repo.
///
/// Reads the `.git` entry at `path` when it can (see
/// `crate::gitinfo::read_common_dir`). Otherwise it runs
/// `git rev-parse --git-common-dir`.
pub fn common_dir(path: &Path) -> Option<PathBuf> {
    if let Some(dir) = crate::gitinfo::read_common_dir(path) {
        return Some(dir);
    }
    let out = run_git_ok(
        path,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    (!out.is_empty()).then(|| PathBuf::from(out))
}

/// Number of worktrees of the project whose git common dir is `common_dir`:
/// the main checkout (1) plus each entry in `<common_dir>/worktrees/` that has
/// a non-empty `gitdir` file. A missing `worktrees` dir means no linked
/// worktrees.
///
/// This matches the entries `git worktree list` prints, including prunable
/// ones (their worktree directory is gone but their admin entry remains).
/// Git skips entries whose `gitdir` file is missing or empty, and this does
/// too.
// No non-test caller yet: `model.rs` still counts with `worktree_paths`.
#[allow(dead_code)]
pub fn worktree_count(common_dir: &Path) -> usize {
    let linked = std::fs::read_dir(common_dir.join("worktrees"))
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| std::fs::read(e.path().join("gitdir")).is_ok_and(|b| !b.is_empty()))
                .count()
        })
        .unwrap_or(0);
    1 + linked
}

/// Every worktree path of the project containing `path`; empty on failure.
pub fn worktree_paths(path: &Path) -> Vec<PathBuf> {
    run_git_ok(path, &["worktree", "list", "--porcelain"])
        .map(|s| parse_worktree_list(&s))
        .unwrap_or_default()
}

/// Total KiB of the existing `paths`, from a single `du -sk`. Missing paths
/// are skipped; `None` if none exist or the output does not parse. A non-zero
/// du exit is tolerated (unreadable files are normal) when stdout parses.
pub fn measure(paths: &[PathBuf]) -> Option<u64> {
    let existing: Vec<&PathBuf> = paths.iter().filter(|p| p.exists()).collect();
    if existing.is_empty() {
        return None;
    }
    let out = Command::new("du")
        .arg("-sk")
        .args(existing)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    parse_du_total(&String::from_utf8_lossy(&out.stdout))
}

/// Reads the cached measurement from `<common_dir>/CACHE_FILE`.
pub fn read_cache(common_dir: &Path) -> Option<DiskUsage> {
    parse_cache(&std::fs::read_to_string(common_dir.join(CACHE_FILE)).ok()?)
}

/// Atomically writes the cache (temp file, then rename over `CACHE_FILE`).
pub fn write_cache(common_dir: &Path, u: &DiskUsage) -> std::io::Result<()> {
    let tmp = common_dir.join(format!("{CACHE_FILE}.tmp.{}", std::process::id()));
    std::fs::write(&tmp, format_cache(u))?;
    std::fs::rename(&tmp, common_dir.join(CACHE_FILE)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Measures every worktree of the project containing `path`, writes the
/// cache stamped with the time the measurement finished, and removes the lock file (best effort,
/// on every path once the common dir is known). Returns the usage.
///
/// This walks the disk and can take minutes on large projects, so it is meant
/// to run in a detached background process, never on a list build.
pub fn scan(path: &Path) -> Option<DiskUsage> {
    let dir = common_dir(path)?;
    let usage = measure(&worktree_paths(path)).map(|kib| DiskUsage {
        kib,
        measured_at: crate::model::now_epoch(),
    });
    if let Some(u) = &usage {
        let _ = write_cache(&dir, u);
    }
    let _ = std::fs::remove_file(dir.join(LOCK_FILE));
    usage
}

/// True when there is no cached measurement or it is at least `RESCAN_AFTER`
/// seconds old.
pub fn needs_scan(usage: Option<DiskUsage>, now: u64) -> bool {
    match usage {
        None => true,
        Some(u) => now.saturating_sub(u.measured_at) >= RESCAN_AFTER,
    }
}

/// Takes the scan lock in `common_dir`; false when another scan holds it. A
/// lock older than `LOCK_STALE_AFTER` is removed and taken over once.
fn acquire_lock(common_dir: &Path) -> bool {
    let lock = common_dir.join(LOCK_FILE);
    let create = || {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock)
            .is_ok()
    };
    if create() {
        return true;
    }
    let stale = std::fs::metadata(&lock)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age > LOCK_STALE_AFTER);
    if !stale {
        return false;
    }
    let _ = std::fs::remove_file(&lock);
    create()
}

/// Starts a detached `pckr disk-scan <root>` unless one is already running
/// (lock file in `common_dir`). Returns immediately; never waits on the scan.
pub fn spawn_scan(root: &Path, common_dir: &Path) {
    if !acquire_lock(common_dir) {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        let _ = std::fs::remove_file(common_dir.join(LOCK_FILE));
        return;
    };
    // A new process group keeps the scan out of the popup's foreground group,
    // so it survives the popup closing (the tty hangup signal targets that
    // group).
    let child = Command::new(exe)
        .arg("disk-scan")
        .arg(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn();
    match child {
        Ok(mut child) => {
            // Reap the child if pckr is still running when it finishes.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(_) => {
            let _ = std::fs::remove_file(common_dir.join(LOCK_FILE));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn worktree_list_parses_main_and_linked() {
        let fixture = "worktree /repo\nHEAD abc123\nbranch refs/heads/main\n\n\
worktree /repo-wt/a\nHEAD def456\nbranch refs/heads/a\n\n\
worktree /repo-wt/b c\nHEAD 0123\ndetached\nprunable gitdir file points to non-existent location\n\n\
worktree /repo.git\nbare\n";
        assert_eq!(
            parse_worktree_list(fixture),
            vec![
                PathBuf::from("/repo"),
                PathBuf::from("/repo-wt/a"),
                PathBuf::from("/repo-wt/b c"),
                PathBuf::from("/repo.git"),
            ]
        );
    }

    #[test]
    fn needs_scan_cases() {
        let at = |measured_at| {
            Some(DiskUsage {
                kib: 1,
                measured_at,
            })
        };
        assert!(needs_scan(None, 1000));
        assert!(!needs_scan(at(1000 - (RESCAN_AFTER - 1)), 1000));
        assert!(needs_scan(at(1000 - RESCAN_AFTER), 1000));
        assert!(needs_scan(at(0), 1_000_000));
        // Clock skew (measured in the future) is not stale.
        assert!(!needs_scan(at(2000), 1000));
    }

    #[test]
    fn worktree_list_empty_input() {
        assert!(parse_worktree_list("").is_empty());
    }

    #[test]
    fn cache_round_trip() {
        let u = DiskUsage {
            kib: 42,
            measured_at: 1_700_000_000,
        };
        assert_eq!(format_cache(&u), "1700000000 42\n");
        assert_eq!(parse_cache(&format_cache(&u)), Some(u));
    }

    #[test]
    fn cache_rejects_bad_input() {
        assert_eq!(parse_cache("garbage"), None);
        assert_eq!(parse_cache(""), None);
        assert_eq!(parse_cache("100"), None);
        assert_eq!(parse_cache("1 2 3"), None);
        assert_eq!(parse_cache("100 -5"), None);
        assert_eq!(parse_cache("-1 5"), None);
    }

    #[test]
    fn du_total_sums_first_fields() {
        assert_eq!(parse_du_total("120\t/a\n4\t/b c/d\n"), Some(124));
        assert_eq!(parse_du_total("120\t/a\n\n4\t/b\n"), Some(124));
    }

    #[test]
    fn du_total_none_cases() {
        assert_eq!(parse_du_total(""), None);
        assert_eq!(parse_du_total("\n\n"), None);
        assert_eq!(parse_du_total("120\t/a\nxyz\t/b\n"), None);
    }

    #[test]
    fn format_size_units() {
        assert_eq!(format_size(0), "0K");
        assert_eq!(format_size(512), "512K");
        assert_eq!(format_size(1023), "1023K");
        assert_eq!(format_size(1024), "1.0M");
        assert_eq!(format_size(1536), "1.5M");
        assert_eq!(format_size(10 * 1024), "10M");
        assert_eq!(format_size(136 * 1024 * 1024), "136G");
        assert_eq!(format_size(2 * 1024 * 1024 * 1024), "2.0T");
    }

    #[test]
    fn disk_line_without_usage() {
        assert_eq!(disk_line(Some(3), None, 100), "3 wt  - disk");
        assert_eq!(disk_line(None, None, 0), "- wt  - disk");
    }

    #[test]
    fn disk_line_with_usage() {
        let u = DiskUsage {
            kib: 136 * 1024 * 1024,
            measured_at: 760,
        };
        assert_eq!(
            disk_line(Some(12), Some(u), 1000),
            "12 wt  ~136G disk 4m ago"
        );
    }

    use std::sync::atomic::{AtomicU64, Ordering};

    /// A scratch directory under the temp dir, removed on drop (also on panic).
    struct ScratchDir {
        path: PathBuf,
    }

    impl ScratchDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir()
                .join(format!("pckr-disk-unit-{label}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            ScratchDir { path }
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// Runs git with an explicit identity and no signing; panics on failure.
    fn git_ok(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args([
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "-c",
                "commit.gpgsign=false",
            ])
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Number of worktrees git lists, counting prunable ones.
    fn git_worktree_count(dir: &Path) -> usize {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["worktree", "list", "--porcelain"])
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|l| l.starts_with("worktree "))
            .count()
    }

    /// A repo with one commit, so `git worktree add` works.
    fn repo_with_commit(scratch: &ScratchDir) -> PathBuf {
        let repo = scratch.path.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_ok(&repo, &["init", "-q"]);
        git_ok(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        repo
    }

    #[test]
    fn worktree_count_without_linked_worktrees() {
        let scratch = ScratchDir::new("count-plain");
        let repo = repo_with_commit(&scratch);

        let count = worktree_count(&common_dir(&repo).unwrap());
        assert_eq!(count, 1);
        assert_eq!(count, git_worktree_count(&repo));
    }

    #[test]
    fn worktree_count_with_two_linked_worktrees() {
        let scratch = ScratchDir::new("count-linked");
        let repo = repo_with_commit(&scratch);
        let wt_a = scratch.path.join("wt-a");
        let wt_b = scratch.path.join("wt-b");
        git_ok(
            &repo,
            &["worktree", "add", "-q", "-b", "a", wt_a.to_str().unwrap()],
        );
        git_ok(
            &repo,
            &["worktree", "add", "-q", "-b", "b", wt_b.to_str().unwrap()],
        );

        let common = common_dir(&repo).unwrap();
        assert_eq!(worktree_count(&common), 3);
        assert_eq!(worktree_count(&common), git_worktree_count(&repo));

        // Removing the directory leaves git's admin entry behind, which git
        // lists as prunable. The count must still include it.
        std::fs::remove_dir_all(&wt_a).unwrap();
        assert_eq!(worktree_count(&common), 3);
        assert_eq!(worktree_count(&common), git_worktree_count(&repo));
    }

    #[test]
    fn common_dir_reads_dot_git_for_checkout_and_linked_worktree() {
        let scratch = ScratchDir::new("common-dir");
        let repo = repo_with_commit(&scratch);
        let wt = scratch.path.join("wt");
        git_ok(
            &repo,
            &["worktree", "add", "-q", "-b", "c", wt.to_str().unwrap()],
        );

        let expected = repo.join(".git").canonicalize().unwrap();
        assert_eq!(common_dir(&repo), Some(expected.clone()));
        assert_eq!(common_dir(&wt), Some(expected));
    }

    #[test]
    fn worktree_count_skips_entries_without_gitdir() {
        let scratch = ScratchDir::new("count-gitdir");
        let common = scratch.path.join(".git");
        let worktrees = common.join("worktrees");
        std::fs::create_dir_all(worktrees.join("a")).unwrap();
        std::fs::write(worktrees.join("a/gitdir"), "/x/.git\n").unwrap();
        // No gitdir file at all.
        std::fs::create_dir_all(worktrees.join("b")).unwrap();
        // A gitdir file with no content.
        std::fs::create_dir_all(worktrees.join("c")).unwrap();
        std::fs::write(worktrees.join("c/gitdir"), "").unwrap();

        assert_eq!(worktree_count(&common), 2);
    }
}
