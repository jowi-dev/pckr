//! Pure TUI state machine: mode, filter, selection, and the key-event ->
//! effect mapping described in docs/parity.md, "TUI behavior (modal)".
//!
//! This module knows nothing about tmux or the terminal; it operates on
//! `SessionRow`s from `model::build_pending_rows` (BRANCH and STATUS start as
//! `model::PENDING` and are filled in later by `App::apply_status`) and reports intent via
//! `Effect`, so it's unit-testable without a real tmux server or terminal.
//!
//! The drilled list shows a project's session rows first, then its sessionless
//! linked worktrees (see `DrillItem`). The UI layer supplies those worktrees
//! through `App::set_worktrees` and runs the `Restore` and `RemoveWorktree` effects.

use crate::kill_safety::KillTier;
use crate::model::{self, ProjectDisk, SessionRow, StatusResult, TileFields};
use crate::worktree::LinkedWorktree;
use std::path::{Path, PathBuf};

/// Editing mode. Mirrors the two-mode contract from parity.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Insert,
    /// Tiered kill confirmation is armed; see `App::pending_kill`.
    ConfirmKill,
    /// Typing a project-name search in the tile grid; see `App::tile_search`.
    TileSearch,
    /// The force-delete popup is open for a worktree with modified or
    /// untracked files; see `App::pending_remove`.
    ConfirmRemove,
}

/// A kill request awaiting confirmation (armed by `App::arm_confirm_kill`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingKill {
    pub name: String,
    pub tier: KillTier,
    pub reason: String,
}

/// A forced worktree removal awaiting confirmation (armed by
/// `App::arm_force_remove`). `reason` says why a plain remove cannot delete
/// the worktree, usually git's message about modified or untracked files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRemove {
    pub worktree: LinkedWorktree,
    pub reason: String,
}

/// One row of the drilled list: a session, or a sessionless linked worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrillItem<'a> {
    Session(&'a SessionRow),
    Worktree(&'a LinkedWorktree),
}

/// Which list layout the TUI is showing. `App::new` starts in `Tiles`
/// (tile 0 selected); `Flat` is the original parity-contract list layout,
/// reachable at any time via `t`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Flat,
    /// Tiled view with focus on the project-tile grid.
    Tiles,
    /// Tiled view drilled into the selected tile's session list.
    Drilled,
}

/// Per-project roll-up computed locally from the rows (no tm involvement).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectTile {
    pub project: String,
    pub session_count: usize,
    /// Rows whose status is exactly "unmerged".
    pub unmerged_count: usize,
    /// Rows whose phase is exactly "working".
    pub active_count: usize,
    /// Rows whose phase is exactly "blocked".
    pub blocked_count: usize,
    /// Concatenation (row order, no separator) of every row attn value that
    /// isn't the "-" placeholder; "-" when no session has attention flags.
    pub attn: String,
    /// `ready` field printed by `@picker_tile_cmd` for this project, or "-"
    /// when the option is unset or the field is missing.
    pub ready: String,
    /// `spend` field printed by `@picker_tile_cmd` for this project, or "-"
    /// when the option is unset or the field is missing.
    pub spend: String,
    /// Number of git worktrees of the project (including ones with no
    /// session); `None` when unknown.
    pub worktrees: Option<usize>,
    /// Cached disk usage across all worktrees; `None` before the first
    /// measurement.
    pub disk: Option<crate::disk::DiskUsage>,
}

/// Side effect requested by a key event. `None` means "handled internally,
/// nothing further to do" (e.g. moved selection, edited filter).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Switch the tmux client to this session name and exit.
    Switch(String),
    /// Kill this session: the caller marks the row as closing (see
    /// `App::mark_closing`) and runs the kill in the background.
    Kill(String),
    /// Kill this session if it is safe: the caller marks the row as
    /// closing, runs the kill-safety check in the background, and reports
    /// the result through `App::finish_classify`.
    RequestKill(String),
    /// Open the pull request for this session's branch in the browser; the picker stays open.
    OpenPr(String),
    /// Jump to the root session of the CURRENT session, then exit.
    JumpRoot,
    /// Rebuild the session list from tmux.
    Refresh,
    /// Create a tmux session in this worktree directory and switch to it.
    Restore(PathBuf),
    /// Remove this worktree with `git worktree remove` (`--force` when `force`
    /// is set); the caller runs it in the background and reports back through
    /// `App::finish_remove`.
    RemoveWorktree {
        worktree: LinkedWorktree,
        force: bool,
    },
    /// Quit without switching.
    Quit,
    /// No externally visible effect; redraw only.
    None,
}

/// The full TUI state: all rows, the filter query, mode, and selection index
/// into the FILTERED view.
pub struct App {
    rows: Vec<SessionRow>,
    filter: String,
    mode: Mode,
    selected: usize,
    pending_kill: Option<PendingKill>,
    view: View,
    tile_selected: usize,
    drill_selected: usize,
    tile_info: std::collections::HashMap<String, TileFields>,
    disk_info: std::collections::HashMap<String, ProjectDisk>,
    /// Free-text usage string shown under the help line; see `model::read_usage`.
    usage: Option<String>,
    /// One-line transient message shown on the prompt line; cleared by the next key press.
    status_message: Option<String>,
    /// Project-name search typed in `Mode::TileSearch`.
    tile_search: String,
    /// Project selected when `/` started the search, restored by `Esc`.
    tile_search_origin: Option<String>,
    /// Sessions whose kill is running in the background. Their rows render
    /// struck through and grayed out, and `x` ignores them.
    closing: std::collections::HashSet<String>,
    /// Sessions `tm runs kill-safety` did not classify as safe, with the tier
    /// and reason it gave. The next `x` on one opens the kill prompt.
    kill_refused: std::collections::HashMap<String, (KillTier, String)>,
    /// Sessionless linked worktrees by project, shown after the session rows
    /// in the drilled list.
    worktrees: std::collections::HashMap<String, Vec<LinkedWorktree>>,
    /// Worktrees whose removal is running in the background or has finished
    /// since the last refresh. Their rows render struck through, and `x`
    /// ignores them.
    removing: std::collections::HashSet<PathBuf>,
    /// Worktrees git refused to remove because of modified or untracked
    /// files, with git's reason. `x` on one of them opens the force prompt.
    refused: std::collections::HashMap<PathBuf, String>,
    pending_remove: Option<PendingRemove>,
}

/// Case-insensitive, non-contiguous subsequence match: every char of
/// `needle` (lowercased) must appear in `haystack` (lowercased) in order,
/// though not necessarily adjacently. Empty needle always matches.
pub fn subsequence_match(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let hay_lower = haystack.to_lowercase();
    let needle_lower = needle.to_lowercase();
    let mut needle_chars = needle_lower.chars().peekable();
    for c in hay_lower.chars() {
        if let Some(&n) = needle_chars.peek() {
            if c == n {
                needle_chars.next();
            }
        } else {
            break;
        }
    }
    needle_chars.peek().is_none()
}

/// Concatenation of a row's visible cells used as the filter haystack.
fn row_haystack(row: &SessionRow) -> String {
    format!(
        "{}{}{}{}{}{}{}{}{}",
        row.display_name,
        row.attn,
        row.runner,
        row.phase,
        row.wt,
        row.project,
        row.branch,
        row.status,
        row.pr
    )
}

