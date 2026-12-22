# pckr — parity spec and design decisions

pckr is a standalone tmux session picker TUI (Rust + ratatui), replacing
`scripts/tmux-session-picker.sh` in jowi-dev/devtools (devtools ticket GH-2).
This document is the behavioral contract ported from the bash script; the
devtools cutover PR deletes the script once every item here holds.

## Invocation

`pckr` with no arguments launches the TUI (designed to run inside
`tmux display-popup -E`). Subcommands (all also used by tests):

- `pckr list [--plain]` — print the session table. `--plain` prints the raw
  11-field TSV; without it, print the padded, colored table (header first).
- `pckr branch-status <path>` — print `<branch> [merged|unmerged]`,
  `[detached]`, or nothing; always exit 0.
- `pckr disk-scan <path>` — measure every worktree of the project containing
  `<path>` (from `git worktree list`) with one `du -sk`, write `<epoch> <kib>`
  to `pckr-disk-usage` in the git common dir, remove `pckr-disk-usage.lock`;
  always exits 0. Internal: spawned in the background by the tiled view.
  Additive, no bash-picker equivalent.
- `pckr project-name <path>` — print parent-repo basename or `-`; exit 0.
- `pckr kill <session>` — kill session + worktree cleanup (below); exit 0.
- `pckr root-session [<session>]` — print the root session name for a
  worktree session (resolution below); exit non-zero only if unresolvable.
- `pckr jump-root [<session>]` — switch client to the root session; never
  fails: unresolvable root, root == self, or missing root session prints a
  message and exits 0 without switching.

Unknown subcommands print usage to stderr and exit 2 (the bash script hung
by falling through to the interactive UI; do not reproduce that bug).

## Session list

Source: `tmux list-sessions -F '#{session_name}|#{session_path}|#{@picker_status}|#{@picker_server}|#{@picker_runner}|#{@picker_phase}|#{@picker_pr}|#{@picker_last_active}'`.

Row fields (the 11-field TSV output for `--plain`, one row per session):
1. `name` — machine key, never displayed.
2. `idx` — 1-based row number.
3. `marker` — `*` if this is the current session (`display-message -p '#S'`), else `-`.
4. `name` again — display copy.
5. `attn` — `@picker_status` and `@picker_server` values concatenated with no
   separator; `-` if both empty.
6. `wt` — `wt` if `<session_path>/.git` is a regular FILE (linked worktree), else `-`.
7. `project` — see project-name; `-` on failure.
8. `branch` — from branch-status; `-` if none.
9. `status` — `merged` / `unmerged` / `detached` / `-`.
10. `runner` — `@picker_runner` value verbatim; `-` if empty (appended last so existing positional consumers are unaffected).
11. `age` — formatted age in minutes since @picker_last_active (e.g. `3m`, `1h12m`),
    or `-` when the option is unset or unparseable as a non-negative integer
    (appended after `runner` for the same reason).

The table (and the TUI) additionally shows a display-only PHASE column right
after RUNNER: the `@picker_phase` value verbatim, `-` when empty. `--plain`
omits it. This is a deliberate divergence from the bash picker (GH-11).

Table rendering: header `#`, ` ` (marker), `SESSION`, `ATTN`, `AGE`, `RUNNER`, `PHASE`, `WT`,
`PROJECT`, `BRANCH`, `STATUS`; columns padded to max plain-text width
(`#` right-justified, rest left), two spaces between columns. Colors:
`status` green when `merged` and no phase is set; `merged` with a phase
set is uncolored; yellow when `unmerged`/`detached`; `branch` always dim;
`age` red when strictly older than 15 minutes; `phase` red when `blocked`;
nothing else colored.
The TUI redraws every 5 seconds so ages stay current between keypresses.

### PR column (additive, GH-16)

The per-session user option `@picker_pr` is free text set by an outside
writer (e.g. `ci:pass rev:1/1`). When at least one row has a non-empty
value, the table (`pckr list`, the TUI flat view, and the tiled view's
drilled session list) appends a trailing `PR` column after `STATUS`,
rendering each value verbatim and uncolored; rows without a value get an
empty cell. When no row has a value the column is omitted and output is
identical to the parity table above. `@picker_pr` is not part of the
11-field `--plain` TSV. pckr never parses the value.

