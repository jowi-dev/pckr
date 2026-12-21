//! Git branch/merge status and project-name resolution, ported verbatim
//! (per docs/parity.md) from the bash picker's git logic. All git calls are
//! local-only (read-only, never fetch).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeState {
    Merged,
    Unmerged,
    Detached,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchStatus {
    /// Empty when `state` is `Detached`.
    pub branch: String,
    pub state: MergeState,
}

fn run_git(path: &Path, args: &[&str]) -> Option<Output> {
    Command::new("git")
        .arg("-C")
        .arg(path)
        .args(args)
        .output()
        .ok()
}

/// Runs a git command and returns trimmed stdout, only on success.
pub(crate) fn run_git_ok(path: &Path, args: &[&str]) -> Option<String> {
    let output = run_git(path, args)?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Runs a git command and reports only success/failure of the exit status
/// (used for boolean queries like `--is-ancestor` / `--verify --quiet`).
fn run_git_status(path: &Path, args: &[&str]) -> bool {
    run_git(path, args)
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// `<path>/.git` is a regular file: true for linked worktrees, false for
/// regular checkouts (where `.git` is a directory) and non-git paths.
pub fn is_worktree(path: &Path) -> bool {
    path.join(".git").is_file()
}

/// The main checkout path for linked worktrees and the repo root for
/// regular checkouts: the git common dir, stripped of a trailing `/.git`.
///
/// Reads `<path>/.git` directly when it can (see `read_main_repo`), so the
/// common case starts no process. Otherwise it falls back to
/// `git -C <path> rev-parse --path-format=absolute --git-common-dir`, which
/// covers subdirectories of a checkout, submodules, and unusual layouts.
pub fn main_repo_of(path: &Path) -> Option<PathBuf> {
    if let Some(main_repo) = read_main_repo(path) {
        return Some(main_repo);
    }
    let common_dir = run_git_ok(
        path,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    if common_dir.is_empty() {
        return None;
    }
    strip_dot_git(PathBuf::from(common_dir))
}

/// Finds the git common dir of the checkout at `path` by reading `<path>/.git`
/// without running git.
///
/// - `.git` is a directory: `path` is a regular checkout's top level, and the
///   common dir is that `.git` directory.
/// - `.git` is a file with a `gitdir: <dir>` line: `path` is a linked
///   worktree. Git writes a `commondir` file into `<dir>` that holds the
///   common dir, relative to `<dir>`.
///
/// Returns `None` for anything else (no `.git` at `path`, or a gitdir with
/// no `commondir` file, as submodules have), so the caller can ask git. The
/// result is canonicalized because git resolves symlinks in the paths it
/// reports, and both paths must agree.
pub fn read_common_dir(path: &Path) -> Option<PathBuf> {
    let dot_git = path.join(".git");
    let common_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let contents = std::fs::read_to_string(&dot_git).ok()?;
        let gitdir = contents.lines().next()?.strip_prefix("gitdir:")?.trim();
        let gitdir = path.join(gitdir);
        let commondir = std::fs::read_to_string(gitdir.join("commondir")).ok()?;
        gitdir.join(commondir.trim())
    };
    common_dir.canonicalize().ok()
}

/// The main repo path for the checkout at `path`, read from its `.git` entry
/// (see `read_common_dir`).
fn read_main_repo(path: &Path) -> Option<PathBuf> {
    strip_dot_git(read_common_dir(path)?)
}

/// Turns a git common dir into the main repo path: `<repo>/.git` becomes
/// `<repo>`, and a bare repo's common dir is returned unchanged.
fn strip_dot_git(common_dir: PathBuf) -> Option<PathBuf> {
    if common_dir.ends_with(".git") {
        common_dir.parent().map(|p| p.to_path_buf())
    } else {
        Some(common_dir)
    }
}

/// Basename of `main_repo_of(path)`; `None` for non-git/missing paths.
pub fn project_name(path: &Path) -> Option<String> {
    let main_repo = main_repo_of(path)?;
    main_repo
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
}

/// Root-session-name derivation: main checkout dirname basename, with dots
/// mapped to dashes (matching tm's session naming).
pub fn root_session_name(path: &Path) -> Option<String> {
    let main_repo = main_repo_of(path)?;
    let basename = main_repo.file_name()?.to_string_lossy().to_string();
    Some(basename.replace('.', "-"))
}

/// The branch that merge status is measured against. Refs are shared by
/// every worktree of a repo, so callers listing many sessions can resolve
/// this once per main repo. Lookup order: `origin/HEAD` short name if non-empty ->
/// `origin/main` -> `origin/master` -> local `main` -> local `master` ->
/// give up (`None`).
pub fn resolve_base(path: &Path) -> Option<String> {
    if let Some(s) = run_git_ok(
        path,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    ) {
        if !s.is_empty() {
            return Some(s);
        }
    }
    for candidate in ["origin/main", "origin/master", "main", "master"] {
        if run_git_status(path, &["rev-parse", "--verify", "--quiet", candidate]) {
            return Some(candidate.to_string());
        }
    }
    None
}

fn is_ancestor(path: &Path, rev: &str, base: &str) -> bool {
    run_git_status(path, &["merge-base", "--is-ancestor", rev, base])
}

/// git-delete-squashed trick: build a synthetic commit with the same tree as
/// HEAD but parented on the merge-base, then check whether `git cherry`
/// considers it already upstream (a `-`-prefixed line). Any git failure
/// along the way means "not detectably squash-merged" (caller falls back to
/// `Unmerged`).
fn is_squash_merged(path: &Path, base: &str) -> bool {
    let mb = match run_git_ok(path, &["merge-base", base, "HEAD"]) {
        Some(s) if !s.is_empty() => s,
        _ => return false,
    };
    let tree = match run_git_ok(path, &["rev-parse", "HEAD^{tree}"]) {
        Some(s) if !s.is_empty() => s,
        _ => return false,
    };
    let synthetic = match run_git_ok(path, &["commit-tree", &tree, "-p", &mb, "-m", "_"]) {
        Some(s) if !s.is_empty() => s,
        _ => return false,
    };
    let cherry = match run_git_ok(path, &["cherry", base, &synthetic]) {
        Some(s) => s,
        None => return false,
    };
    cherry.lines().next().unwrap_or("").starts_with('-')
}

/// Branch + merge status for the worktree at `path`.
///
/// - Not a dir / not a git worktree -> `None`.
/// - Detached HEAD (`git branch --show-current` empty) -> `Detached` with
///   an empty branch name.
/// - No resolvable base, or base == current branch -> `None` (matches the
///   bash script's "empty output" behavior).
/// - Otherwise `Merged` (fast-forward ancestor or squash-merged) or
///   `Unmerged`.
pub fn branch_status(path: &Path) -> Option<BranchStatus> {
    branch_status_with_base(path, || resolve_base(path))
}

/// `branch_status`, but the base branch comes from `base` instead of a fresh
/// `resolve_base` call. `base` runs only when the worktree is on a branch,
/// so a caller can back it with a per-repo cache.
pub fn branch_status_with_base(
    path: &Path,
    base: impl FnOnce() -> Option<String>,
) -> Option<BranchStatus> {
    if !path.is_dir() {
        return None;
    }
    let inside = run_git_ok(path, &["rev-parse", "--is-inside-work-tree"])?;
    if inside != "true" {
        return None;
    }

    // NOTE: intentionally `git branch --show-current`, not
    // `git rev-parse --abbrev-ref HEAD` — a tag named `main` makes ref
    // shortening return `heads/main` instead of the branch name.
    let branch = run_git_ok(path, &["branch", "--show-current"]).unwrap_or_default();
    if branch.is_empty() {
        return Some(BranchStatus {
            branch: String::new(),
            state: MergeState::Detached,
        });
    }

    let base = base()?;
    let base_name = base.strip_prefix("origin/").unwrap_or(&base);
    if base_name == branch {
        return None;
    }

    let state = if is_ancestor(path, "HEAD", &base) || is_squash_merged(path, &base) {
        MergeState::Merged
    } else {
        MergeState::Unmerged
    };

    Some(BranchStatus { branch, state })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_worktree_true_for_regular_file_git() {
        let dir = std::env::temp_dir().join(format!("pckr-gitinfo-unit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".git"), "gitdir: /somewhere/else\n").unwrap();
        assert!(is_worktree(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn is_worktree_false_for_directory_git() {
        let dir =
            std::env::temp_dir().join(format!("pckr-gitinfo-unit-dir-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        assert!(!is_worktree(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A fresh directory under the temp dir, unique per test label.
    fn unit_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("pckr-gitinfo-unit-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git_ok(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    /// The main repo path as git itself reports it, for comparison.
    fn main_repo_via_git(path: &Path) -> PathBuf {
        let common = run_git_ok(
            path,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .unwrap();
        PathBuf::from(common).parent().unwrap().to_path_buf()
    }

    #[test]
    fn read_main_repo_regular_checkout_matches_git() {
        let dir = unit_dir("read-regular");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_ok(&repo, &["init", "-q"]);

        assert_eq!(read_main_repo(&repo), Some(main_repo_via_git(&repo)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_main_repo_linked_worktree_points_at_main_checkout() {
        let dir = unit_dir("read-worktree");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_ok(&repo, &["init", "-q"]);
        git_ok(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        let wt = dir.join("wt");
        git_ok(&repo, &["worktree", "add", "-q", wt.to_str().unwrap()]);

        assert_eq!(read_main_repo(&wt), Some(main_repo_via_git(&wt)));
        assert_eq!(read_main_repo(&wt), read_main_repo(&repo));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_main_repo_follows_relative_gitdir() {
        let dir = unit_dir("read-relative");
        let admin = dir.join("main/.git/worktrees/wt");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        let wt = dir.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), "gitdir: ../main/.git/worktrees/wt\n").unwrap();

        let expected = dir.join("main").canonicalize().unwrap();
        assert_eq!(read_main_repo(&wt), Some(expected));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_main_repo_none_when_gitdir_has_no_commondir() {
        // Submodules use a `.git` file too, but their gitdir has no
        // `commondir`; those fall back to asking git.
        let dir = unit_dir("read-submodule");
        let modules = dir.join("super/.git/modules/sub");
        std::fs::create_dir_all(&modules).unwrap();
        let sub = dir.join("super/sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join(".git"), "gitdir: ../.git/modules/sub\n").unwrap();

        assert_eq!(read_main_repo(&sub), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_main_repo_none_without_dot_git() {
        let dir = unit_dir("read-missing");
        assert_eq!(read_main_repo(&dir), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn root_session_name_maps_dots_to_dashes() {
        let dirname = format!("pckr-gitinfo-unit-dots.v1.2-{}", std::process::id());
        let dir = std::env::temp_dir().join(&dirname);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["init", "-q"])
            .status()
            .unwrap()
            .success());

        let name = root_session_name(&dir).unwrap();
        assert_eq!(name, dirname.replace('.', "-"));

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