impl App {
    /// Builds a new `App`, launching into `View::Tiles` with tile 0
    /// selected. `t` toggles to `View::Flat` and back.
    pub fn new(rows: Vec<SessionRow>) -> Self {
        App {
            rows,
            filter: String::new(),
            mode: Mode::Normal,
            selected: 0,
            pending_kill: None,
            view: View::Tiles,
            tile_selected: 0,
            drill_selected: 0,
            tile_info: std::collections::HashMap::new(),
            disk_info: std::collections::HashMap::new(),
            usage: None,
            status_message: None,
            tile_search: String::new(),
            tile_search_origin: None,
            closing: std::collections::HashSet::new(),
            kill_refused: std::collections::HashMap::new(),
            worktrees: std::collections::HashMap::new(),
            removing: std::collections::HashSet::new(),
            refused: std::collections::HashMap::new(),
            pending_remove: None,
        }
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn filter(&self) -> &str {
        &self.filter
    }

    /// Project-name search typed in `Mode::TileSearch`; empty outside it.
    pub fn tile_search(&self) -> &str {
        &self.tile_search
    }

    pub fn rows(&self) -> &[SessionRow] {
        &self.rows
    }

    /// Fills in BRANCH and STATUS for the row named `result.name`. Results
    /// for sessions no longer in the list are dropped. Selection, mode,
    /// filter, and view are untouched.
    pub fn apply_status(&mut self, result: StatusResult) {
        model::apply_status(&mut self.rows, result);
    }

    /// Updates the `@picker_*` fields (ATTN, RUNNER, PHASE, PR, last active)
    /// on each row whose name appears in `entries`. BRANCH and STATUS keep
    /// their computed values. Selection, mode, filter, and view are untouched.
    pub fn apply_session_options(&mut self, entries: &[crate::tmux::SessionEntry]) {
        model::apply_session_options(&mut self.rows, entries);
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn pending_kill(&self) -> Option<&PendingKill> {
        self.pending_kill.as_ref()
    }

    pub fn pending_remove(&self) -> Option<&PendingRemove> {
        self.pending_remove.as_ref()
    }

    pub fn view(&self) -> View {
        self.view
    }

    pub fn tile_selected(&self) -> usize {
        self.tile_selected
    }

    pub fn drill_selected(&self) -> usize {
        self.drill_selected
    }

    /// Free-text usage string shown under the help line; see `model::read_usage`.
    pub fn usage(&self) -> Option<&str> {
        self.usage.as_deref()
    }

    /// Sets the usage string to be displayed under the help line.
    pub fn set_usage(&mut self, usage: Option<String>) {
        self.usage = usage;
    }

    /// Returns the current transient status message, if any.
    pub fn status_message(&self) -> Option<&str> {
        self.status_message.as_deref()
    }

    /// Sets a transient status message to be displayed on the prompt line;
    /// it is automatically cleared by the next key press.
    pub fn set_status_message(&mut self, msg: String) {
        self.status_message = Some(msg);
    }

    /// Tiles for the projects whose name matches `tile_search` (case-insensitive
    /// subsequence, see `subsequence_match`), in first-appearance order. An empty
    /// search returns every project. `tile_selected` and drill selection index
    /// into this list.
    pub fn tiles(&self) -> Vec<ProjectTile> {
        self.all_tiles()
            .into_iter()
            .filter(|t| subsequence_match(&t.project, &self.tile_search))
            .collect()
    }

    /// Groups ALL rows (not the filtered view) by project, in first-
    /// appearance order, with per-project roll-ups. `tiles` filters this list.
    fn all_tiles(&self) -> Vec<ProjectTile> {
        let mut tiles: Vec<ProjectTile> = Vec::new();
        let mut index: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        for row in &self.rows {
            let idx = *index.entry(row.project.as_str()).or_insert_with(|| {
                tiles.push(ProjectTile {
                    project: row.project.clone(),
                    session_count: 0,
                    unmerged_count: 0,
                    active_count: 0,
                    blocked_count: 0,
                    attn: String::new(),
                    ready: String::new(),
                    spend: String::new(),
                    worktrees: None,
                    disk: None,
                });
                tiles.len() - 1
            });
            let tile = &mut tiles[idx];
            tile.session_count += 1;
            if row.status == "unmerged" {
                tile.unmerged_count += 1;
            }
            if row.phase == "working" {
                tile.active_count += 1;
            }
            if row.phase == "blocked" {
                tile.blocked_count += 1;
            }
            if row.attn != "-" {
                tile.attn.push_str(&row.attn);
            }
        }
        for tile in &mut tiles {
            if tile.attn.is_empty() {
                tile.attn = "-".to_string();
            }
            let fields = self.tile_info.get(&tile.project);
            tile.ready = fields
                .and_then(|f| f.ready.clone())
                .unwrap_or_else(|| "-".to_string());
            tile.spend = fields
                .and_then(|f| f.spend.clone())
                .unwrap_or_else(|| "-".to_string());
            let disk = self.disk_info.get(&tile.project);
            tile.worktrees = disk.and_then(|d| d.worktrees);
            tile.disk = disk.and_then(|d| d.usage);
        }
        tiles
    }

    /// Rows (original order) belonging to the currently tile-selected
    /// project; empty if there are no tiles.
    pub fn drilled_rows(&self) -> Vec<&SessionRow> {
        match self.tiles().get(self.tile_selected) {
            Some(tile) => self
                .rows
                .iter()
                .filter(|r| r.project == tile.project)
                .collect(),
            None => Vec::new(),
        }
    }

    /// Sessionless worktrees of the drilled project, in the order given to
    /// `set_worktrees`; empty when there are none.
    pub fn drilled_worktrees(&self) -> &[LinkedWorktree] {
        match self.tiles().get(self.tile_selected) {
            Some(tile) => self
                .worktrees
                .get(&tile.project)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
            None => &[],
        }
    }

    /// The drilled list: the project's session rows, then its sessionless
    /// worktrees. `drill_selected` indexes this list.
    pub fn drilled_items(&self) -> Vec<DrillItem<'_>> {
        let sessions = self.drilled_rows().into_iter().map(DrillItem::Session);
        let worktrees = self.drilled_worktrees().iter().map(DrillItem::Worktree);
        sessions.chain(worktrees).collect()
    }

    /// Replaces the sessionless worktrees (project -> worktrees) and clamps
    /// the drill selection. Removal marks and refusals are kept only for
    /// worktrees that are still listed.
    pub fn set_worktrees(&mut self, info: std::collections::HashMap<String, Vec<LinkedWorktree>>) {
        self.worktrees = info;
        let worktrees = &self.worktrees;
        let listed = |path: &PathBuf| worktrees.values().flatten().any(|w| &w.path == path);
        self.removing.retain(|path| listed(path));
        self.refused.retain(|path, _| listed(path));
        self.clamp_drill_selection();
    }

    /// Marks a worktree as being removed after its background removal started.
    pub fn mark_removing(&mut self, path: PathBuf) {
        self.removing.insert(path);
    }

    /// True when the worktree's background removal has started; see `mark_removing`.
    pub fn is_removing(&self, path: &Path) -> bool {
        self.removing.contains(path)
    }

    /// Ends a background removal. When `removed` is false the mark is
    /// cleared so `x` works on the row again. When it is true the mark stays:
    /// the row keeps its strike-through and stays listed until the next
    /// refresh (`set_worktrees`), like a killed session row. Keeping the row
    /// stops the rows below it from shifting under the cursor while the user
    /// marks other rows.
    pub fn finish_remove(&mut self, path: &Path, removed: bool) {
        if !removed {
            self.removing.remove(path);
        }
    }

    /// Records that git refused a plain remove of `path` because the
    /// worktree has modified or untracked files. No prompt opens here: the
    /// refusal can arrive while the user is pressing other keys. The next `x`
    /// on that row opens the force prompt with git's `reason`.
    pub fn mark_refused(&mut self, path: PathBuf, reason: String) {
        self.refused.insert(path, reason);
    }

    /// Opens the force-delete popup for a worktree that has modified or
    /// untracked files: records the refusal (see `mark_refused`), sets the
    /// pending removal with `reason`, and switches to `Mode::ConfirmRemove`.
    /// The caller calls this in response to the user's own `x`, never when a
    /// background result arrives, so the popup cannot take a key the user
    /// meant for something else.
    pub fn arm_force_remove(&mut self, worktree: LinkedWorktree, reason: String) {
        self.refused.insert(worktree.path.clone(), reason.clone());
        self.pending_remove = Some(PendingRemove { worktree, reason });
        self.mode = Mode::ConfirmRemove;
    }

    /// Marks a session as closing: its row is drawn struck through and `x`
    /// on it does nothing. The TUI marks a row when the user presses `x`,
    /// before the kill-safety check finishes, and when a confirmed kill
    /// starts.
    pub fn mark_closing(&mut self, name: String) {
        self.closing.insert(name);
    }

    /// Clears a closing mark, so the row is drawn normally and `x` works on
    /// it again. Used when the background kill could not start.
    pub fn unmark_closing(&mut self, name: &str) {
        self.closing.remove(name);
    }

    /// Applies the kill-safety classification of a session whose row was
    /// marked closing when the user pressed `x`. Returns true for `Safe`: the
    /// row stays closing and the caller starts the kill. For any other tier
    /// the row is unmarked and the tier and reason are remembered, and false
    /// is returned. No prompt opens here, because the result arrives in the
    /// background while the user may be pressing other keys. The next `x` on
    /// that row opens the kill prompt.
    pub fn finish_classify(&mut self, name: &str, tier: KillTier, reason: String) -> bool {
        if tier == KillTier::Safe {
            return true;
        }
        self.closing.remove(name);
        self.kill_refused.insert(name.to_string(), (tier, reason));
        false
    }

    /// True when the session's row is marked closing; see `mark_closing`.
    pub fn is_closing(&self, name: &str) -> bool {
        self.closing.contains(name)
    }

    /// Arms tiered kill confirmation: records the pending kill and switches
    /// to `Mode::ConfirmKill`.
    pub fn arm_confirm_kill(&mut self, name: String, tier: KillTier, reason: String) {
        self.pending_kill = Some(PendingKill { name, tier, reason });
        self.mode = Mode::ConfirmKill;
    }

    /// Rows matching the current filter, in original order.
    pub fn filtered_rows(&self) -> Vec<&SessionRow> {
        self.rows
            .iter()
            .filter(|r| subsequence_match(&row_haystack(r), &self.filter))
            .collect()
    }

    /// Replaces the row list (e.g. after a refresh) and clamps selection,
    /// tile selection, and drill selection, falling back out of `Drilled`
    /// if the drilled project's rows have vanished. Closing marks are kept
    /// only for sessions that are still listed.
    pub fn set_rows(&mut self, rows: Vec<SessionRow>) {
        let drilled_project = if self.view == View::Drilled {
            self.tiles()
                .get(self.tile_selected)
                .map(|t| t.project.clone())
        } else {
            None
        };
        self.rows = rows;
        let rows = &self.rows;
        self.closing
            .retain(|name| rows.iter().any(|r| &r.name == name));
        self.kill_refused
            .retain(|name, _| rows.iter().any(|r| &r.name == name));
        self.clamp_selection();
        self.clamp_tile_selection();
        self.clamp_drill_selection();
        if let Some(project) = drilled_project {
            if !self.rows.iter().any(|r| r.project == project) {
                self.view = View::Tiles;
            }
        }
    }

    /// Sets the tile info (project -> fields) used to fill ProjectTile's
    /// `ready` and `spend`.
    pub fn set_tile_info(&mut self, info: std::collections::HashMap<String, TileFields>) {
        self.tile_info = info;
    }

    /// Sets the disk info (project -> worktree count and cached usage) used
    /// to fill ProjectTile's `worktrees` and `disk`.
    pub fn set_disk_info(&mut self, info: std::collections::HashMap<String, ProjectDisk>) {
        self.disk_info = info;
    }

    fn clamp_selection(&mut self) {
        let len = self.filtered_rows().len();
        if len == 0 {
            self.selected = 0;
        } else if self.selected >= len {
            self.selected = len - 1;
        }
    }

    fn clamp_tile_selection(&mut self) {
        let len = self.tiles().len();
        if len == 0 {
            self.tile_selected = 0;
        } else if self.tile_selected >= len {
            self.tile_selected = len - 1;
        }
    }

    fn clamp_drill_selection(&mut self) {
        let len = self.drilled_items().len();
        if len == 0 {
            self.drill_selected = 0;
        } else if self.drill_selected >= len {
            self.drill_selected = len - 1;
        }
    }

    fn move_tile_selection(&mut self, delta: isize) {
        let len = self.tiles().len();
        if len == 0 {
            self.tile_selected = 0;
            return;
        }
        let cur = self.tile_selected as isize;
        let next = (cur + delta).clamp(0, len as isize - 1);
        self.tile_selected = next as usize;
        self.drill_selected = 0;
    }

    fn move_drill_selection(&mut self, delta: isize) {
        let len = self.drilled_items().len();
        if len == 0 {
            self.drill_selected = 0;
            return;
        }
        let cur = self.drill_selected as isize;
        let next = (cur + delta).clamp(0, len as isize - 1);
        self.drill_selected = next as usize;
    }

    fn drilled_selected_name(&self) -> Option<String> {
        match self.drilled_items().get(self.drill_selected) {
            Some(DrillItem::Session(r)) => Some(r.name.clone()),
            _ => None,
        }
    }

    fn drilled_selected_worktree(&self) -> Option<LinkedWorktree> {
        match self.drilled_items().get(self.drill_selected) {
            Some(DrillItem::Worktree(w)) => Some((*w).clone()),
            _ => None,
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let len = self.filtered_rows().len();
        if len == 0 {
            self.selected = 0;
            return;
        }
        let cur = self.selected as isize;
        let next = (cur + delta).clamp(0, len as isize - 1);
        self.selected = next as usize;
    }

    fn selected_name(&self) -> Option<String> {
        self.filtered_rows()
            .get(self.selected)
            .map(|r| r.name.clone())
    }

    /// Selects filtered-row N (1-based); no-op if N exceeds visible rows.
    fn jump_to(&mut self, n: usize) {
        let len = self.filtered_rows().len();
        if n >= 1 && n <= len {
            self.selected = n - 1;
        }
    }

    fn push_filter_char(&mut self, c: char) {
        self.filter.push(c);
        self.clamp_selection();
    }

    fn pop_filter_char(&mut self) {
        self.filter.pop();
        self.clamp_selection();
    }

    /// Handles one key event (already decoded to a portable `Key`) and
    /// returns the effect the caller should perform, if any.
    pub fn handle_key(&mut self, key: Key) -> Effect {
        self.status_message = None;
        match self.mode {
            Mode::Normal => self.handle_normal_key(key),
            Mode::Insert => self.handle_insert_key(key),
            Mode::ConfirmKill => self.handle_confirm_kill_key(key),
            Mode::TileSearch => self.handle_tile_search_key(key),
            Mode::ConfirmRemove => self.handle_confirm_remove_key(key),
        }
    }

    fn handle_normal_key(&mut self, key: Key) -> Effect {
        match self.view {
            View::Flat => self.handle_normal_flat_key(key),
            View::Tiles => self.handle_tiles_key(key),
            View::Drilled => self.handle_drilled_key(key),
        }
    }

    fn handle_normal_flat_key(&mut self, key: Key) -> Effect {
        match key {
            Key::Char('t') => {
                self.view = View::Tiles;
                self.clamp_tile_selection();
                Effect::None
            }
            Key::Char('j') | Key::Down => {
                self.move_selection(1);
                Effect::None
            }
            Key::Char('k') | Key::Up => {
                self.move_selection(-1);
                Effect::None
            }
            Key::Enter => match self.selected_name() {
                Some(name) => Effect::Switch(name),
                None => Effect::None,
            },
            Key::Char('x') => self.request_kill(self.selected_name()),
            Key::Char('o') => match self.selected_name() {
                Some(name) => Effect::OpenPr(name),
                None => Effect::None,
            },
            Key::Char('g') => Effect::JumpRoot,
            Key::Char('r') => Effect::Refresh,
            Key::Char(c) if c.is_ascii_digit() && c != '0' => {
                let n = c.to_digit(10).unwrap() as usize;
                self.jump_to(n);
                match self.selected_name() {
                    Some(name) if self.filtered_rows().len() >= n => Effect::Switch(name),
                    _ => Effect::None,
                }
            }
            Key::Char('i') => {
                self.mode = Mode::Insert;
                Effect::None
            }
            Key::Char('q') | Key::Esc => Effect::Quit,
            _ => Effect::None,
        }
    }

    fn handle_tiles_key(&mut self, key: Key) -> Effect {
        match key {
            Key::Char('t') => {
                self.view = View::Flat;
                Effect::None
            }
            Key::Char('h') | Key::Left => {
                self.move_tile_selection(-1);
                Effect::None
            }
            Key::Char('l') | Key::Right => {
                self.move_tile_selection(1);
                Effect::None
            }
            Key::Enter | Key::Char('j') | Key::Down => {
                if !self.drilled_rows().is_empty() {
                    self.view = View::Drilled;
                    self.drill_selected = 0;
                }
                Effect::None
            }
            Key::Char('/') => {
                self.start_tile_search();
                Effect::None
            }
            Key::Char('q') | Key::Esc => Effect::Quit,
            Key::Char('g') => Effect::JumpRoot,
            Key::Char('r') => Effect::Refresh,
            _ => Effect::None,
        }
    }

    /// Enters `Mode::TileSearch` with an empty search and remembers the
    /// selected project so `Esc` can select it again.
    fn start_tile_search(&mut self) {
        self.tile_search_origin = self
            .tiles()
            .get(self.tile_selected)
            .map(|t| t.project.clone());
        self.tile_search.clear();
        self.mode = Mode::TileSearch;
    }

    /// Keys in `Mode::TileSearch`. Printable keys edit the search and reset
    /// the selection to the first match. `Enter` opens the selected match,
    /// and `Esc` cancels and restores the project selected before `/`.
    fn handle_tile_search_key(&mut self, key: Key) -> Effect {
        match key {
            Key::Char(c) => {
                self.tile_search.push(c);
                self.tile_selected = 0;
                Effect::None
            }
            Key::Backspace => {
                self.tile_search.pop();
                self.tile_selected = 0;
                Effect::None
            }
            Key::Left => {
                self.move_tile_selection(-1);
                Effect::None
            }
            Key::Right => {
                self.move_tile_selection(1);
                Effect::None
            }
            Key::Enter => {
                let Some(project) = self
                    .tiles()
                    .get(self.tile_selected)
                    .map(|t| t.project.clone())
                else {
                    return Effect::None;
                };
                self.tile_search.clear();
                self.tile_search_origin = None;
                self.tile_selected = self
                    .all_tiles()
                    .iter()
                    .position(|t| t.project == project)
                    .unwrap_or(0);
                self.mode = Mode::Normal;
                if !self.drilled_rows().is_empty() {
                    self.view = View::Drilled;
                    self.drill_selected = 0;
                }
                Effect::None
            }
            Key::Esc => {
                self.tile_search.clear();
                self.mode = Mode::Normal;
                let origin = self.tile_search_origin.take();
                let restored = origin
                    .and_then(|project| self.all_tiles().iter().position(|t| t.project == project));
                match restored {
                    Some(index) => self.tile_selected = index,
                    None => self.clamp_tile_selection(),
                }
                Effect::None
            }
            Key::Up | Key::Down => Effect::None,
        }
    }

    fn handle_drilled_key(&mut self, key: Key) -> Effect {
        match key {
            Key::Char('j') | Key::Down => {
                self.move_drill_selection(1);
                Effect::None
            }
            Key::Char('k') | Key::Up => {
                self.move_drill_selection(-1);
                Effect::None
            }
            Key::Enter => match self.drilled_items().get(self.drill_selected) {
                Some(DrillItem::Session(r)) => Effect::Switch(r.name.clone()),
                // tmux starts a session even when its start directory does not
                // exist, and the pane falls back to $HOME. Restoring a missing
                // worktree would create a session named after it whose path
                // hides the `[missing]` row, so refuse here instead.
                Some(DrillItem::Worktree(w)) if w.missing => {
                    self.set_status_message("restore: worktree directory is gone".to_string());
                    Effect::None
                }
                Some(DrillItem::Worktree(w)) => Effect::Restore(w.path.clone()),
                None => Effect::None,
            },
            Key::Char('x') => match self.drilled_selected_worktree() {
                Some(w) => self.request_remove(w),
                None => self.request_kill(self.drilled_selected_name()),
            },
            Key::Char('o') => match self.drilled_selected_name() {
                Some(name) => Effect::OpenPr(name),
                None => Effect::None,
            },
            Key::Char('h') | Key::Left | Key::Esc => {
                self.view = View::Tiles;
                Effect::None
            }
            Key::Char('t') => {
                self.view = View::Flat;
                Effect::None
            }
            Key::Char('q') => Effect::Quit,
            Key::Char('g') => Effect::JumpRoot,
            Key::Char('r') => Effect::Refresh,
            _ => Effect::None,
        }
    }

    /// `x` on a worktree row asks the caller to remove it without `--force`
    /// and without a prompt. When git already refused a plain remove (see
    /// `mark_refused`), `x` opens the force popup instead. A worktree that is
    /// being removed, or was removed since the last refresh, does nothing.
    fn request_remove(&mut self, worktree: LinkedWorktree) -> Effect {
        if self.is_removing(&worktree.path) {
            return Effect::None;
        }
        match self.refused.get(&worktree.path).cloned() {
            Some(reason) => {
                self.arm_force_remove(worktree, reason);
                Effect::None
            }
            None => Effect::RemoveWorktree {
                worktree,
                force: false,
            },
        }
    }

    /// `x` on a selected row asks the caller to classify and kill it. When
    /// an earlier classification found the session not safe (see
    /// `finish_classify`), `x` opens the kill prompt with that tier and
    /// reason instead. A row that is already closing, or no selection at
    /// all, does nothing.
    fn request_kill(&mut self, name: Option<String>) -> Effect {
        let Some(name) = name.filter(|n| !self.is_closing(n)) else {
            return Effect::None;
        };
        match self.kill_refused.get(&name).cloned() {
            Some((tier, reason)) => {
                self.arm_confirm_kill(name, tier, reason);
                Effect::None
            }
            None => Effect::RequestKill(name),
        }
    }

    fn handle_insert_key(&mut self, key: Key) -> Effect {
        match key {
            Key::Char(c) => {
                self.push_filter_char(c);
                Effect::None
            }
            Key::Backspace => {
                self.pop_filter_char();
                Effect::None
            }
            Key::Down => {
                self.move_selection(1);
                Effect::None
            }
            Key::Up => {
                self.move_selection(-1);
                Effect::None
            }
            Key::Enter => match self.selected_name() {
                Some(name) => Effect::Switch(name),
                None => Effect::None,
            },
            Key::Esc => {
                self.mode = Mode::Normal;
                Effect::None
            }
            Key::Left | Key::Right => Effect::None,
        }
    }

    /// `y`/`Y` confirms the pending kill; any other key cancels. Either way
    /// the pending kill is cleared and mode returns to `Normal`.
    fn handle_confirm_kill_key(&mut self, key: Key) -> Effect {
        let pending = self.pending_kill.take();
        self.mode = Mode::Normal;
        match key {
            Key::Char('y') | Key::Char('Y') => match pending {
                Some(p) => Effect::Kill(p.name),
                None => Effect::None,
            },
            _ => Effect::None,
        }
    }

    /// Keys in the force-delete popup. `y`/`Y` confirms a forced removal,
    /// and `n`/`N`/`c`/`C`/esc cancel. Every other key is ignored, so the `x`
    /// and `j` the user taps to delete rows cannot force a delete by
    /// accident. Confirming or cancelling clears the pending removal and
    /// returns to `Normal`; the refusal stays recorded, so the next `x`
    /// reopens the popup.
    fn handle_confirm_remove_key(&mut self, key: Key) -> Effect {
        match key {
            Key::Char('y') | Key::Char('Y') => {
                self.mode = Mode::Normal;
                match self.pending_remove.take() {
                    Some(p) => Effect::RemoveWorktree {
                        worktree: p.worktree,
                        force: true,
                    },
                    None => Effect::None,
                }
            }
            Key::Char('n') | Key::Char('N') | Key::Char('c') | Key::Char('C') | Key::Esc => {
                self.mode = Mode::Normal;
                self.pending_remove = None;
                Effect::None
            }
            _ => Effect::None,
        }
    }
}

/// A portable, terminal-library-agnostic key event. `ui.rs` translates
/// crossterm events into these so the state machine stays unit-testable
/// without a terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Esc,
    Backspace,
    Up,
    Down,
    Left,
    Right,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::PENDING;

    fn row(name: &str) -> SessionRow {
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
            branch: "-".to_string(),
            status: "-".to_string(),
            pr: String::new(),
            last_active: None,
        }
    }