### Refresh hook (plugin trigger contract — NEW, replaces hardcoded phoenix call)

Before building the list (initial and every refresh), read the tmux GLOBAL
user option `@picker_refresh_cmd`; if non-empty, run it via `sh -c`,
discarding output and errors. devtools sets it to invoke
`phoenix-picker-server.sh detect`. pckr knows nothing about phoenix.

`pckr list` runs the hook and waits for it to exit before it builds the list.
The TUI starts the hook in the background at the same time as the first list
build (and at each refresh). It draws without waiting. When the hook exits,
the TUI re-reads the per-session `@picker_*` options and `@picker_usage` and
applies them. BRANCH and STATUS already computed are kept.

### Usage line (plugin display contract — NEW, outside the bash picker)

At every list build, read the tmux GLOBAL user option `@picker_usage`. The
TUI reads it again when the refresh hook exits. If non-empty, the TUI renders
it verbatim on its own line directly under the help line, in every view, in
a single style (cyan). pckr never parses, thresholds, or recolors the value; a writer script outside
pckr computes it. When unset or empty, no line is added and the layout is unchanged.
`pckr list` output is unaffected.

## branch-status logic (ported verbatim from bash)

- Not a dir / not a git worktree → empty output, exit 0.
- Branch via `git branch --show-current` (NOT `rev-parse --abbrev-ref`:
  a tag named `main` makes ref-shortening return `heads/main`). Empty
  branch → `[detached]`.
- `resolve_base` order: `origin/HEAD` short name if non-empty →
  `origin/main` → `origin/master` → local `main` → local `master` → give up
  (empty output). Base short name == current branch → empty output.
- `git merge-base --is-ancestor HEAD <base>` → `<branch> [merged]`.
- Squash detection (git-delete-squashed trick): `mb = merge-base base HEAD`;
  `tree = rev-parse HEAD^{tree}`; `synthetic = commit-tree tree -p mb -m _`;
  `git cherry base synthetic` starting with `-` → `[merged]`, else
  `[unmerged]`. Any git failure along the way → `[unmerged]`.
- All git calls local-only; never fetch.

## project-name logic

`git -C <path> rev-parse --path-format=absolute --git-common-dir`, strip
trailing `/.git`, basename. Yields the parent repo name for linked worktrees
and the repo name for regular checkouts; `-` for non-git/missing paths.

pckr gets the same answer without starting git when it can: it reads
`<path>/.git` (a directory for a regular checkout, or a `gitdir:` file whose
target holds a `commondir` file for a linked worktree) and canonicalizes the
result the way git does. Any other layout falls back to the git command
above. When listing sessions, pckr also runs `resolve_base` once per main
repo instead of once per session, because every worktree of a repo shares
its refs.

## Kill flow

1. Refuse to kill the current session (silent no-op).
2. TUI only: classify the session via `tm runs kill-safety` (see below).
   The TUI runs the check on a background thread and draws the row struck
   through while it runs. `safe` proceeds straight to step 3. Any other tier
   unstrikes the row and puts `kill '<name>': <label>[: <reason>]; press x
   again to confirm` on the prompt line; the next `x` on that row arms
   ConfirmKill without asking `tm` again (see TUI behavior). If the popup
   closes before the check finishes, nothing is killed. The CLI `pckr kill <session>`
   subcommand skips classification entirely and always proceeds straight to
   step 3.
   TUI only: once the kill is approved, the TUI marks the row as closing
   and starts a detached `pckr kill <session>` in its own process group,
   which runs steps 3-6. The TUI does not wait for it and does not reload
   the list. This is a deliberate divergence from the bash picker, which
   blocked on the kill and reloaded after it. The detached process keeps
   running if the popup closes.
3. Capture `#{session_path}` BEFORE killing.
4. `tmux kill-session -t <session>` (best-effort).
5. If the path exists and `<path>/.git` is a file:
   `main_repo = git-common-dir` minus `/.git`; then
   `git -C <main_repo> worktree remove <path>` (no `--force`, best-effort);
   then `git -C <main_repo> worktree prune` (best-effort). Without
   `--force`, git refuses to remove a worktree with modified or untracked
   files, a lock, or submodules — in that case the directory is left in
   place with no fallback removal. This is a deliberate divergence from the
   predecessor bash script, which force-removed and fell back to
   `rm -rf <path>`; that combination once destroyed a real worktree's
   uncommitted work (GH-1).
