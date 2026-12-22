//! Linked worktrees that have no tmux session ("sessionless" worktrees),
//! shown as extra rows in the tiled view's drilled session list, and the
//! restore and delete actions on them.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// One linked worktree of a project, read from the admin entries in the
/// project's git common dir.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedWorktree {
    /// Worktree directory, as recorded in the admin entry's `gitdir` file.
    pub path: PathBuf,
    /// Main checkout of the project; git commands for this worktree run here.
    pub repo: PathBuf,
    /// True when `path` no longer exists (git lists the entry as prunable).
    pub missing: bool,
}

/// Why `git worktree remove` failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoveError {
    /// The worktree has modified or untracked files; `--force` would remove it.
    Dirty(String),
    /// Any other failure, such as a locked worktree or git failing to start.
    Other(String),
}

/// Lists the linked worktrees of the project whose git common dir is
/// `common_dir`, sorted by path. Each admin entry in `<common_dir>/worktrees/`
/// with a non-empty `gitdir` file is one worktree. The file holds the path of
/// `<worktree>/.git`; a relative path is resolved against the admin entry.
/// This reads files only and never runs git. A missing `worktrees` dir gives
/// an empty list. `repo` is copied into each result.
pub fn linked_worktrees(common_dir: &Path, repo: &Path) -> Vec<LinkedWorktree> {
    let mut found: Vec<LinkedWorktree> = std::fs::read_dir(common_dir.join("worktrees"))
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| {
                    let admin = entry.path();
                    let raw = std::fs::read_to_string(admin.join("gitdir")).ok()?;
                    let raw = raw.trim();
                    if raw.is_empty() {
                        return None;
                    }
                    let dot_git = if Path::new(raw).is_absolute() {
                        PathBuf::from(raw)
                    } else {
                        admin.join(raw)
                    };
                    let path = dot_git.parent()?.to_path_buf();
                    let missing = !path.exists();
                    Some(LinkedWorktree {
                        path,
                        repo: repo.to_path_buf(),
                        missing,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    found.sort_by(|a, b| a.path.cmp(&b.path));
    found
}

/// Drops the worktrees that have a session, keeping the input order. A
/// worktree has a session when one of `session_paths` is the worktree path or
/// lies under it, because a session started in `<worktree>/web` still belongs
/// to that worktree. Paths are compared component by component after
/// `std::fs::canonicalize`, using the raw path when canonicalize fails.
pub fn sessionless(
    worktrees: Vec<LinkedWorktree>,
    session_paths: &[PathBuf],
) -> Vec<LinkedWorktree> {
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let sessions: Vec<PathBuf> = session_paths.iter().map(|p| canon(p)).collect();
    worktrees
        .into_iter()
        .filter(|w| {
            let wt = canon(&w.path);
            !sessions.iter().any(|s| s.starts_with(&wt))
        })
        .collect()
}

/// Builds a tmux session name from the basename of `path`, replacing `.` and
/// `:` with `-` because tmux rejects them. If the name is already in
/// `existing`, appends `-2`, `-3`, and so on until the name is free.
pub fn session_name_for(path: &Path, existing: &[String]) -> String {
    let base = path
        .file_name()
        .map(|n| n.to_string_lossy().replace(['.', ':'], "-"))
        .unwrap_or_default();
    let mut name = base.clone();
    let mut n = 2;
    while existing.contains(&name) {
        name = format!("{base}-{n}");
        n += 1;
    }
    name
}

/// Sorts git's stderr from a failed `git worktree remove` into a `RemoveError`.
/// Text containing "use --force" means the worktree has changes and becomes
/// `Dirty`. Everything else, including the locked-worktree message that says
/// "use 'remove -f -f'", becomes `Other`. The message is the stderr trimmed,
/// without a leading "fatal: ".
pub fn classify_remove_error(stderr: &str) -> RemoveError {
    let trimmed = stderr.trim();
    let msg = trimmed
        .strip_prefix("fatal: ")
        .unwrap_or(trimmed)
        .to_string();
    if stderr.contains("use --force") {
        RemoveError::Dirty(msg)
    } else {
        RemoveError::Other(msg)
    }
}

/// True when the worktree has modified tracked files or untracked files,
/// which is when a plain `git worktree remove` refuses. Ignored files do not
/// count, because git removes them without `--force`. Runs
/// `git status --porcelain` in the worktree; an error carries git's stderr,
/// or the spawn error when git cannot start.
pub fn has_changes(wt: &LinkedWorktree) -> Result<bool, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(&wt.path)
        .args(["status", "--porcelain", "--ignore-submodules=none"])
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(!output.stdout.is_empty())
}

/// Removes a linked worktree. For a missing worktree it runs `git worktree
/// prune` in `wt.repo`. Otherwise it runs `git worktree remove` (with
/// `--force` when `force` is true), then prunes best-effort. A failed remove
/// is classified by `classify_remove_error`; a prune failure for a missing
/// worktree, or git failing to start, is `Other`.
///
/// Each git child runs in its own process group. The popup's tty hangup
/// signal targets the foreground group, so a removal keeps running when the
/// user closes the popup mid-remove, instead of leaving a half-deleted
/// worktree. `actions::spawn_kill` detaches `pckr kill` the same way.
pub fn remove(wt: &LinkedWorktree, force: bool) -> Result<(), RemoveError> {
    let git_cmd = || {
        let mut cmd = Command::new("git");
        cmd.process_group(0).arg("-C").arg(&wt.repo);
        cmd
    };
    let git = |args: &[&str]| git_cmd().args(args).output();
    if wt.missing {
        return match git(&["worktree", "prune"]) {
            Ok(o) if o.status.success() => Ok(()),
            Ok(o) => Err(RemoveError::Other(
                String::from_utf8_lossy(&o.stderr).trim().to_string(),
            )),
            Err(e) => Err(RemoveError::Other(e.to_string())),
        };
    }
    let mut cmd = git_cmd();
    cmd.args(["worktree", "remove"]);
    if force {
        cmd.arg("--force");
    }
    match cmd.arg(&wt.path).output() {
        Ok(o) if o.status.success() => {
            let _ = git(&["worktree", "prune"]);
            Ok(())
        }
        Ok(o) => Err(classify_remove_error(&String::from_utf8_lossy(&o.stderr))),
        Err(e) => Err(RemoveError::Other(e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
                .join(format!("pckr-wt-unit-{label}-{}-{n}", std::process::id()));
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

    /// A repo with one commit that tracks `file.txt`.
    fn repo_with_commit(scratch: &ScratchDir) -> PathBuf {
        let repo = scratch.path.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_ok(&repo, &["init", "-q"]);
        std::fs::write(repo.join("file.txt"), "one\n").unwrap();
        git_ok(&repo, &["add", "file.txt"]);
        git_ok(&repo, &["commit", "-q", "-m", "init"]);
        repo
    }

    /// Adds a linked worktree `name` next to the repo and returns its path.
    fn add_worktree(scratch: &ScratchDir, repo: &Path, name: &str) -> PathBuf {
        let wt = scratch.path.join(name);
        git_ok(
            repo,
            &["worktree", "add", "-q", "-b", name, wt.to_str().unwrap()],
        );
        wt
    }

    fn canon(p: &Path) -> PathBuf {
        std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
    }

    /// Linked worktree paths git lists, excluding the main checkout.
    fn git_linked_paths(repo: &Path) -> Vec<PathBuf> {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["worktree", "list", "--porcelain"])
            .output()
            .unwrap();
        let mut paths: Vec<PathBuf> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|l| l.strip_prefix("worktree "))
            .map(PathBuf::from)
            .skip(1)
            .collect();
        paths.sort();
        paths
    }

    fn wt(path: &str) -> LinkedWorktree {
        LinkedWorktree {
            path: PathBuf::from(path),
            repo: PathBuf::from("/repo"),
            missing: false,
        }
    }

    #[test]
    fn linked_worktrees_without_worktrees_dir_is_empty() {
        let scratch = ScratchDir::new("none");
        let repo = repo_with_commit(&scratch);
        assert!(linked_worktrees(&repo.join(".git"), &repo).is_empty());
    }

    #[test]
    fn linked_worktrees_matches_git_list() {
        let scratch = ScratchDir::new("list");
        let repo = repo_with_commit(&scratch);
        add_worktree(&scratch, &repo, "zeta");
        add_worktree(&scratch, &repo, "alpha");
        let found = linked_worktrees(&repo.join(".git"), &repo);
        let got: Vec<PathBuf> = found.iter().map(|w| canon(&w.path)).collect();
        let mut want: Vec<PathBuf> = git_linked_paths(&repo).iter().map(|p| canon(p)).collect();
        want.sort();
        assert_eq!(got.len(), 2);
        assert_eq!(got, want);
        assert!(found.iter().all(|w| !w.missing && w.repo == repo));
        let paths: Vec<&PathBuf> = found.iter().map(|w| &w.path).collect();
        let mut sorted = paths.clone();
        sorted.sort();
        assert_eq!(paths, sorted);
    }

    #[test]
    fn linked_worktrees_marks_deleted_dir_missing() {
        let scratch = ScratchDir::new("missing");
        let repo = repo_with_commit(&scratch);
        let gone = add_worktree(&scratch, &repo, "gone");
        add_worktree(&scratch, &repo, "kept");
        std::fs::remove_dir_all(&gone).unwrap();
        let found = linked_worktrees(&repo.join(".git"), &repo);
        assert_eq!(found.len(), 2);
        let gone_entry = found.iter().find(|w| w.path.ends_with("gone")).unwrap();
        let kept_entry = found.iter().find(|w| w.path.ends_with("kept")).unwrap();
        assert!(gone_entry.missing);
        assert!(!kept_entry.missing);
    }

    #[test]
    fn linked_worktrees_skips_empty_gitdir_and_resolves_relative() {
        let scratch = ScratchDir::new("gitdir");
        let common = scratch.path.join("common");
        let empty = common.join("worktrees").join("empty");
        let rel = common.join("worktrees").join("rel");
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::create_dir_all(&rel).unwrap();
        std::fs::write(empty.join("gitdir"), "").unwrap();
        std::fs::write(rel.join("gitdir"), "../../../elsewhere/.git\n").unwrap();
        let found = linked_worktrees(&common, Path::new("/r"));
        assert_eq!(found.len(), 1);
        assert!(found[0].missing);
        assert!(found[0].path.ends_with("elsewhere"));
        assert!(found[0].path.starts_with(&rel));
    }

    #[test]
    fn sessionless_drops_paths_with_sessions() {
        let scratch = ScratchDir::new("sessionless");
        let a = scratch.path.join("a");
        let b = scratch.path.join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let mk = |p: &Path| LinkedWorktree {
            path: p.to_path_buf(),
            repo: PathBuf::from("/repo"),
            missing: false,
        };
        // The session path reaches `a` through a `..` hop; canonicalize equates them.
        let via = scratch.path.join("b").join("..").join("a");
        let kept = sessionless(vec![mk(&b), mk(&a)], &[via]);
        assert_eq!(kept, vec![mk(&b)]);
    }

    #[test]
    fn sessionless_drops_worktrees_with_a_session_in_a_subdirectory() {
        let input = vec![wt("/nope/one"), wt("/nope/two"), wt("/nope/twofold")];
        let kept = sessionless(input, &[PathBuf::from("/nope/two/web")]);
        assert_eq!(kept, vec![wt("/nope/one"), wt("/nope/twofold")]);
    }

    #[test]
    fn sessionless_falls_back_to_raw_paths() {
        let input = vec![wt("/nope/one"), wt("/nope/two"), wt("/nope/three")];
        let kept = sessionless(input, &[PathBuf::from("/nope/two")]);
        assert_eq!(kept, vec![wt("/nope/one"), wt("/nope/three")]);
        assert!(sessionless(vec![], &[PathBuf::from("/x")]).is_empty());
    }

    #[test]
    fn session_name_uses_basename_and_replaces_chars() {
        assert_eq!(session_name_for(Path::new("/w/feature"), &[]), "feature");
        assert_eq!(
            session_name_for(Path::new("/w/review--853.AX:977"), &[]),
            "review--853-AX-977"
        );
    }

    #[test]
    fn session_name_avoids_collisions() {
        let existing = vec!["feature".to_string(), "feature-2".to_string()];
        assert_eq!(
            session_name_for(Path::new("/w/feature"), &existing),
            "feature-3"
        );
        let one = vec!["a-b".to_string()];
        assert_eq!(session_name_for(Path::new("/w/a.b"), &one), "a-b-2");
    }

    #[test]
    fn classify_dirty_message() {
        let err = "fatal: '/w/x' contains modified or untracked files, use --force to delete it\n";
        assert_eq!(
            classify_remove_error(err),
            RemoveError::Dirty(
                "'/w/x' contains modified or untracked files, use --force to delete it".into()
            )
        );
    }

    #[test]
    fn classify_locked_and_other_messages() {
        let locked = "fatal: cannot remove a locked working tree, lock reason: x\nuse 'remove -f -f' to override or unlock first\n";
        assert!(matches!(
            classify_remove_error(locked),
            RemoveError::Other(_)
        ));
        assert_eq!(
            classify_remove_error("fatal: nope"),
            RemoveError::Other("nope".into())
        );
        assert_eq!(classify_remove_error(""), RemoveError::Other(String::new()));
    }

    #[test]
    fn remove_clean_worktree() {
        let scratch = ScratchDir::new("rm-clean");
        let repo = repo_with_commit(&scratch);
        let path = add_worktree(&scratch, &repo, "clean");
        let found = linked_worktrees(&repo.join(".git"), &repo);
        assert_eq!(remove(&found[0], false), Ok(()));
        assert!(!path.exists());
        assert!(linked_worktrees(&repo.join(".git"), &repo).is_empty());
    }

    #[test]
    fn remove_dirty_worktree_needs_force() {
        let scratch = ScratchDir::new("rm-dirty");
        let repo = repo_with_commit(&scratch);
        let path = add_worktree(&scratch, &repo, "dirty");
        std::fs::write(path.join("file.txt"), "changed\n").unwrap();
        std::fs::write(path.join("new.txt"), "untracked\n").unwrap();
        let found = linked_worktrees(&repo.join(".git"), &repo);
        assert!(matches!(
            remove(&found[0], false),
            Err(RemoveError::Dirty(_))
        ));
        assert!(path.join("file.txt").exists());
        assert!(path.join("new.txt").exists());
        assert_eq!(remove(&found[0], true), Ok(()));
        assert!(!path.exists());
    }

    #[test]
    fn remove_missing_worktree_prunes_entry() {
        let scratch = ScratchDir::new("rm-missing");
        let repo = repo_with_commit(&scratch);
        let path = add_worktree(&scratch, &repo, "gone");
        std::fs::remove_dir_all(&path).unwrap();
        let found = linked_worktrees(&repo.join(".git"), &repo);
        assert!(found[0].missing);
        assert_eq!(remove(&found[0], false), Ok(()));
        assert!(linked_worktrees(&repo.join(".git"), &repo).is_empty());
    }

    #[test]
    fn has_changes_matches_what_git_worktree_remove_refuses() {
        let scratch = ScratchDir::new("has-changes");
        let repo = repo_with_commit(&scratch);
        std::fs::write(repo.join(".gitignore"), "*.log\n").unwrap();
        git_ok(&repo, &["add", ".gitignore"]);
        git_ok(&repo, &["commit", "-q", "-m", "ignore logs"]);
        let clean = add_worktree(&scratch, &repo, "clean");
        let modified = add_worktree(&scratch, &repo, "modified");
        let untracked = add_worktree(&scratch, &repo, "untracked");
        let ignored = add_worktree(&scratch, &repo, "ignored");
        std::fs::write(modified.join("file.txt"), "changed\n").unwrap();
        std::fs::write(untracked.join("new.txt"), "new\n").unwrap();
        std::fs::write(ignored.join("run.log"), "log\n").unwrap();

        let check = |path: &Path| {
            has_changes(&LinkedWorktree {
                path: path.to_path_buf(),
                repo: repo.clone(),
                missing: false,
            })
        };
        assert_eq!(check(&clean), Ok(false));
        assert_eq!(check(&modified), Ok(true));
        assert_eq!(check(&untracked), Ok(true));
        assert_eq!(check(&ignored), Ok(false));
        assert!(check(&scratch.path.join("not-a-worktree")).is_err());
    }
}