    fn rows(names: &[&str]) -> Vec<SessionRow> {
        names.iter().map(|n| row(n)).collect()
    }

    /// Starts an `App` and toggles it into `View::Flat` via `t`, the way a
    /// real session would after launching into `View::Tiles`. Use this for
    /// tests that exercise flat-view-only key handling.
    fn flat_app(rows: Vec<SessionRow>) -> App {
        let mut app = App::new(rows);
        app.handle_key(Key::Char('t'));
        assert_eq!(app.view(), View::Flat);
        app
    }

    fn row_with(name: &str, project: &str, status: &str, attn: &str) -> SessionRow {
        SessionRow {
            name: name.to_string(),
            idx: 1,
            marker: '-',
            display_name: name.to_string(),
            attn: attn.to_string(),
            runner: "-".to_string(),
            phase: "-".to_string(),
            wt: "-".to_string(),
            project: project.to_string(),
            branch: "-".to_string(),
            status: status.to_string(),
            pr: String::new(),
            last_active: None,
        }
    }

    // --- subsequence filter ---

    #[test]
    fn subsequence_matches_case_insensitively_and_non_contiguously() {
        assert!(subsequence_match("Alpha-Beta", "abt"));
        assert!(subsequence_match("Alpha-Beta", "ALPHABETA"));
        assert!(!subsequence_match("Alpha-Beta", "z"));
    }