6. Always exit 0.

### Kill-safety classification (tm dependency contract)

TUI kills (never CLI `pckr kill`) run `tm runs kill-safety <session_name>` to
classify the session before touching it (contract: tskmstr's
`docs/decisions/0005-kill-safety-classification.md`). stdout line 1 is one of
`live-run` / `root-session` / `safe` / `unknown`; line 2 is a human-readable
reason, display-only, never branched on. Non-zero exit, an unrecognized line
1 token, or `tm` not being installed all collapse to `unknown`. This is a
deliberate divergence from the bash picker, which killed unconditionally with
no classification step. Classification runs once per `x` keypress (skipped
entirely for the current session, see Kill flow above). `tm` can consult `gh`
and take several seconds, so the TUI runs it on a background thread and stays
responsive. This is a deliberate divergence from the bash picker.

### PR open (gh dependency contract)

TUI `o` key runs `gh pr view --web` with the session path as the current
working directory, capturing output (the TUI owns the terminal). First stderr
line shown on non-zero exit; `gh` not installed → `pr: gh unavailable`. The
picker stays open in every case: success proceeds silently, failure shows a
one-line `pr: <error>` message on the prompt line (cleared by the next key
press, per the status message contract). This key is additive: the bash picker had no equivalent.

## root-session / jump-root