    #[test]
    fn subsequence_empty_needle_always_matches() {
        assert!(subsequence_match("anything", ""));
        assert!(subsequence_match("", ""));
    }

    #[test]
    fn filtered_rows_use_subsequence_match_on_row_text() {
        let mut app = App::new(rows(&["alpha", "beta", "gamma"]));
        app.filter = "al".to_string();
        let names: Vec<&str> = app
            .filtered_rows()
            .into_iter()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(names, vec!["alpha"]);
    }

    #[test]
    fn filter_matches_runner_token() {
        let mut row1 = row_with("aa", "bb", "-", "-");
        row1.runner = "opencode".to_string();
        let row2 = row_with("cc", "dd", "-", "-");

        let mut app = App::new(vec![row1, row2]);
        app.filter = "opencode".to_string();
        let filtered = app.filtered_rows();
        let names: Vec<&str> = filtered.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["aa"]);
    }

    // --- mode transitions ---

    #[test]
    fn i_enters_insert_mode() {
        let mut app = flat_app(rows(&["alpha"]));
        assert_eq!(app.mode(), Mode::Normal);
        app.handle_key(Key::Char('i'));
        assert_eq!(app.mode(), Mode::Insert);
    }

    #[test]
    fn esc_in_insert_returns_to_normal_keeping_filter() {
        let mut app = flat_app(rows(&["alpha", "beta"]));
        app.handle_key(Key::Char('i'));
        app.handle_key(Key::Char('a'));
        app.handle_key(Key::Char('l'));
        assert_eq!(app.filter(), "al");
        app.handle_key(Key::Esc);
        assert_eq!(app.mode(), Mode::Normal);
        assert_eq!(app.filter(), "al");
    }

    #[test]
    fn q_quits_only_in_normal_mode() {
        let mut app = flat_app(rows(&["alpha"]));
        let effect = app.handle_key(Key::Char('q'));
        assert_eq!(effect, Effect::Quit);

        let mut app2 = flat_app(rows(&["alpha"]));
        app2.handle_key(Key::Char('i'));
        let effect2 = app2.handle_key(Key::Char('q'));
        assert_eq!(effect2, Effect::None);
        assert_eq!(app2.filter(), "q");
    }

    // --- selection clamping ---

    #[test]
    fn selection_clamps_after_filter_shrinks_visible_rows() {
        let mut app = App::new(rows(&["alpha", "beta", "gamma"]));
        app.move_selection(2);
        assert_eq!(app.selected(), 2);
        app.filter = "beta".to_string();
        app.clamp_selection();
        assert_eq!(app.selected(), 0);
    }

    #[test]
    fn selection_clamps_after_row_removal() {
        let mut app = App::new(rows(&["alpha", "beta", "gamma"]));
        app.move_selection(2);
        assert_eq!(app.selected(), 2);
        app.set_rows(rows(&["alpha", "beta"]));
        assert_eq!(app.selected(), 1);
    }

    // --- digit jump ---

    #[test]
    fn digit_jump_resolves_nth_filtered_row() {
        // "ap" is a subsequence of "apple" and "grape" but not "banana".
        let mut app = flat_app(rows(&["apple", "banana", "grape"]));
        app.filter = "ap".to_string();
        let filtered_names: Vec<&str> = app
            .filtered_rows()
            .into_iter()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(filtered_names, vec!["apple", "grape"]);

        let effect = app.handle_key(Key::Char('2'));
        assert_eq!(effect, Effect::Switch("grape".to_string()));
    }

    #[test]
    fn digit_jump_is_noop_when_n_exceeds_match_count() {
        let mut app = flat_app(rows(&["alpha"]));
        let effect = app.handle_key(Key::Char('9'));
        assert_eq!(effect, Effect::None);
        assert_eq!(app.selected(), 0);
    }

    // --- x in insert mode ---

    #[test]
    fn x_in_insert_mode_edits_filter_instead_of_killing() {
        let mut app = flat_app(rows(&["alpha", "xray"]));
        app.handle_key(Key::Char('i'));
        let effect = app.handle_key(Key::Char('x'));
        assert_eq!(effect, Effect::None);
        assert_eq!(app.filter(), "x");
    }

    // --- effects mapping in normal mode ---

    #[test]
    fn enter_in_normal_switches_to_selected() {
        let mut app = flat_app(rows(&["alpha", "beta"]));
        app.move_selection(1);
        let effect = app.handle_key(Key::Enter);
        assert_eq!(effect, Effect::Switch("beta".to_string()));
    }

    #[test]
    fn x_in_normal_requests_kill_of_selected() {
        let mut app = flat_app(rows(&["alpha", "beta"]));
        let effect = app.handle_key(Key::Char('x'));
        assert_eq!(effect, Effect::RequestKill("alpha".to_string()));
    }

    #[test]
    fn x_with_no_selection_is_noop() {
        let mut app = flat_app(rows(&[]));
        let effect = app.handle_key(Key::Char('x'));
        assert_eq!(effect, Effect::None);
    }

    // --- tiered kill confirmation ---

    #[test]
    fn confirm_kill_y_kills_and_returns_to_normal() {
        let mut app = App::new(rows(&["alpha"]));
        app.arm_confirm_kill("alpha".to_string(), KillTier::LiveRun, "reason".to_string());
        assert_eq!(app.mode(), Mode::ConfirmKill);

        let effect = app.handle_key(Key::Char('y'));
        assert_eq!(effect, Effect::Kill("alpha".to_string()));
        assert_eq!(app.mode(), Mode::Normal);
        assert!(app.pending_kill().is_none());
    }

    #[test]
    fn confirm_kill_uppercase_y_kills() {
        let mut app = App::new(rows(&["alpha"]));
        app.arm_confirm_kill("alpha".to_string(), KillTier::RootSession, String::new());

        let effect = app.handle_key(Key::Char('Y'));
        assert_eq!(effect, Effect::Kill("alpha".to_string()));
        assert_eq!(app.mode(), Mode::Normal);
    }

    #[test]
    fn confirm_kill_cancels_on_n_esc_q_or_digit() {
        for key in [Key::Char('n'), Key::Esc, Key::Char('q'), Key::Char('1')] {
            let mut app = App::new(rows(&["alpha"]));
            app.arm_confirm_kill("alpha".to_string(), KillTier::Unknown, "why".to_string());

            let effect = app.handle_key(key);
            assert_eq!(
                effect,
                Effect::None,
                "key {key:?} should cancel with no effect"
            );
            assert_eq!(
                app.mode(),
                Mode::Normal,
                "key {key:?} should return to Normal"
            );
            assert!(
                app.pending_kill().is_none(),
                "key {key:?} should clear pending kill"
            );
        }
    }

    #[test]
    fn g_in_normal_requests_jump_root() {
        let mut app = App::new(rows(&["alpha"]));
        let effect = app.handle_key(Key::Char('g'));
        assert_eq!(effect, Effect::JumpRoot);
    }

    #[test]
    fn esc_in_normal_quits() {
        let mut app = App::new(rows(&["alpha"]));
        let effect = app.handle_key(Key::Esc);
        assert_eq!(effect, Effect::Quit);
    }

    #[test]
    fn movement_keys_clamp_at_bounds() {
        let mut app = flat_app(rows(&["alpha", "beta"]));
        app.handle_key(Key::Char('k'));
        assert_eq!(app.selected(), 0);
        app.handle_key(Key::Char('j'));
        app.handle_key(Key::Char('j'));
        app.handle_key(Key::Char('j'));
        assert_eq!(app.selected(), 1);
    }

    // --- tiled view ---

    #[test]
    fn tiles_group_by_project_in_first_appearance_order_with_rollups() {
        let app = App::new(vec![
            row_with("a1", "proj-a", "unmerged", "-"),
            row_with("b1", "proj-b", "merged", "-"),
            row_with("a2", "proj-a", "merged", "!"),
        ]);
        let tiles = app.tiles();
        assert_eq!(tiles.len(), 2);
        assert_eq!(tiles[0].project, "proj-a");
        assert_eq!(tiles[0].session_count, 2);
        assert_eq!(tiles[0].unmerged_count, 1);
        assert_eq!(tiles[0].attn, "!");
        assert_eq!(tiles[1].project, "proj-b");
        assert_eq!(tiles[1].session_count, 1);
        assert_eq!(tiles[1].unmerged_count, 0);
        assert_eq!(tiles[1].attn, "-");
    }

    #[test]
    fn new_app_starts_in_tiles_with_first_tile_selected() {
        let app = App::new(rows(&["alpha"]));
        assert_eq!(app.view(), View::Tiles);
        assert_eq!(app.tile_selected(), 0);
    }

    #[test]
    fn tiles_count_working_phase_sessions_as_active() {
        let mut a1 = row_with("a1", "proj-a", "-", "-");
        a1.phase = "working".to_string();
        let mut a2 = row_with("a2", "proj-a", "-", "-");
        a2.phase = "working".to_string();
        let mut a3 = row_with("a3", "proj-a", "-", "-");
        a3.phase = "started".to_string();
        let mut a4 = row_with("a4", "proj-a", "-", "-");
        a4.phase = "review".to_string();
        let a5 = row_with("a5", "proj-a", "-", "-");
        let b1 = row_with("b1", "proj-b", "-", "-");

        let app = App::new(vec![a1, a2, a3, a4, a5, b1]);
        let tiles = app.tiles();
        assert_eq!(tiles[0].project, "proj-a");
        assert_eq!(tiles[0].active_count, 2);
        assert_eq!(tiles[1].project, "proj-b");
        assert_eq!(tiles[1].active_count, 0);
    }

    #[test]
    fn tiles_count_blocked_phase_sessions() {
        let mut a1 = row_with("a1", "proj-a", "-", "-");
        a1.phase = "blocked".to_string();
        let mut a2 = row_with("a2", "proj-a", "-", "-");
        a2.phase = "working".to_string();
        let mut a3 = row_with("a3", "proj-a", "-", "-");
        a3.phase = "-".to_string();
        let b1 = row_with("b1", "proj-b", "-", "-");

        let app = App::new(vec![a1, a2, a3, b1]);
        let tiles = app.tiles();
        assert_eq!(tiles[0].project, "proj-a");
        assert_eq!(tiles[0].blocked_count, 1);
        assert_eq!(
            tiles[0].active_count, 1,
            "blocked row should NOT count as active"
        );
        assert_eq!(tiles[1].project, "proj-b");
        assert_eq!(tiles[1].blocked_count, 0);
    }

    #[test]
    fn t_from_launch_toggles_tiles_and_flat() {
        let mut app = App::new(rows(&["alpha"]));
        assert_eq!(app.view(), View::Tiles);
        let effect = app.handle_key(Key::Char('t'));
        assert_eq!(effect, Effect::None);
        assert_eq!(app.view(), View::Flat);
        let effect2 = app.handle_key(Key::Char('t'));
        assert_eq!(effect2, Effect::None);
        assert_eq!(app.view(), View::Tiles);
    }

    #[test]
    fn t_in_insert_mode_edits_filter_not_view() {
        let mut app = flat_app(rows(&["alpha"]));
        app.handle_key(Key::Char('i'));
        let effect = app.handle_key(Key::Char('t'));
        assert_eq!(effect, Effect::None);
        assert_eq!(app.filter(), "t");
        assert_eq!(app.view(), View::Flat);
    }

    #[test]
    fn h_l_move_tile_selection_and_clamp() {
        let mut app = App::new(vec![
            row_with("a1", "proj-a", "merged", "-"),
            row_with("b1", "proj-b", "merged", "-"),
        ]);
        assert_eq!(app.tile_selected(), 0);

        app.handle_key(Key::Char('h'));
        assert_eq!(app.tile_selected(), 0, "clamped at 0");

        app.drill_selected = 3;
        app.handle_key(Key::Char('l'));
        assert_eq!(app.tile_selected(), 1);
        assert_eq!(
            app.drill_selected(),
            0,
            "changing tile resets drill_selected"
        );

        app.handle_key(Key::Right);
        assert_eq!(app.tile_selected(), 1, "clamped at last tile");
    }

    #[test]
    fn enter_on_tile_drills_into_project_sessions() {
        let mut app = App::new(vec![
            row_with("a1", "proj-a", "merged", "-"),
            row_with("b1", "proj-b", "merged", "-"),
            row_with("a2", "proj-a", "merged", "-"),
        ]);
        let effect = app.handle_key(Key::Enter);
        assert_eq!(effect, Effect::None);
        assert_eq!(app.view(), View::Drilled);
        let names: Vec<&str> = app
            .drilled_rows()
            .into_iter()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(names, vec!["a1", "a2"]);
    }

    #[test]
    fn drilled_j_k_move_and_enter_switches_to_selected_session() {
        let mut a1 = row_with("a1-name", "proj-a", "merged", "-");
        a1.display_name = "A1 Display".to_string();
        let mut a2 = row_with("a2-name", "proj-a", "merged", "-");
        a2.display_name = "A2 Display".to_string();
        let mut app = App::new(vec![a1, a2]);
        app.handle_key(Key::Enter);
        assert_eq!(app.view(), View::Drilled);
        assert_eq!(app.drill_selected(), 0);

        app.handle_key(Key::Char('j'));
        assert_eq!(app.drill_selected(), 1);
        app.handle_key(Key::Char('j'));
        assert_eq!(app.drill_selected(), 1, "clamp at last");

        app.handle_key(Key::Char('k'));
        assert_eq!(app.drill_selected(), 0);

        app.handle_key(Key::Char('j'));
        let effect = app.handle_key(Key::Enter);
        assert_eq!(effect, Effect::Switch("a2-name".to_string()));
    }

    #[test]
    fn drilled_x_requests_kill_of_selected_session() {
        let mut app = App::new(vec![
            row_with("a1", "proj-a", "merged", "-"),
            row_with("a2", "proj-a", "merged", "-"),
        ]);
        app.handle_key(Key::Enter);
        app.handle_key(Key::Char('j'));
        let effect = app.handle_key(Key::Char('x'));
        assert_eq!(effect, Effect::RequestKill("a2".to_string()));
    }

    #[test]
    fn drilled_h_or_esc_returns_to_tiles_without_quitting() {
        for key in [Key::Char('h'), Key::Esc, Key::Left] {
            let mut app = App::new(vec![row_with("a1", "proj-a", "merged", "-")]);
            app.handle_key(Key::Enter);
            assert_eq!(app.view(), View::Drilled);
            let effect = app.handle_key(key);
            assert_eq!(effect, Effect::None);
            assert_eq!(
                app.view(),
                View::Tiles,
                "key {key:?} should return to Tiles"
            );
        }
    }

    #[test]
    fn esc_in_tiles_quits() {
        let mut app = App::new(rows(&["alpha"]));
        let effect = app.handle_key(Key::Esc);
        assert_eq!(effect, Effect::Quit);
    }

    #[test]
    fn q_in_drilled_quits() {
        let mut app = App::new(vec![row_with("a1", "proj-a", "merged", "-")]);
        app.handle_key(Key::Enter);
        let effect = app.handle_key(Key::Char('q'));
        assert_eq!(effect, Effect::Quit);
    }

    #[test]
    fn set_rows_falls_back_to_tiles_when_drilled_project_vanishes() {
        let mut app = App::new(vec![
            row_with("a1", "proj-a", "merged", "-"),
            row_with("b1", "proj-b", "merged", "-"),
        ]);
        app.handle_key(Key::Enter);
        assert_eq!(app.view(), View::Drilled);

        app.set_rows(vec![row_with("b1", "proj-b", "merged", "-")]);
        assert_eq!(app.view(), View::Tiles);
        assert_eq!(app.tile_selected(), 0);
    }

    #[test]
    fn confirm_kill_flow_preserves_tiled_view() {
        let mut app = App::new(vec![row_with("a1", "proj-a", "merged", "-")]);
        app.handle_key(Key::Enter);
        assert_eq!(app.view(), View::Drilled);

        app.arm_confirm_kill("a1".to_string(), KillTier::LiveRun, "reason".to_string());
        assert_eq!(app.mode(), Mode::ConfirmKill);
        let effect = app.handle_key(Key::Char('y'));
        assert_eq!(effect, Effect::Kill("a1".to_string()));
        assert_eq!(app.mode(), Mode::Normal);
        assert_eq!(app.view(), View::Drilled);

        app.arm_confirm_kill("a1".to_string(), KillTier::LiveRun, "reason".to_string());
        let effect2 = app.handle_key(Key::Char('n'));
        assert_eq!(effect2, Effect::None);
        assert_eq!(app.mode(), Mode::Normal);
        assert_eq!(app.view(), View::Drilled);
    }

    #[test]
    fn digits_and_i_are_noops_in_tiled_views() {
        let mut app = App::new(vec![
            row_with("a1", "proj-a", "merged", "-"),
            row_with("b1", "proj-b", "merged", "-"),
        ]);
        for key in [Key::Char('1'), Key::Char('i')] {
            let effect = app.handle_key(key);
            assert_eq!(effect, Effect::None);
            assert_eq!(app.mode(), Mode::Normal);
            assert_eq!(app.view(), View::Tiles);
            assert_eq!(app.tile_selected(), 0);
        }

        app.handle_key(Key::Enter);
        assert_eq!(app.view(), View::Drilled);
        for key in [Key::Char('1'), Key::Char('i')] {
            let effect = app.handle_key(key);
            assert_eq!(effect, Effect::None);
            assert_eq!(app.mode(), Mode::Normal);
            assert_eq!(app.view(), View::Drilled);
            assert_eq!(app.drill_selected(), 0);
        }
    }

    #[test]
    fn tiles_default_ready_to_dash_with_no_tile_info() {
        let app = App::new(vec![
            row_with("a1", "proj-a", "merged", "-"),
            row_with("b1", "proj-b", "merged", "-"),
        ]);
        let tiles = app.tiles();
        assert_eq!(tiles[0].ready, "-");
        assert_eq!(tiles[1].ready, "-");
        assert_eq!(tiles[0].spend, "-");
        assert_eq!(tiles[1].spend, "-");
    }

    #[test]
    fn set_tile_info_fills_ready_values() {
        let mut app = App::new(vec![
            row_with("a1", "proj-a", "merged", "-"),
            row_with("b1", "proj-b", "merged", "-"),
        ]);
        let mut info = std::collections::HashMap::new();
        info.insert(
            "proj-a".to_string(),
            TileFields {
                ready: Some("3".to_string()),
                spend: Some("$4.20/24h".to_string()),
            },
        );
        app.set_tile_info(info);

        let tiles = app.tiles();
        assert_eq!(tiles[0].project, "proj-a");
        assert_eq!(tiles[0].ready, "3");
        assert_eq!(tiles[0].spend, "$4.20/24h");
        assert_eq!(tiles[1].project, "proj-b");
        assert_eq!(tiles[1].ready, "-");
        assert_eq!(tiles[1].spend, "-");
    }

    #[test]
    fn set_disk_info_fills_tile_disk_fields() {
        let mut app = App::new(vec![
            row_with("a1", "proj-a", "merged", "-"),
            row_with("b1", "proj-b", "merged", "-"),
        ]);
        let usage = crate::disk::DiskUsage {
            kib: 1536,
            measured_at: 100,
        };
        let mut info = std::collections::HashMap::new();
        info.insert(
            "proj-a".to_string(),
            ProjectDisk {
                worktrees: Some(3),
                usage: Some(usage),
            },
        );
        app.set_disk_info(info);

        let tiles = app.tiles();
        assert_eq!(tiles[0].worktrees, Some(3));
        assert_eq!(tiles[0].disk, Some(usage));
        assert_eq!(tiles[1].worktrees, None);
        assert_eq!(tiles[1].disk, None);
    }

    // --- usage ---

    #[test]
    fn set_usage_replaces_value() {
        let mut app = App::new(rows(&["alpha"]));
        assert_eq!(app.usage(), None);

        app.set_usage(Some("claude 62%".into()));
        assert_eq!(app.usage(), Some("claude 62%"));

        app.set_usage(None);
        assert_eq!(app.usage(), None);
    }

    // --- open PR with 'o' ---

    #[test]
    fn o_in_normal_flat_requests_open_pr_of_selected() {
        let mut app = flat_app(rows(&["alpha", "beta"]));
        app.move_selection(1);
        assert_eq!(app.selected(), 1);
        let effect = app.handle_key(Key::Char('o'));
        assert_eq!(effect, Effect::OpenPr("beta".to_string()));
        assert_eq!(app.mode(), Mode::Normal);
    }

    #[test]
    fn o_with_no_selection_is_noop() {
        let mut app = flat_app(rows(&[]));
        let effect = app.handle_key(Key::Char('o'));
        assert_eq!(effect, Effect::None);
    }

    #[test]
    fn o_in_insert_mode_edits_filter() {
        let mut app = flat_app(rows(&["alpha"]));
        app.handle_key(Key::Char('i'));
        let effect = app.handle_key(Key::Char('o'));
        assert_eq!(effect, Effect::None);
        assert_eq!(app.filter(), "o");
    }

    #[test]
    fn drilled_o_requests_open_pr_of_selected_session() {
        let mut app = App::new(vec![
            row_with("a1", "proj-a", "merged", "-"),
            row_with("a2", "proj-a", "merged", "-"),
        ]);
        app.handle_key(Key::Enter);
        app.handle_key(Key::Char('j'));
        assert_eq!(app.drill_selected(), 1);
        let effect = app.handle_key(Key::Char('o'));
        assert_eq!(effect, Effect::OpenPr("a2".to_string()));
    }

    #[test]
    fn o_in_tiles_is_noop() {
        let mut app = App::new(rows(&["alpha"]));
        let effect = app.handle_key(Key::Char('o'));
        assert_eq!(effect, Effect::None);
        assert_eq!(app.view(), View::Tiles);
    }

    // --- status message ---

    #[test]
    fn status_message_is_cleared_by_next_key() {
        let mut app = App::new(rows(&["alpha"]));
        app.set_status_message("boom".to_string());
        assert_eq!(app.status_message(), Some("boom"));
        app.handle_key(Key::Char('j'));
        assert!(app.status_message().is_none());
    }

    // --- background status results ---

    #[test]
    fn app_apply_status_fills_pending_row() {
        let mut app = App::new(vec![row_with("a1", "proj-a", PENDING, "-")]);
        app.apply_status(StatusResult {
            name: "a1".to_string(),
            branch: "feat".to_string(),
            status: "merged".to_string(),
        });
        assert_eq!(app.rows()[0].branch, "feat");
        assert_eq!(app.rows()[0].status, "merged");
    }

    #[test]
    fn app_apply_status_unknown_name_leaves_rows_unchanged() {
        let mut app = App::new(vec![row_with("a1", "proj-a", PENDING, "-")]);
        let before = app.rows().to_vec();
        app.apply_status(StatusResult {
            name: "gone".to_string(),
            branch: "feat".to_string(),
            status: "merged".to_string(),
        });
        assert_eq!(app.rows(), before.as_slice());
    }

    #[test]
    fn tile_unmerged_count_ignores_pending_until_result_arrives() {
        let mut app = App::new(vec![row_with("a1", "proj-a", PENDING, "-")]);
        assert_eq!(app.tiles()[0].unmerged_count, 0);
        app.apply_status(StatusResult {
            name: "a1".to_string(),
            branch: "feat".to_string(),
            status: "unmerged".to_string(),
        });
        assert_eq!(app.tiles()[0].unmerged_count, 1);
    }

    // --- tile search ---

    fn five_projects() -> App {
        App::new(vec![
            row_with("a1", "alpha", "merged", "-"),
            row_with("b1", "bravo", "merged", "-"),
            row_with("c1", "charlie", "merged", "-"),
            row_with("d1", "delta", "merged", "-"),
            row_with("e1", "echo", "merged", "-"),
        ])
    }

    fn visible_projects(app: &App) -> Vec<String> {
        app.tiles().into_iter().map(|t| t.project).collect()
    }

    #[test]
    fn slash_in_tiles_enters_search_and_typing_narrows_tiles() {
        let mut app = five_projects();
        app.handle_key(Key::Char('l'));
        app.handle_key(Key::Char('l'));
        app.handle_key(Key::Char('l'));
        assert_eq!(app.tile_selected(), 3);

        let effect = app.handle_key(Key::Char('/'));
        assert_eq!(effect, Effect::None);
        assert_eq!(app.mode(), Mode::TileSearch);

        app.handle_key(Key::Char('a'));
        assert_eq!(app.tile_search(), "a");
        assert_eq!(
            visible_projects(&app),
            vec!["alpha", "bravo", "charlie", "delta"]
        );
        assert_eq!(app.tile_selected(), 0, "selection resets to first match");

        app.handle_key(Key::Char('l'));
        assert_eq!(app.tile_search(), "al");
        assert_eq!(visible_projects(&app), vec!["alpha", "charlie"]);
        assert_eq!(app.tile_selected(), 0);
    }

    #[test]
    fn printable_keys_append_to_search_instead_of_acting_in_tiles() {
        let mut app = five_projects();
        app.handle_key(Key::Char('/'));
        for c in ['q', 't', 'g', 'h', 'l', 'j', 'x', '1'] {
            let effect = app.handle_key(Key::Char(c));
            assert_eq!(
                effect,
                Effect::None,
                "key {c:?} must not act while searching"
            );
        }
        assert_eq!(app.tile_search(), "qtghljx1");
        assert_eq!(app.view(), View::Tiles);
        assert_eq!(app.mode(), Mode::TileSearch);
    }

    #[test]
    fn enter_opens_matching_project_and_h_returns_to_full_grid() {
        let mut app = App::new(vec![
            row_with("a1", "alpha", "merged", "-"),
            row_with("b1", "bravo", "merged", "-"),
            row_with("c1", "charlie", "merged", "-"),
            row_with("c2", "charlie", "merged", "-"),
            row_with("d1", "delta", "merged", "-"),
            row_with("e1", "echo", "merged", "-"),
        ]);
        app.handle_key(Key::Char('/'));
        app.handle_key(Key::Char('c'));
        app.handle_key(Key::Char('h'));
        app.handle_key(Key::Char('a'));
        assert_eq!(visible_projects(&app), vec!["charlie"]);

        let effect = app.handle_key(Key::Enter);
        assert_eq!(effect, Effect::None);
        assert_eq!(app.view(), View::Drilled);
        assert_eq!(app.mode(), Mode::Normal);
        assert_eq!(app.tile_search(), "");
        let names: Vec<&str> = app
            .drilled_rows()
            .into_iter()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(names, vec!["c1", "c2"]);

        app.handle_key(Key::Char('h'));
        assert_eq!(app.view(), View::Tiles);
        assert_eq!(
            visible_projects(&app),
            vec!["alpha", "bravo", "charlie", "delta", "echo"]
        );
        assert_eq!(app.tiles()[app.tile_selected()].project, "charlie");
    }

    #[test]
    fn enter_with_no_matches_stays_in_search() {
        let mut app = five_projects();
        app.handle_key(Key::Char('/'));
        app.handle_key(Key::Char('z'));
        assert!(visible_projects(&app).is_empty());

        let effect = app.handle_key(Key::Enter);
        assert_eq!(effect, Effect::None);
        assert_eq!(app.mode(), Mode::TileSearch);
        assert_eq!(app.view(), View::Tiles);
        assert_eq!(app.tile_search(), "z");
    }

    #[test]
    fn esc_cancels_search_and_restores_pre_search_selection() {
        let mut app = five_projects();
        app.handle_key(Key::Char('l'));
        app.handle_key(Key::Char('l'));
        assert_eq!(app.tile_selected(), 2);

        app.handle_key(Key::Char('/'));
        app.handle_key(Key::Char('d'));
        assert_eq!(visible_projects(&app), vec!["delta"]);

        let effect = app.handle_key(Key::Esc);
        assert_eq!(
            effect,
            Effect::None,
            "esc cancels the search, it does not quit"
        );
        assert_eq!(app.mode(), Mode::Normal);
        assert_eq!(app.tile_search(), "");
        assert_eq!(app.view(), View::Tiles);
        assert_eq!(visible_projects(&app).len(), 5);
        assert_eq!(app.tile_selected(), 2);
    }

    #[test]
    fn backspace_deletes_last_char_and_left_right_move_among_matches() {
        let mut app = five_projects();
        app.handle_key(Key::Char('/'));
        app.handle_key(Key::Char('a'));
        app.handle_key(Key::Char('l'));
        assert_eq!(visible_projects(&app), vec!["alpha", "charlie"]);

        app.handle_key(Key::Backspace);
        assert_eq!(app.tile_search(), "a");
        assert_eq!(app.tile_selected(), 0);
        assert_eq!(visible_projects(&app).len(), 4);

        app.handle_key(Key::Right);
        assert_eq!(app.tile_selected(), 1);
        app.handle_key(Key::Right);
        app.handle_key(Key::Right);
        app.handle_key(Key::Right);
        assert_eq!(app.tile_selected(), 3, "clamped at last visible match");
        app.handle_key(Key::Left);
        assert_eq!(app.tile_selected(), 2);

        app.handle_key(Key::Up);
        app.handle_key(Key::Down);
        assert_eq!(
            app.tile_selected(),
            2,
            "up and down do nothing while searching"
        );
        assert_eq!(app.mode(), Mode::TileSearch);
    }

    #[test]
    fn r_requests_refresh_in_flat_tiles_and_drilled_views() {
        let mut app = App::new(vec![row_with("a1", "proj-a", "merged", "-")]);
        assert_eq!(app.view(), View::Tiles);
        assert_eq!(app.handle_key(Key::Char('r')), Effect::Refresh);

        app.handle_key(Key::Enter);
        assert_eq!(app.view(), View::Drilled);
        assert_eq!(app.handle_key(Key::Char('r')), Effect::Refresh);

        app.handle_key(Key::Char('t'));
        assert_eq!(app.view(), View::Flat);
        assert_eq!(app.handle_key(Key::Char('r')), Effect::Refresh);
    }

    #[test]
    fn r_in_insert_mode_types_into_the_filter() {
        let mut app = App::new(rows(&["alpha", "rho"]));
        app.handle_key(Key::Char('t'));
        app.handle_key(Key::Char('i'));
        let effect = app.handle_key(Key::Char('r'));
        assert_eq!(effect, Effect::None);
        assert_eq!(app.filter(), "r");
    }

    #[test]
    fn mark_closing_flags_only_the_named_session() {
        let mut app = App::new(rows(&["alpha", "beta"]));
        assert!(!app.is_closing("alpha"));
        app.mark_closing("alpha".to_string());
        assert!(app.is_closing("alpha"));
        assert!(!app.is_closing("beta"));
    }

    #[test]
    fn x_on_a_closing_row_does_nothing_in_flat_view() {
        let mut app = App::new(rows(&["alpha", "beta"]));
        app.handle_key(Key::Char('t'));
        app.mark_closing("alpha".to_string());
        assert_eq!(app.handle_key(Key::Char('x')), Effect::None);
        app.handle_key(Key::Char('j'));
        assert_eq!(
            app.handle_key(Key::Char('x')),
            Effect::RequestKill("beta".to_string())
        );
    }

    #[test]
    fn x_on_a_closing_row_does_nothing_in_drilled_view() {
        let mut app = App::new(vec![
            row_with("a1", "proj-a", "merged", "-"),
            row_with("a2", "proj-a", "merged", "-"),
        ]);
        app.handle_key(Key::Enter);
        app.mark_closing("a1".to_string());
        assert_eq!(app.handle_key(Key::Char('x')), Effect::None);
        app.handle_key(Key::Char('j'));
        assert_eq!(
            app.handle_key(Key::Char('x')),
            Effect::RequestKill("a2".to_string())
        );
    }

    #[test]
    fn set_rows_keeps_closing_marks_only_for_sessions_still_listed() {
        let mut app = App::new(rows(&["alpha", "beta"]));
        app.mark_closing("alpha".to_string());
        app.mark_closing("beta".to_string());

        app.set_rows(rows(&["beta"]));
        assert!(!app.is_closing("alpha"));
        assert!(
            app.is_closing("beta"),
            "a session whose kill has not landed yet stays marked"
        );

        app.set_rows(rows(&["alpha", "beta"]));
        assert!(
            !app.is_closing("alpha"),
            "a mark dropped by a refresh does not come back"
        );
    }

    #[test]
    fn safe_classification_keeps_the_row_closing_and_asks_for_the_kill() {
        let mut app = flat_app(rows(&["alpha", "beta"]));
        app.mark_closing("alpha".to_string());
        assert!(app.finish_classify("alpha", KillTier::Safe, String::new()));
        assert!(app.is_closing("alpha"));
        assert_eq!(app.mode(), Mode::Normal);
    }

    #[test]
    fn unsafe_classification_unstrikes_the_row_and_the_next_x_opens_the_prompt() {
        for tier in [KillTier::LiveRun, KillTier::RootSession, KillTier::Unknown] {
            let mut app = flat_app(rows(&["alpha", "beta"]));
            app.mark_closing("alpha".to_string());
            assert!(!app.finish_classify("alpha", tier, "busy".to_string()));
            assert!(!app.is_closing("alpha"), "{tier:?}");
            // The result can arrive while the user presses other keys, so no
            // prompt opens by itself.
            assert_eq!(app.mode(), Mode::Normal, "{tier:?}");
            assert!(app.pending_kill().is_none());

            assert_eq!(app.handle_key(Key::Char('x')), Effect::None, "{tier:?}");
            assert_eq!(app.mode(), Mode::ConfirmKill);
            let pending = app.pending_kill().unwrap();
            assert_eq!(pending.name, "alpha");
            assert_eq!(pending.tier, tier);
            assert_eq!(pending.reason, "busy");
            assert_eq!(
                app.handle_key(Key::Char('y')),
                Effect::Kill("alpha".to_string())
            );
        }
    }

    #[test]
    fn cancelling_the_kill_prompt_keeps_the_classification_for_the_next_x() {
        let mut app = flat_app(rows(&["alpha", "beta"]));
        app.finish_classify("alpha", KillTier::LiveRun, "busy".to_string());
        app.handle_key(Key::Char('x'));
        assert_eq!(app.handle_key(Key::Char('n')), Effect::None);
        assert_eq!(app.handle_key(Key::Char('x')), Effect::None);
        assert_eq!(app.mode(), Mode::ConfirmKill);
        // Other rows still classify in the background.
        app.handle_key(Key::Esc);
        app.handle_key(Key::Char('j'));
        assert_eq!(
            app.handle_key(Key::Char('x')),
            Effect::RequestKill("beta".to_string())
        );
    }

    #[test]
    fn set_rows_drops_classifications_for_sessions_no_longer_listed() {
        let mut app = flat_app(rows(&["alpha", "beta"]));
        app.finish_classify("alpha", KillTier::LiveRun, "busy".to_string());
        app.set_rows(rows(&["beta"]));
        app.set_rows(rows(&["alpha", "beta"]));
        assert_eq!(
            app.handle_key(Key::Char('x')),
            Effect::RequestKill("alpha".to_string())
        );
    }

    #[test]
    fn unmark_closing_lets_x_request_the_kill_again() {
        let mut app = flat_app(rows(&["alpha"]));
        app.mark_closing("alpha".to_string());
        app.unmark_closing("alpha");
        assert!(!app.is_closing("alpha"));
        assert_eq!(
            app.handle_key(Key::Char('x')),
            Effect::RequestKill("alpha".to_string())
        );
    }

    // --- sessionless worktrees in the drilled list ---

    fn wt(path: &str, missing: bool) -> LinkedWorktree {
        LinkedWorktree {
            path: std::path::PathBuf::from(path),
            repo: std::path::PathBuf::from("/repo/p"),
            missing,
        }
    }

    /// Drilled into project "p" (sessions p1, p2) with worktrees /wt/a and
    /// /wt/gone (missing) for "p" and /wt/other for "q".
    fn worktree_app() -> App {
        let mut app = App::new(vec![
            row_with("p1", "p", "merged", "-"),
            row_with("p2", "p", "merged", "-"),
            row_with("q1", "q", "merged", "-"),
        ]);
        let mut info = std::collections::HashMap::new();
        info.insert(
            "p".to_string(),
            vec![wt("/wt/a", false), wt("/wt/gone", true)],
        );
        info.insert("q".to_string(), vec![wt("/wt/other", false)]);
        app.set_worktrees(info);
        app.handle_key(Key::Enter);
        assert_eq!(app.view(), View::Drilled);
        app
    }

    fn select_drill(app: &mut App, index: usize) {
        for _ in 0..index {
            app.handle_key(Key::Char('j'));
        }
        assert_eq!(app.drill_selected(), index);
    }

    #[test]
    fn drilled_items_list_sessions_then_the_projects_worktrees() {
        let app = worktree_app();
        let items = app.drilled_items();
        assert_eq!(items.len(), 4);
        assert!(matches!(&items[0], DrillItem::Session(r) if r.name == "p1"));
        assert!(matches!(&items[1], DrillItem::Session(r) if r.name == "p2"));
        assert!(matches!(&items[2], DrillItem::Worktree(w) if w.path.ends_with("a")));
        assert!(matches!(&items[3], DrillItem::Worktree(w) if w.missing));
        assert_eq!(app.drilled_worktrees().len(), 2);
        assert_eq!(app.drilled_rows().len(), 2);
    }

    #[test]
    fn j_moves_onto_worktree_rows_and_clamps_at_the_last_one() {
        let mut app = worktree_app();
        for _ in 0..10 {
            app.handle_key(Key::Char('j'));
        }
        assert_eq!(app.drill_selected(), 3);
    }

    #[test]
    fn drilled_worktrees_is_empty_without_worktrees() {
        let mut app = App::new(vec![row_with("p1", "p", "merged", "-")]);
        app.handle_key(Key::Enter);
        assert!(app.drilled_worktrees().is_empty());
        assert_eq!(app.drilled_items().len(), 1);
    }

    #[test]
    fn enter_on_worktree_restores_and_on_session_still_switches() {
        let mut app = worktree_app();
        assert_eq!(app.handle_key(Key::Enter), Effect::Switch("p1".to_string()));
        select_drill(&mut app, 2);
        assert_eq!(
            app.handle_key(Key::Enter),
            Effect::Restore(std::path::PathBuf::from("/wt/a"))
        );
    }

    #[test]
    fn enter_on_missing_worktree_shows_a_status_message_instead_of_restoring() {
        let mut app = worktree_app();
        select_drill(&mut app, 3);
        assert_eq!(app.handle_key(Key::Enter), Effect::None);
        assert_eq!(
            app.status_message(),
            Some("restore: worktree directory is gone")
        );
    }

    #[test]
    fn x_on_worktree_removes_without_force_and_without_a_prompt() {
        let mut app = worktree_app();
        select_drill(&mut app, 2);
        assert_eq!(
            app.handle_key(Key::Char('x')),
            Effect::RemoveWorktree {
                worktree: wt("/wt/a", false),
                force: false
            }
        );
        assert_eq!(app.mode(), Mode::Normal);
        assert!(app.pending_remove().is_none());
    }

    #[test]
    fn x_on_missing_worktree_clears_it_without_a_prompt() {
        let mut app = worktree_app();
        select_drill(&mut app, 3);
        assert!(matches!(
            app.handle_key(Key::Char('x')),
            Effect::RemoveWorktree { force: false, .. }
        ));
        assert_eq!(app.mode(), Mode::Normal);
    }

    #[test]
    fn refused_worktree_shows_no_prompt_until_x_then_arms_force() {
        let mut app = worktree_app();
        select_drill(&mut app, 2);
        app.mark_refused(std::path::PathBuf::from("/wt/a"), "dirty".to_string());
        // A refusal never opens a prompt by itself, so the user's next key
        // keeps its normal meaning.
        assert_eq!(app.mode(), Mode::Normal);
        assert!(app.pending_remove().is_none());

        assert_eq!(app.handle_key(Key::Char('x')), Effect::None);
        assert_eq!(app.mode(), Mode::ConfirmRemove);
        let pending = app.pending_remove().unwrap();
        assert_eq!(pending.reason, "dirty");
        // The force popup takes only y (delete) and n/c/esc (cancel). Stray
        // keys, including the x and j the user taps to delete rows, leave
        // it open.
        for key in [Key::Char('x'), Key::Char('X'), Key::Char('j'), Key::Enter] {
            assert_eq!(app.handle_key(key), Effect::None, "{key:?}");
            assert_eq!(app.mode(), Mode::ConfirmRemove, "{key:?}");
        }
        assert_eq!(
            app.handle_key(Key::Char('y')),
            Effect::RemoveWorktree {
                worktree: wt("/wt/a", false),
                force: true
            }
        );
        assert_eq!(app.mode(), Mode::Normal);
    }

    #[test]
    fn force_popup_confirms_on_y_and_cancels_on_n_c_or_esc() {
        for (key, expect_remove) in [
            (Key::Char('y'), true),
            (Key::Char('Y'), true),
            (Key::Char('n'), false),
            (Key::Char('N'), false),
            (Key::Char('c'), false),
            (Key::Char('C'), false),
            (Key::Esc, false),
        ] {
            let mut app = worktree_app();
            select_drill(&mut app, 2);
            app.mark_refused(std::path::PathBuf::from("/wt/a"), "dirty".to_string());
            app.handle_key(Key::Char('x'));
            let effect = app.handle_key(key);
            assert_eq!(
                matches!(effect, Effect::RemoveWorktree { force: true, .. }),
                expect_remove,
                "{key:?}"
            );
            assert_eq!(app.mode(), Mode::Normal, "{key:?}");
            assert!(app.pending_remove().is_none());
        }
    }

    #[test]
    fn arm_force_remove_opens_the_popup_and_remembers_the_refusal() {
        let mut app = worktree_app();
        select_drill(&mut app, 2);
        app.arm_force_remove(wt("/wt/a", false), "has changes".to_string());
        assert_eq!(app.mode(), Mode::ConfirmRemove);
        assert_eq!(app.pending_remove().unwrap().reason, "has changes");
        app.handle_key(Key::Esc);
        assert_eq!(app.mode(), Mode::Normal);
        // x reopens the popup without asking git again.
        assert_eq!(app.handle_key(Key::Char('x')), Effect::None);
        assert_eq!(app.pending_remove().unwrap().reason, "has changes");
    }

    #[test]
    fn declining_the_force_prompt_keeps_the_refusal_for_the_next_x() {
        let mut app = worktree_app();
        select_drill(&mut app, 2);
        app.mark_refused(std::path::PathBuf::from("/wt/a"), "dirty".to_string());
        app.handle_key(Key::Char('x'));
        assert_eq!(app.handle_key(Key::Char('c')), Effect::None);
        assert_eq!(app.mode(), Mode::Normal);
        app.handle_key(Key::Char('x'));
        assert_eq!(app.mode(), Mode::ConfirmRemove);
        assert_eq!(app.pending_remove().unwrap().reason, "dirty");
    }

    #[test]
    fn set_worktrees_drops_refusals_for_worktrees_no_longer_listed() {
        let mut app = worktree_app();
        app.mark_refused(std::path::PathBuf::from("/wt/a"), "dirty".to_string());
        let mut info = std::collections::HashMap::new();
        info.insert("p".to_string(), vec![wt("/wt/gone", true)]);
        app.set_worktrees(info);
        info = std::collections::HashMap::new();
        info.insert("p".to_string(), vec![wt("/wt/a", false)]);
        app.set_worktrees(info);
        select_drill(&mut app, 2);
        assert!(matches!(
            app.handle_key(Key::Char('x')),
            Effect::RemoveWorktree { force: false, .. }
        ));
        assert!(app.pending_remove().is_none());
    }

    #[test]
    fn x_on_a_removing_worktree_does_nothing() {
        let mut app = worktree_app();
        select_drill(&mut app, 2);
        app.mark_removing(std::path::PathBuf::from("/wt/a"));
        assert!(app.is_removing(std::path::Path::new("/wt/a")));
        assert!(!app.is_removing(std::path::Path::new("/wt/gone")));
        assert_eq!(app.handle_key(Key::Char('x')), Effect::None);
        assert_eq!(app.mode(), Mode::Normal);
    }

    #[test]
    fn finish_remove_true_keeps_the_row_struck_and_the_cursor_in_place() {
        let mut app = worktree_app();
        select_drill(&mut app, 2);
        let a = std::path::PathBuf::from("/wt/a");
        app.mark_removing(a.clone());
        app.finish_remove(&a, true);
        // The row stays (struck through) until the next refresh, so rows
        // below it do not shift while the user is still marking others.
        assert!(app.is_removing(&a));
        assert_eq!(app.drilled_worktrees().len(), 2);
        assert_eq!(app.drill_selected(), 2);
        assert_eq!(app.handle_key(Key::Char('x')), Effect::None);
        assert_eq!(app.mode(), Mode::Normal);
    }

    #[test]
    fn set_worktrees_drops_marks_for_worktrees_no_longer_listed() {
        let mut app = worktree_app();
        let a = std::path::PathBuf::from("/wt/a");
        let gone = std::path::PathBuf::from("/wt/gone");
        app.mark_removing(a.clone());
        app.mark_removing(gone.clone());
        app.finish_remove(&a, true);
        let mut info = std::collections::HashMap::new();
        info.insert("p".to_string(), vec![wt("/wt/gone", true)]);
        app.set_worktrees(info);
        assert!(!app.is_removing(&a));
        assert!(app.is_removing(&gone));
        assert_eq!(app.drilled_worktrees().len(), 1);
    }

    #[test]
    fn finish_remove_false_keeps_the_row_but_unmarks_it() {
        let mut app = worktree_app();
        let a = std::path::PathBuf::from("/wt/a");
        app.mark_removing(a.clone());
        app.finish_remove(&a, false);
        assert!(!app.is_removing(&a));
        assert_eq!(app.drilled_worktrees().len(), 2);
    }

    #[test]
    fn set_rows_keeps_worktree_rows() {
        let mut app = worktree_app();
        app.set_rows(vec![
            row_with("p1", "p", "merged", "-"),
            row_with("q1", "q", "merged", "-"),
        ]);
        assert_eq!(app.view(), View::Drilled);
        assert_eq!(app.drilled_items().len(), 3);
    }

    #[test]
    fn o_on_a_worktree_row_does_nothing() {
        let mut app = worktree_app();
        select_drill(&mut app, 2);
        assert_eq!(app.drilled_selected_name(), None);
        assert_eq!(app.handle_key(Key::Char('o')), Effect::None);
    }
}