Resolution order: (1) the session's `@root_session` tmux option if
non-empty; (2) fallback: if the session path's `.git` is a file, derive the
root session name from the main checkout's dirname basename with dots
mapped to dashes (matching tm's session naming). `jump-root` switches the
client to that session and never aborts the caller.

## Background git status

The TUI draws rows before git status is known. BRANCH and STATUS show `…`
until that session's result arrives. Tile unmerged counts include only rows
whose status is known. Results come from parallel workers and are applied by
session name, so a result for a session that a refresh removed is dropped.
Quitting does not wait for workers. `pckr list` waits for every result and
its output is unchanged, but it computes them on the same parallel workers.
This is a deliberate divergence from the bash picker, which blocked on every
git check before drawing.

## TUI behavior (modal)

- NORMAL mode (flat view, one `t` from launch): status line
  `[N] session >`; header/help line
  `NORMAL — enter:switch | x:kill | o:pr | r:refresh | g:root | t:tiles | 1-9:jump | i:filter | q/esc:quit | [merged]=safe to close`.
  Keys: `j`/`k` (and arrows) move selection; `enter` switch to selected
  session and exit; `x` on the current session is a silent no-op (short-
  circuits before classification); `x` on any other row classifies it (kill
  flow above) in the background — `safe` starts the background kill
  silently; any other tier unstrikes the row, and the next `x` on it enters
  ConfirmKill. A row whose kill has started is
  drawn struck through and in gray and stays listed until the next refresh;
  `x` on it does nothing. `r` refreshes the list; `o` runs `gh pr view --web` in the
  selected session's path, best-effort — the picker stays open; if `gh` is
  missing, fails, or the session has no path, a one-line `pr: <reason>`
  message replaces the prompt line until the next key; `g` jump-root of the
  CURRENT session (no arg) and exit; digits `1`-`9` select row N of the
  currently visible (filtered) list and accept — no-op if N exceeds visible
  rows; `i` enter INSERT; `q` or `esc` quit.
- INSERT mode: status line `[I] filter > <query>`; help line
  `INSERT — type to filter | enter:switch | esc:normal mode`. All typed
  printable chars edit the filter (case-insensitive subsequence match on the
  display row text); backspace deletes; `enter` accepts the selected match;
  `esc` returns to NORMAL keeping the filter applied. Single-key commands
  (x, o, q, digits, g, i, j, k) MUST NOT trigger while in INSERT.
- ConfirmKill mode (armed by `x` on a row whose classification came back
  `live-run`, `root-session`, or `unknown`): help line exactly
  `y=kill  any other key=cancel`; prompt line
  `Kill '<name>' + worktree? [<label>] <reason>`, where `<label>` is
  `live run` / `root session` / `unclassified` (unclassified covers
  `unknown`) and the trailing `<reason>` is omitted entirely when the tier's
  reason string is empty. `y`/`Y` confirms and proceeds to the kill flow;
  ANY other key (including digits, `g`, `i`, `o`, `q`, `esc`) cancels back to
  NORMAL, discarding the pending kill, leaving the session and worktree
  untouched. Single-key NORMAL commands (j, k, g, digits, i, o, q, x) MUST NOT
  trigger while in ConfirmKill — every non-`y`/`Y` key is swallowed by the
  cancel path instead.
- The filter persists when returning to NORMAL (digits then index into the
  filtered rows), matching the bash/fzf behavior.
- Selection clamps into range after refresh/filter changes.
- List refresh (`r`) starts the refresh hook in the background and rebuilds
  the list. The bash picker reloaded after every kill; pckr reloads only on
  `r`, so rows do not move while the user marks several sessions. A refresh
  drops the rows of sessions that no longer exist. When the hook
  exits, the TUI re-reads the per-session `@picker_*` options and
  `@picker_usage`.

### Tiled view (additive, outside parity scope)

pckr launches into a tiled per-project view that did not exist in the bash
picker; it is documented in the README, not here. `t` toggles between the
tiled view and the flat view. The flat view above is the parity surface:
once in it (one `t` from launch), it opens in NORMAL mode and every
guarantee in this document holds unchanged. The tiled view adds one optional
global tmux option, `@picker_tile_cmd` (documented in the README), and no
`tm` dependency; its kill path reuses the same classification and
ConfirmKill flow described above. Tiles also roll up an active count from
`@picker_phase` = `working` sessions per project, and mark projects with
`@picker_phase` = `blocked` sessions with a `[N blocked]` count. Tiles also
show the project's worktree count and cached disk size, filled by the
background `pckr disk-scan` (documented in the README). In the tiles focus,
`/` starts a project-name search: each typed printable character appends to
the search, which matches the project name as a case-insensitive subsequence,
and only the matching tiles stay visible. `backspace` deletes a character,
`left`/`right` move between the matches, `enter` opens the selected match and
clears the search (it does nothing when no tile matches), and `esc` cancels
the search and selects the project that was selected before `/`.
The drilled list also shows the project's sessionless worktrees as dimmed rows
after the session rows, with restore on `enter` and delete on `x`. `x` asks no
question for a clean worktree: it runs plain `git worktree remove` in the
background and strikes the row through. A deleted row stays listed, struck
through, until the next refresh. Before removing, pckr waits up to 150ms for
`git status --porcelain` in the worktree. When that check finds modified or
untracked files, `x` opens a popup where `y` runs `--force` and `n`/`c`/`esc`
cancels; every other key is ignored. When the check is slower than 150ms and
later finds changes, pckr unstrikes the row and shows the reason on the prompt
line, and the next `x` opens the popup. Force applies only to those rows. The
kill flow for session rows still never forces.

## Environment

- `TMUX_PICKER_SOCKET` — when set, ALL tmux invocations use
  `tmux -L <socket>` (superset of the bash script, which honored it only in
  root-session/jump-root; required for isolated integration tests).
- No other environment is read.

## Non-goals / kept out

- `@picker_status` semantics (❓ outranks ⏸) stay in the writer scripts
  (claude-picker-attention.sh); pckr only renders the option value.
- Phoenix detection stays in phoenix-picker-server.sh; pckr only runs the
  generic `@picker_refresh_cmd`.
- Ready-ticket and spend logic (which issues count as ready to pick up,
  e.g. via `tm ready`, and spend totals, e.g. via `tm runs`) stays in the
  writer script behind `@picker_tile_cmd`; pckr only runs the command and
  renders the recognized fields verbatim.
- `@picker_phase` writers (tm runs / devtools hooks) live outside pckr; pckr
  only renders the value verbatim.
- `@picker_pr` content (CI/review state) is produced by the writer; pckr
  only renders the option value.
