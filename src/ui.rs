//! Interactive ratatui TUI: terminal I/O, event loop, and rendering. The
//! pure state machine lives in `app.rs`; this module wires crossterm events
//! into it and performs the tmux side effects the state machine requests.

use std::io::{self, Stdout};
use std::panic;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::{Frame, Terminal};

use crate::actions;
use crate::app::{App, Effect, Key, Mode, View};
use crate::disk;
use crate::kill_safety::{self, KillTier};
use crate::model::{self, StatusResult};
use crate::pr;
use crate::render;
use crate::tmux::Tmux;
use crate::worktree::{self, LinkedWorktree, RemoveError};

const NORMAL_HELP: &str = "NORMAL — enter:switch | x:kill | o:pr | r:refresh | g:root | t:tiles | 1-9:jump | i:filter | q/esc:quit | [merged]=safe to close";
const TILES_HELP: &str =
    "TILES — h/l:project | /:search | enter:open | r:refresh | t:flat | g:root | q/esc:quit";
const TILE_SEARCH_HELP: &str =
    "SEARCH — type to find a project | ←/→:move | enter:open | esc:cancel";
const DRILLED_HELP: &str =
    "SESSIONS — j/k:move | enter:switch/restore | x:kill/delete | o:pr | r:refresh | h/esc:back | t:flat | q:quit";
const INSERT_HELP: &str = "INSERT — type to filter | enter:switch | esc:normal mode";
const CONFIRM_HELP: &str = "y=kill  any other key=cancel";
const FORCE_REMOVE_HELP: &str = "y=delete anyway  n/esc=cancel";

/// How long `x` on a sessionless worktree waits for the dirty check before it
/// gives up and lets the removal finish in the background.
const DIRTY_CHECK_DEADLINE: Duration = Duration::from_millis(150);

/// Reason shown in the force popup when the dirty check finds changes.
const DIRTY_REASON: &str = "the worktree has modified or untracked files";

/// Redraw interval keeps the AGE column current between keypresses.
const AGE_REDRAW_INTERVAL: Duration = Duration::from_secs(5);

/// Poll interval while background status workers are still running, so
/// their results show up promptly.
const STATUS_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Minimum tile card dimensions: width in columns, height in lines
/// (2 border + 5 content lines: title, counts, ready, spend, disk — the floor
/// that keeps each line legible).
const MIN_TILE_WIDTH: u16 = 34;
const MIN_TILE_HEIGHT: u16 = 7;

/// Restores the terminal to its pre-TUI state (raw mode off, alternate
/// screen left). Best-effort: called on every exit path, including from the
/// panic hook, so failures here are swallowed.
fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(io::stdout(), LeaveAlternateScreen);
}

/// Installs a panic hook that restores the terminal before delegating to
/// the previous (default) hook, so a panic mid-TUI never leaves the user's
/// terminal in raw/alternate-screen mode.
fn install_panic_hook() {
    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        restore_terminal();
        previous(info);
    }));
}

fn key_from_event(code: KeyCode) -> Option<Key> {
    match code {
        KeyCode::Char(c) => Some(Key::Char(c)),
        KeyCode::Enter => Some(Key::Enter),
        KeyCode::Esc => Some(Key::Esc),
        KeyCode::Backspace => Some(Key::Backspace),
        KeyCode::Up => Some(Key::Up),
        KeyCode::Down => Some(Key::Down),
        KeyCode::Left => Some(Key::Left),
        KeyCode::Right => Some(Key::Right),
        _ => None,
    }
}

/// One list build. The refresh hook starts in the background and its
/// options and usage are applied when it exits. Rows come from tmux alone
/// with BRANCH and STATUS pending. The first receiver delivers the git
/// results from background workers. The caller replaces its old receiver
/// with it, and dropping the old one stops the old workers. The second
/// receiver, if any, signals when the hook exits. Tile info, disk info, and
/// usage are read immediately. Disk info reads local files only, and runs git
/// only when a `.git` entry cannot be read. Stale caches start a background
/// scan that never blocks here.
fn reload(app: &mut App, tmux: &Tmux) -> (Receiver<StatusResult>, Option<Receiver<()>>) {
    let hook_rx = model::spawn_refresh_hook(tmux);
    let (rows, jobs) = model::build_pending_rows(tmux);
    let projects = model::projects_of(&jobs);
    let worktrees = model::build_worktree_info(&projects, &jobs);
    let status_rx = model::spawn_status_workers(jobs);
    app.set_rows(rows);
    app.set_worktrees(worktrees);
    app.set_tile_info(model::build_tile_info(tmux));
    app.set_disk_info(model::build_disk_info(&projects, model::now_epoch()));
    app.set_usage(model::read_usage(tmux));
    (status_rx, hook_rx)
}

/// Entry point: runs the interactive picker to completion. Never returns an
/// `Err` for tmux-side failures (per parity.md, a failed switch is silent);
/// only terminal setup I/O errors propagate. The first frame draws as soon as
/// tmux answers; BRANCH and STATUS show `…` until background workers report
/// each session's git status. The refresh hook runs in the background, and
/// its receiver is passed to the event loop, which applies the options and
/// usage when the hook exits.
pub fn run(tmux: &Tmux) -> io::Result<()> {
    let hook_rx = model::spawn_refresh_hook(tmux);
    let (rows, jobs) = model::build_pending_rows(tmux);
    let projects = model::projects_of(&jobs);
    let worktrees = model::build_worktree_info(&projects, &jobs);
    let status_rx = model::spawn_status_workers(jobs);
    let mut app = App::new(rows);
    app.set_worktrees(worktrees);
    app.set_tile_info(model::build_tile_info(tmux));
    app.set_disk_info(model::build_disk_info(&projects, model::now_epoch()));
    app.set_usage(model::read_usage(tmux));

    install_panic_hook();
    enable_raw_mode()?;
    execute!(io::stdout(), EnterAlternateScreen)?;

    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;

    let outcome = event_loop(&mut terminal, &mut app, tmux, status_rx, hook_rx);

    restore_terminal();

    if let Some(name) = outcome? {
        tmux.switch_client(&name);
    }

    Ok(())
}

/// Runs the event loop. Returns `Ok(Some(session_name))` if the loop ended
/// wanting to switch to a session (performed by the caller AFTER the
/// terminal is restored), `Ok(None)` for a plain quit/jump-root exit.
///
/// `status_rx` carries background git results. Each wake drains it into the
/// app before redrawing. While it is connected the loop polls every
/// `STATUS_POLL_INTERVAL`; once every worker has finished it drops to
/// `AGE_REDRAW_INTERVAL`. A refresh (`r`) replaces it with the receiver from
/// the reload. Exiting never waits for workers.
///
/// A kill does not reload. The loop marks the row as closing and starts a
/// detached `pckr kill` (see `start_background_kill`), so the user can mark
/// several sessions without waiting. Closed sessions drop out on the next
/// refresh.
///
/// `hook_rx` signals that the background refresh hook has exited. The loop
/// then re-reads the per-session options and `@picker_usage` once and drops
/// the receiver. It polls on the fast interval while the hook is running. A
/// refresh replaces it with the receiver from the reload, if the reload
/// started a hook.
///
/// A worktree removal (`Effect::RemoveWorktree`) runs on a thread; see
/// `Removals`. The loop drains finished removals on every wake and polls on
/// the fast interval while any removal is in flight. After a success the row
/// stays struck through until the next refresh, so rows do not move while
/// the user marks others. A restore (`Effect::Restore`) starts a
/// detached session in the worktree and returns its name, so the caller
/// switches to it like a plain switch.
fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut App,
    tmux: &Tmux,
    status_rx: Receiver<StatusResult>,
    hook_rx: Option<Receiver<()>>,
) -> io::Result<Option<String>> {
    let mut status_rx = Some(status_rx);
    let mut hook_rx = hook_rx;
    let mut removals = Removals::new();
    let mut classifications = Classifications::new();
    loop {
        removals.drain(app);
        classifications.drain(app);
        if let Some(rx) = &status_rx {
            loop {
                match rx.try_recv() {
                    Ok(result) => app.apply_status(result),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        status_rx = None;
                        break;
                    }
                }
            }
        }
        if let Some(rx) = &hook_rx {
            match rx.try_recv() {
                Ok(()) | Err(TryRecvError::Disconnected) => {
                    app.apply_session_options(&tmux.list_sessions());
                    app.set_usage(model::read_usage(tmux));
                    hook_rx = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        terminal.draw(|f| draw(f, app))?;

        let interval = if status_rx.is_some()
            || hook_rx.is_some()
            || removals.in_flight > 0
            || classifications.in_flight > 0
        {
            STATUS_POLL_INTERVAL
        } else {
            AGE_REDRAW_INTERVAL
        };
        if !event::poll(interval)? {
            continue;
        }
        let event = event::read()?;
        let Event::Key(key_event) = event else {
            continue;
        };
        if key_event.kind != KeyEventKind::Press {
            continue;
        }
        let Some(key) = key_from_event(key_event.code) else {
            continue;
        };

        match app.handle_key(key) {
            Effect::Switch(name) => return Ok(Some(name)),
            Effect::Kill(name) => start_background_kill(app, name),
            Effect::Refresh => {
                let (rx, hook) = reload(app, tmux);
                status_rx = Some(rx);
                hook_rx = hook;
            }
            Effect::RequestKill(name) => {
                // The CURRENT session is a silent no-op, checked BEFORE
                // classification so we never shell out to `tm` for it.
                if tmux.current_session_name().as_deref() == Some(name.as_str()) {
                    continue;
                }
                classifications.start(app, name);
            }
            Effect::OpenPr(name) => match tmux.session_path(&name) {
                None => app.set_status_message(format!("pr: no path for session '{name}'")),
                Some(path) => {
                    if let Err(msg) = pr::open(&path) {
                        app.set_status_message(msg);
                    }
                }
            },
            Effect::JumpRoot => {
                actions::jump_root(tmux, None);
                return Ok(None);
            }
            Effect::Quit => return Ok(None),
            Effect::Restore(path) => {
                let names: Vec<String> = tmux.list_sessions().into_iter().map(|s| s.name).collect();
                let name = worktree::session_name_for(&path, &names);
                if tmux.new_session(&name, &path) {
                    return Ok(Some(name));
                }
                app.set_status_message(format!("restore: cannot start session '{name}'"));
            }
            Effect::RemoveWorktree { worktree, force } => removals.start(app, worktree, force),
            Effect::None => {}
        }
    }
}

/// Result of one background worktree removal: its request id, the worktree,
/// whether it was forced, and git's outcome.
type RemoveOutcome = (u64, LinkedWorktree, bool, Result<(), RemoveError>);

/// Background worktree removals started by `x` on a sessionless row.
///
/// A plain remove of an existing worktree first checks for changes with
/// `worktree::has_changes`. `start` waits up to `DIRTY_CHECK_DEADLINE` for
/// that check, so the result still belongs to the user's own `x`:
/// - Clean: the row is struck through at once and git removes it on the
///   thread.
/// - Changed: the force popup opens and nothing is removed.
/// - No answer in time: the row is struck through and the thread carries on.
///   If it then finds changes, the outcome is a `Dirty` refusal and
///   `finish_removal` unstrikes the row, so the next `x` opens the popup.
///
/// Every request gets an id. Only ids in `tracked` reach `finish_removal`.
/// The thread of a request that opened the popup also reports a refusal,
/// and that report must not undo a forced removal the user confirms later.
struct Removals {
    tx: mpsc::Sender<RemoveOutcome>,
    rx: Receiver<RemoveOutcome>,
    in_flight: usize,
    tracked: std::collections::HashSet<u64>,
    next_id: u64,
}

impl Removals {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Removals {
            tx,
            rx,
            in_flight: 0,
            tracked: std::collections::HashSet::new(),
            next_id: 0,
        }
    }

    /// Starts removing `worktree` on a thread; see the type docs.
    fn start(&mut self, app: &mut App, worktree: LinkedWorktree, force: bool) {
        let id = self.next_id;
        self.next_id += 1;
        self.in_flight += 1;
        let check = !force && !worktree.missing;
        let (check_tx, check_rx) = mpsc::channel::<bool>();
        let tx = self.tx.clone();
        let wt = worktree.clone();
        std::thread::spawn(move || {
            if check {
                let dirty = worktree::has_changes(&wt) == Ok(true);
                let _ = check_tx.send(dirty);
                if dirty {
                    let refusal = Err(RemoveError::Dirty(DIRTY_REASON.to_string()));
                    let _ = tx.send((id, wt, force, refusal));
                    return;
                }
            }
            let result = worktree::remove(&wt, force);
            let _ = tx.send((id, wt, force, result));
        });
        if check && check_rx.recv_timeout(DIRTY_CHECK_DEADLINE) == Ok(true) {
            app.arm_force_remove(worktree, DIRTY_REASON.to_string());
            return;
        }
        self.tracked.insert(id);
        app.mark_removing(worktree.path);
    }

    /// Applies every finished removal that is still tracked.
    fn drain(&mut self, app: &mut App) {
        while let Ok((id, worktree, force, result)) = self.rx.try_recv() {
            self.in_flight = self.in_flight.saturating_sub(1);
            if self.tracked.remove(&id) {
                finish_removal(app, worktree, force, result);
            }
        }
    }
}

/// Applies a finished removal. A refused plain remove of a dirty worktree is
/// recorded with `App::mark_refused`, and git's reason goes to the prompt
/// line. It never opens a prompt by itself, because the result can arrive
/// while the user is pressing other keys, and a prompt would take the next
/// key.
fn finish_removal(
    app: &mut App,
    worktree: LinkedWorktree,
    force: bool,
    result: Result<(), RemoveError>,
) {
    match result {
        Ok(()) => app.finish_remove(&worktree.path, true),
        Err(RemoveError::Dirty(reason)) if !force => {
            app.finish_remove(&worktree.path, false);
            app.set_status_message(format!("delete: {reason}; press x again to force"));
            app.mark_refused(worktree.path, reason);
        }
        Err(RemoveError::Dirty(msg)) | Err(RemoveError::Other(msg)) => {
            app.finish_remove(&worktree.path, false);
            app.set_status_message(format!("delete: {msg}"));
        }
    }
}

/// Kill-safety checks started by `x` on a session row.
///
/// `tm runs kill-safety` can take seconds, because `tm` asks GitHub about the
/// session's pull request. `start` marks the row closing at once, so it is
/// struck through, and runs the check on a thread. `drain` applies each
/// result with `App::finish_classify`: a safe session is killed in a
/// detached process, and any other tier unstrikes the row and says on the
/// prompt line to press `x` again, which opens the kill prompt. If the popup
/// closes before a check finishes, nothing is killed.
struct Classifications {
    tx: mpsc::Sender<(String, kill_safety::Classification)>,
    rx: Receiver<(String, kill_safety::Classification)>,
    in_flight: usize,
}

impl Classifications {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Classifications {
            tx,
            rx,
            in_flight: 0,
        }
    }

    /// Marks `name` closing and classifies it on a thread.
    fn start(&mut self, app: &mut App, name: String) {
        app.mark_closing(name.clone());
        self.in_flight += 1;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let classification = kill_safety::classify(&name);
            let _ = tx.send((name, classification));
        });
    }

    /// Applies every finished classification; see the type docs.
    fn drain(&mut self, app: &mut App) {
        while let Ok((name, c)) = self.rx.try_recv() {
            self.in_flight = self.in_flight.saturating_sub(1);
            let label = tier_label(c.tier);
            let note = if c.reason.is_empty() {
                label.to_string()
            } else {
                format!("{label}: {}", c.reason)
            };
            if app.finish_classify(&name, c.tier, c.reason) {
                if let Err(msg) = actions::spawn_kill(&name) {
                    app.unmark_closing(&name);
                    app.set_status_message(msg);
                }
            } else {
                app.set_status_message(format!("kill '{name}': {note}; press x again to confirm"));
            }
        }
    }
}

/// Starts the kill of `name` in a detached process and marks its row as
/// closing. If the process cannot start, the row stays as it was and the
/// prompt line shows the error.
fn start_background_kill(app: &mut App, name: String) {
    match actions::spawn_kill(&name) {
        Ok(()) => app.mark_closing(name),
        Err(msg) => app.set_status_message(msg),
    }
}

/// Renders one frame: help line, optional usage line, table, prompt line, top to bottom.
fn draw(frame: &mut Frame, app: &App) {
    let now = model::now_epoch();
    draw_at(frame, app, now);
}

/// Internal draw function that takes a fixed `now` for testing.
fn draw_at(frame: &mut Frame, app: &App, now: u64) {
    let area = frame.area();
    let constraints = if app.usage().is_some() {
        vec![
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ]
    } else {
        vec![
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ]
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    let mut idx = 0;
    draw_help_line(frame, chunks[idx], app);
    idx += 1;

    if let Some(usage_text) = app.usage() {
        let usage_line = Paragraph::new(Span::styled(
            usage_text.to_string(),
            Style::default().fg(Color::Cyan),
        ));
        frame.render_widget(usage_line, chunks[idx]);
        idx += 1;
    }

    if app.view() == View::Flat {
        draw_table(frame, chunks[idx], app, now);
    } else {
        draw_tiled(frame, chunks[idx], app, now);
    }
    idx += 1;

    draw_prompt_line(frame, chunks[idx], app);

    draw_force_remove_popup(frame, area, app);
}

/// Draws the force-delete popup over the screen when a forced removal is
/// pending. It names the worktree, shows why a plain delete cannot remove
/// it, and spells out the only keys the popup accepts, so the user sees what
/// `y` will do.
fn draw_force_remove_popup(frame: &mut Frame, area: Rect, app: &App) {
    let Some(pending) = app.pending_remove() else {
        return;
    };
    let base = worktree_basename(&pending.worktree.path);
    let reason = if pending.reason.is_empty() {
        "the worktree has modified or untracked files".to_string()
    } else {
        pending.reason.clone()
    };
    let lines = [
        format!("git will not delete '{base}' without --force:"),
        String::new(),
        reason,
        String::new(),
        "Deleting it anyway runs git worktree remove --force,".to_string(),
        "and those changes are lost.".to_string(),
        String::new(),
        "[Y] Delete anyway    [N] Cancel".to_string(),
    ];

    let width = area.width.saturating_sub(4).min(72);
    let inner = width.saturating_sub(2).max(1) as usize;
    let text_rows: usize = lines
        .iter()
        .map(|l| l.chars().count().div_ceil(inner).max(1))
        .sum();
    let height = (text_rows as u16 + 2).min(area.height);
    let popup = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };

    let body: Vec<Line> = lines.into_iter().map(Line::from).collect();
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Worktree has changes ")
        .border_style(Style::default().fg(Color::Yellow));
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(body).block(block).wrap(Wrap { trim: false }),
        popup,
    );
}

fn draw_help_line(frame: &mut Frame, area: Rect, app: &App) {
    let text = match app.mode() {
        Mode::ConfirmKill => CONFIRM_HELP,
        Mode::ConfirmRemove => FORCE_REMOVE_HELP,
        Mode::Insert => INSERT_HELP,
        Mode::TileSearch => TILE_SEARCH_HELP,
        Mode::Normal => match app.view() {
            View::Flat => NORMAL_HELP,
            View::Tiles => TILES_HELP,
            View::Drilled => DRILLED_HELP,
        },
    };
    frame.render_widget(Paragraph::new(text), area);
}

fn draw_prompt_line(frame: &mut Frame, area: Rect, app: &App) {
    let text = match app.mode() {
        Mode::ConfirmKill => confirm_kill_prompt(app),
        Mode::ConfirmRemove => confirm_remove_prompt(app),
        Mode::Insert => format!("[I] filter > {}", app.filter()),
        Mode::TileSearch => format!("[/] search > {}", app.tile_search()),
        Mode::Normal => {
            if let Some(msg) = app.status_message() {
                msg.to_string()
            } else {
                match app.view() {
                    View::Flat => "[N] session > ".to_string(),
                    View::Tiles => "[T] project > ".to_string(),
                    View::Drilled => "[T] session > ".to_string(),
                }
            }
        }
    };
    frame.render_widget(Paragraph::new(text), area);
    if app.mode() == Mode::Insert {
        let cursor_x = area.x + "[I] filter > ".len() as u16 + app.filter().chars().count() as u16;
        frame.set_cursor_position((cursor_x, area.y));
    }
    if app.mode() == Mode::TileSearch {
        let cursor_x =
            area.x + "[/] search > ".len() as u16 + app.tile_search().chars().count() as u16;
        frame.set_cursor_position((cursor_x, area.y));
    }
}

/// Builds the confirmation question for the armed pending kill, e.g.
/// `Kill 'alpha' + worktree? [live run] session is running a live task`.
/// Omits the trailing reason cleanly when it's empty.
fn confirm_kill_prompt(app: &App) -> String {
    let Some(pending) = app.pending_kill() else {
        return String::new();
    };
    let label = tier_label(pending.tier);
    if pending.reason.is_empty() {
        format!("Kill '{}' + worktree? [{}]", pending.name, label)
    } else {
        format!(
            "Kill '{}' + worktree? [{}] {}",
            pending.name, label, pending.reason
        )
    }
}

/// Display label for a kill-safety tier. `Safe` never needs a confirmation;
/// it is grouped with `Unknown` only so the match stays exhaustive.
fn tier_label(tier: KillTier) -> &'static str {
    match tier {
        KillTier::LiveRun => "live run",
        KillTier::RootSession => "root session",
        KillTier::Unknown | KillTier::Safe => "unclassified",
    }
}

/// Builds the prompt line for the force-delete popup, e.g.
/// `Force delete worktree 'wt-1'?`.
fn confirm_remove_prompt(app: &App) -> String {
    match app.pending_remove() {
        Some(pending) => format!(
            "Force delete worktree '{}'?",
            worktree_basename(&pending.worktree.path)
        ),
        None => String::new(),
    }
}

fn worktree_basename(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

/// One sessionless worktree row: blank index and marker cells, the directory
/// name under SESSION, a tag, then the full path. Drawn dimmed. A removing
/// row is also struck through.
fn worktree_line(
    wt: &LinkedWorktree,
    widths: &[usize; 12],
    selected: bool,
    removing: bool,
) -> Line<'static> {
    let mut style = Style::default().fg(Color::DarkGray);
    if selected {
        style = style.add_modifier(Modifier::REVERSED);
    }
    if removing {
        style = style.add_modifier(Modifier::CROSSED_OUT);
    }
    let tag = if wt.missing {
        "[missing]"
    } else {
        "[no session]"
    };
    let text = format!(
        "{}  {}  {}  {}  {}",
        render::justify_right("", widths[0]),
        render::justify_left("", widths[1]),
        render::justify_left(&worktree_basename(&wt.path), widths[2]),
        tag,
        wt.path.display()
    );
    Line::from(Span::styled(text, style))
}

/// Renders the header (pinned to the first line of `area`) and the data
/// rows (scrolled, in the remaining lines) so that the header is always
/// visible and the selected row is always within the viewport, even when
/// the filtered row count exceeds the available height.
fn draw_table(frame: &mut Frame, area: Rect, app: &App, now: u64) {
    let widths = render::compute_column_widths(app.rows(), now);
    let filtered = app.filtered_rows();

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(area);
    let header_area = chunks[0];
    let data_area = chunks[1];

    frame.render_widget(Paragraph::new(header_line(&widths)), header_area);

    let data_lines: Vec<Line> = filtered
        .iter()
        .enumerate()
        .map(|(i, row)| {
            data_line(
                row,
                &widths,
                i == app.selected(),
                app.is_closing(&row.name),
                now,
            )
        })
        .collect();

    let scroll = data_scroll_offset(data_lines.len(), app.selected(), data_area.height);
    frame.render_widget(Paragraph::new(data_lines).scroll((scroll, 0)), data_area);
}

/// Computes the vertical scroll offset (in data-row lines) needed to keep
/// the selected row within a viewport of `viewport_height` data rows. The
/// header is rendered separately and is therefore always visible
/// regardless of this offset.
fn data_scroll_offset(num_rows: usize, selected: usize, viewport_height: u16) -> u16 {
    if num_rows == 0 || viewport_height == 0 {
        return 0;
    }
    let num_rows = num_rows as u16;
    if num_rows <= viewport_height {
        return 0;
    }
    let selected = selected as u16;
    let max_offset = num_rows - viewport_height;
    // Keep `selected` within [offset, offset + viewport_height).
    let min_offset_for_visibility = selected.saturating_sub(viewport_height - 1);
    min_offset_for_visibility.min(max_offset)
}

/// Computes tile grid dimensions given the number of tiles and available area.
/// Returns (cols, visible_rows): the number of columns and the number of visible
/// rows that fit in the area.
fn tile_grid_dims(num_tiles: usize, area: Rect) -> (usize, usize) {
    let cols = ((area.width / MIN_TILE_WIDTH).max(1) as usize).min(num_tiles.max(1));
    let total_rows = num_tiles.div_ceil(cols);
    let visible_rows = total_rows.min(((area.height / MIN_TILE_HEIGHT).max(1)) as usize);
    (cols, visible_rows)
}

/// Renders the tiled view. In `View::Tiles`, the tile grid fills the whole
/// area. In `View::Drilled`, a breadcrumb naming the selected project is
/// rendered on line 0, and the project's session list (header + rows) fills
/// the rest.
fn draw_tiled(frame: &mut Frame, area: Rect, app: &App, now: u64) {
    let tiles = app.tiles();

    match app.view() {
        View::Tiles => {
            let (cols, visible_rows) = tile_grid_dims(tiles.len(), area);
            let selected_row = app.tile_selected() / cols.max(1);
            let row_offset = data_scroll_offset(
                tiles.len().div_ceil(cols.max(1)),
                selected_row,
                visible_rows as u16,
            ) as usize;
            draw_tile_grid(
                frame,
                area,
                app,
                &tiles,
                (cols, row_offset, visible_rows),
                now,
            );
        }
        View::Drilled => {
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(1), Constraint::Min(0)])
                .split(area);
            let project_name = tiles
                .get(app.tile_selected())
                .map(|t| t.project.clone())
                .unwrap_or_default();
            let breadcrumb = format!("tiles › {}", project_name);
            frame.render_widget(
                Paragraph::new(breadcrumb).style(Style::default().add_modifier(Modifier::BOLD)),
                chunks[0],
            );
            draw_drilled_list(frame, chunks[1], app, now);
        }
        View::Flat => {} // Flat view is drawn by draw_table.
    }
}

/// Renders the project-tile cards, `cols` per row, starting at grid row
/// `row_offset`, for `visible_rows` rows. Cards stretch to fill grid cells
/// equally, with the last column and last row expanding to fill remaining space.
fn draw_tile_grid(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    tiles: &[crate::app::ProjectTile],
    (cols, row_offset, visible_rows): (usize, usize, usize),
    now: u64,
) {
    // No visible tiles (for example, a search with no matches): nothing to
    // draw, and the card sizes below would divide by zero.
    if cols == 0 || visible_rows == 0 {
        return;
    }
    let card_width = area.width / cols as u16;
    let card_height = area.height / visible_rows as u16;

    for row in 0..visible_rows {
        let tile_row = row_offset + row;
        for col in 0..cols {
            let tile_idx = tile_row * cols + col;
            let Some(tile) = tiles.get(tile_idx) else {
                continue;
            };

            let actual_width = if col == cols - 1 {
                area.width - (col as u16) * card_width
            } else {
                card_width
            };

            let actual_height = if row == visible_rows - 1 {
                area.height - (row as u16) * card_height
            } else {
                card_height
            };

            let card_area = Rect {
                x: area.x + (col as u16) * card_width,
                y: area.y + (row as u16) * card_height,
                width: actual_width,
                height: actual_height,
            };
            draw_tile_card(frame, card_area, app, tile, tile_idx, now);
        }
    }
}

/// Computes the style for a tile card based on selection. The grid is only
/// drawn in Tiles view, so selected tiles receive REVERSED + BOLD + yellow.
fn tile_card_style(selected: bool) -> Style {
    if !selected {
        return Style::default();
    }
    Style::default()
        .add_modifier(Modifier::REVERSED | Modifier::BOLD)
        .fg(Color::Yellow)
}

fn draw_tile_card(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    tile: &crate::app::ProjectTile,
    tile_idx: usize,
    now: u64,
) {
    let selected = tile_idx == app.tile_selected();
    let card_style = tile_card_style(selected);

    let mut title_spans = vec![Span::styled(
        tile.project.clone(),
        Style::default().add_modifier(Modifier::BOLD),
    )];
    if tile.blocked_count > 0 {
        title_spans.push(Span::styled(
            format!("  [{} blocked]", tile.blocked_count),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
    }
    let title_line = Line::from(title_spans);
    let rollup_line = Line::from(format!(
        "{} sess  {} unmerged  {} active  {}",
        tile.session_count, tile.unmerged_count, tile.active_count, tile.attn
    ));
    let ready_line = Line::from(format!("{} ready", tile.ready));
    let spend_line = Line::from(format!("{} spend", tile.spend));
    let disk_line = Line::from(disk::disk_line(tile.worktrees, tile.disk, now));

    let block = Block::default().borders(Borders::ALL).style(card_style);
    let paragraph = Paragraph::new(vec![
        title_line,
        rollup_line,
        ready_line,
        spend_line,
        disk_line,
    ])
    .block(block);
    frame.render_widget(paragraph, area);
}

/// Renders the tile-selected project's session list (header + rows), with
/// the row-selected styling applied only when focus is on `View::Drilled`.
fn draw_drilled_list(frame: &mut Frame, area: Rect, app: &App, now: u64) {
    let drilled: Vec<crate::model::SessionRow> = app.drilled_rows().into_iter().cloned().collect();
    let widths = render::compute_column_widths(&drilled, now);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(area);
    let header_area = chunks[0];
    let data_area = chunks[1];

    frame.render_widget(Paragraph::new(header_line(&widths)), header_area);

    let drilled_focus = app.view() == View::Drilled;
    let data_lines: Vec<Line> = drilled
        .iter()
        .enumerate()
        .map(|(i, row)| {
            data_line(
                row,
                &widths,
                drilled_focus && i == app.drill_selected(),
                app.is_closing(&row.name),
                now,
            )
        })
        .collect();
    let session_count = data_lines.len();
    let mut data_lines = data_lines;
    for (i, wt) in app.drilled_worktrees().iter().enumerate() {
        data_lines.push(worktree_line(
            wt,
            &widths,
            drilled_focus && session_count + i == app.drill_selected(),
            app.is_removing(&wt.path),
        ));
    }

    let scroll = data_scroll_offset(data_lines.len(), app.drill_selected(), data_area.height);
    frame.render_widget(Paragraph::new(data_lines).scroll((scroll, 0)), data_area);
}

fn header_line(widths: &[usize; 12]) -> Line<'static> {
    let mut cells = vec![
        render::justify_right(render::HEADERS[0], widths[0]),
        render::justify_left(render::HEADERS[1], widths[1]),
        render::justify_left(render::HEADERS[2], widths[2]),
        render::justify_left(render::HEADERS[3], widths[3]),
        render::justify_left(render::HEADERS[4], widths[4]),
        render::justify_left(render::HEADERS[5], widths[5]),
        render::justify_left(render::HEADERS[6], widths[6]),
        render::justify_left(render::HEADERS[7], widths[7]),
        render::justify_left(render::HEADERS[8], widths[8]),
        render::justify_left(render::HEADERS[9], widths[9]),
        render::justify_left(render::HEADERS[10], widths[10]),
    ];
    if widths[11] > 0 {
        cells.push(render::justify_left(render::HEADERS[11], widths[11]));
    }
    Line::from(cells.join("  "))
}

/// One session row. A `closing` row (its background kill has started) is
/// drawn struck through and in gray, overriding the status and phase colors.
fn data_line(
    row: &crate::model::SessionRow,
    widths: &[usize; 12],
    selected: bool,
    closing: bool,
    now: u64,
) -> Line<'static> {
    let base_style = if selected {
        Style::default().add_modifier(Modifier::REVERSED)
    } else {
        Style::default()
    };

    let idx_cell = render::justify_right(&row.idx.to_string(), widths[0]);
    let marker_cell = render::justify_left(&row.marker.to_string(), widths[1]);
    let session_cell = render::justify_left(&row.display_name, widths[2]);
    let attn_cell = render::justify_left(&row.attn, widths[3]);

    let age = model::age_cell(row.last_active, now);
    let age_style = if model::is_stale(row.last_active, now) {
        base_style.patch(Style::default().fg(Color::Red))
    } else {
        base_style
    };
    let age_cell = render::justify_left(&age, widths[4]);

    let runner_cell = render::justify_left(&row.runner, widths[5]);
    let phase_cell = render::justify_left(&row.phase, widths[6]);
    let wt_cell = render::justify_left(&row.wt, widths[7]);
    let project_cell = render::justify_left(&row.project, widths[8]);
    let branch_cell = render::justify_left(&row.branch, widths[9]);
    let status_cell = render::justify_left(&row.status, widths[10]);

    let branch_style = base_style.patch(Style::default().add_modifier(Modifier::DIM));
    let status_color = match row.status.as_str() {
        "merged" if row.phase == "-" => Some(Color::Green),
        "merged" => None,
        "unmerged" | "detached" => Some(Color::Yellow),
        _ => None,
    };
    let status_style = match status_color {
        Some(c) => base_style.patch(Style::default().fg(c)),
        None => base_style,
    };

    let phase_style = if row.phase == "blocked" {
        base_style.patch(Style::default().fg(Color::Red))
    } else {
        base_style
    };

    let mut spans = vec![
        Span::styled(idx_cell, base_style),
        Span::raw("  "),
        Span::styled(marker_cell, base_style),
        Span::raw("  "),
        Span::styled(session_cell, base_style),
        Span::raw("  "),
        Span::styled(attn_cell, base_style),
        Span::raw("  "),
        Span::styled(age_cell, age_style),
        Span::raw("  "),
        Span::styled(runner_cell, base_style),
        Span::raw("  "),
        Span::styled(phase_cell, phase_style),
        Span::raw("  "),
        Span::styled(wt_cell, base_style),
        Span::raw("  "),
        Span::styled(project_cell, base_style),
        Span::raw("  "),
        Span::styled(branch_cell, branch_style),
        Span::raw("  "),
        Span::styled(status_cell, status_style),
    ];
    if widths[11] > 0 {
        spans.push(Span::raw("  "));
        spans.push(Span::styled(
            render::justify_left(&row.pr, widths[11]),
            base_style,
        ));
    }

    if closing {
        let closing_style = Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::CROSSED_OUT);
        for span in &mut spans {
            span.style = span.style.patch(closing_style);
        }
    }

    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SessionRow;
    use ratatui::backend::TestBackend;

    fn row(idx: usize, name: &str, status: &str) -> SessionRow {
        SessionRow {
            name: name.to_string(),
            idx,
            marker: '-',
            display_name: name.to_string(),
            attn: "-".to_string(),
            runner: "-".to_string(),
            phase: "-".to_string(),
            wt: "-".to_string(),
            project: "proj".to_string(),
            branch: "main".to_string(),
            status: status.to_string(),
            pr: String::new(),
            last_active: None,
        }
    }

    fn row_with(idx: usize, name: &str, project: &str, status: &str, attn: &str) -> SessionRow {
        SessionRow {
            name: name.to_string(),
            idx,
            marker: '-',
            display_name: name.to_string(),
            attn: attn.to_string(),
            runner: "-".to_string(),
            phase: "-".to_string(),
            wt: "-".to_string(),
            project: project.to_string(),
            branch: "main".to_string(),
            status: status.to_string(),
            pr: String::new(),
            last_active: None,
        }
    }

    fn row_with_pr(
        idx: usize,
        name: &str,
        project: &str,
        status: &str,
        attn: &str,
        pr: &str,
    ) -> SessionRow {
        SessionRow {
            name: name.to_string(),
            idx,
            marker: '-',
            display_name: name.to_string(),
            attn: attn.to_string(),
            runner: "-".to_string(),
            phase: "-".to_string(),
            wt: "-".to_string(),
            project: project.to_string(),
            branch: "main".to_string(),
            status: status.to_string(),
            pr: pr.to_string(),
            last_active: None,
        }
    }

    /// Starts an `App` and toggles it into `View::Flat` via `t`, the way a
    /// real session would after launching into `View::Tiles`. Use this for
    /// tests that exercise flat-view-only rendering.
    fn flat_app(rows: Vec<SessionRow>) -> App {
        let mut app = App::new(rows);
        app.handle_key(Key::Char('t'));
        assert_eq!(app.view(), View::Flat);
        app
    }

    /// The buffer cell where the first data row's AGE value starts, located
    /// by the `AGE` header text so the test survives column-width changes.
    fn first_row_age_cell(terminal: &Terminal<TestBackend>) -> ratatui::buffer::Cell {
        let text = buffer_text(terminal);
        let header = text.lines().nth(1).expect("missing header line");
        let age_x = header.find("AGE").expect("AGE column not found in header") as u16;
        terminal.backend().buffer()[(age_x, 2)].clone()
    }

    fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
        let buffer = terminal.backend().buffer();
        let area = buffer.area;
        let mut out = String::new();
        for y in 0..area.height {
            for x in 0..area.width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn buffer_line(terminal: &Terminal<TestBackend>, y: u16) -> String {
        let buffer = terminal.backend().buffer();
        let area = buffer.area;
        let mut out = String::new();
        for x in 0..area.width {
            out.push_str(buffer[(x, y)].symbol());
        }
        out.trim_end().to_string()
    }

    #[test]
    fn normal_mode_renders_help_prompt_and_header() {
        let rows = vec![row(1, "alpha", "merged"), row(2, "beta", "unmerged")];
        let app = flat_app(rows);

        let backend = TestBackend::new(140, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let text = buffer_text(&terminal);
        assert!(text.contains(
            "NORMAL — enter:switch | x:kill | o:pr | r:refresh | g:root | t:tiles | 1-9:jump | i:filter | q/esc:quit | [merged]=safe to close"
        ));
        assert!(text.contains("[N] session >"));
        assert!(text.contains("SESSION"));
        assert!(text.contains("ATTN"));
        assert!(text.contains("RUNNER"));
        assert!(text.contains("PROJECT"));
        assert!(text.contains("BRANCH"));
        assert!(text.contains("STATUS"));
        assert!(text.contains("alpha"));
        assert!(text.contains("beta"));
    }

    #[test]
    fn flat_view_runner_column_renders_value() {
        let mut row_with_runner = row(1, "sess-runner", "merged");
        row_with_runner.runner = "opencode".to_string();
        let app = flat_app(vec![row_with_runner]);

        let backend = TestBackend::new(120, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let text = buffer_text(&terminal);
        assert!(text.contains("RUNNER"), "header must contain RUNNER");
        assert!(text.contains("opencode"), "runner value must render");
    }

    #[test]
    fn insert_mode_renders_help_and_filter_prompt() {
        let rows = vec![row(1, "alpha", "merged")];
        let mut app = flat_app(rows);
        app.handle_key(Key::Char('i'));
        app.handle_key(Key::Char('a'));
        app.handle_key(Key::Char('l'));

        let backend = TestBackend::new(120, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let text = buffer_text(&terminal);
        assert!(text.contains("INSERT — type to filter | enter:switch | esc:normal mode"));
        assert!(text.contains("[I] filter > al"));
    }

    #[test]
    fn confirm_kill_mode_renders_help_and_prompt() {
        let rows = vec![row(1, "alpha", "unmerged")];
        let mut app = flat_app(rows);
        app.arm_confirm_kill(
            "alpha".to_string(),
            crate::kill_safety::KillTier::LiveRun,
            "session is running a live task".to_string(),
        );

        let backend = TestBackend::new(120, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let text = buffer_text(&terminal);
        assert!(text.contains("y=kill  any other key=cancel"));
        assert!(text.contains("Kill 'alpha' + worktree? [live run] session is running a live task"));
    }

    #[test]
    fn confirm_kill_mode_omits_trailing_space_when_reason_empty() {
        let rows = vec![row(1, "alpha", "unmerged")];
        let mut app = flat_app(rows);
        app.arm_confirm_kill(
            "alpha".to_string(),
            crate::kill_safety::KillTier::RootSession,
            String::new(),
        );

        let backend = TestBackend::new(120, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let text = buffer_text(&terminal);
        assert!(text.contains("Kill 'alpha' + worktree? [root session]"));
        assert!(!text.contains("[root session] \n"));
    }

    #[test]
    fn table_scrolls_to_keep_selected_row_visible_and_header_pinned() {
        let rows: Vec<SessionRow> = (0..30)
            .map(|i| row(i + 1, &format!("session-{i}"), "merged"))
            .collect();
        let mut app = flat_app(rows);
        for _ in 0..25 {
            app.handle_key(Key::Char('j'));
        }
        assert_eq!(app.selected(), 25);

        // 10-line-high layout: help(1) + table(8) + prompt(1).
        let backend = TestBackend::new(120, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let text = buffer_text(&terminal);
        assert!(text.contains("SESSION"), "header row must stay visible");
        assert!(
            text.contains("session-25"),
            "selected row must be within the viewport:\n{text}"
        );
    }

    #[test]
    fn tiles_view_renders_tile_grid_with_rollups_and_placeholder() {
        let rows = vec![
            row_with(1, "a1", "projx", "unmerged", "-"),
            row_with(2, "b1", "projy", "merged", "-"),
        ];
        let app = App::new(rows);

        let backend = TestBackend::new(120, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let text = buffer_text(&terminal);
        assert!(text.contains("projx"), "missing project name:\n{text}");
        assert!(text.contains("projy"), "missing project name:\n{text}");
        assert!(text.contains("1 sess"), "missing roll-up text:\n{text}");
        assert!(text.contains("-"), "missing attn placeholder:\n{text}");
        assert!(text.contains(TILES_HELP));
        assert!(text.contains("[T] project >"));
    }

    #[test]
    fn tiles_view_fills_selected_tile_with_reversed() {
        let rows = vec![
            row_with(1, "a1", "projx", "merged", "-"),
            row_with(2, "b1", "projy", "merged", "-"),
        ];
        let app = App::new(rows);

        let backend = TestBackend::new(120, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let buffer = terminal.backend().buffer();
        // With 2 tiles at 120 wide: each card is 60 wide, starting at (0,1) and (60,1).
        // Interior cell of first (selected) tile: one column in, two rows down from top-left.
        let interior_cell = &buffer[(1, 2)];
        assert!(
            interior_cell
                .style()
                .add_modifier
                .contains(Modifier::REVERSED),
            "selected tile interior should have REVERSED modifier in TILES view"
        );
        // Blank cell near the right edge of the first card (59 is the border).
        let blank_cell = &buffer[(58, 2)];
        assert_eq!(blank_cell.symbol(), " ");
        assert!(
            blank_cell.style().add_modifier.contains(Modifier::REVERSED),
            "fill should cover blank interior cells, not just text"
        );

        // Neighbor tile (second card starts at x=60) should not have REVERSED.
        let neighbor_cell = &buffer[(61, 2)];
        assert!(
            !neighbor_cell
                .style()
                .add_modifier
                .contains(Modifier::REVERSED),
            "unselected tile should not have REVERSED modifier"
        );
        assert!(
            neighbor_cell.style().bg.is_none() || neighbor_cell.style().bg == Some(Color::Reset),
            "unselected tile interior should have no bg set"
        );
    }

    #[test]
    fn drilled_view_renders_project_scoped_session_list() {
        let rows = vec![
            row_with(1, "sess-aaa-1", "projx", "merged", "-"),
            row_with(2, "sess-bbb-1", "projy", "merged", "-"),
        ];
        let mut app = App::new(rows);
        app.handle_key(Key::Enter);

        let backend = TestBackend::new(120, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let text = buffer_text(&terminal);
        assert!(
            text.contains("sess-aaa-1"),
            "missing drilled session:\n{text}"
        );
        assert!(
            !text.contains("sess-bbb-1"),
            "other project's session leaked into drilled view:\n{text}"
        );
        assert!(text.contains(DRILLED_HELP));
        assert!(text.contains("[T] session >"));
        assert!(
            text.contains("SESSION"),
            "detail header must render:\n{text}"
        );
    }

    #[test]
    fn drilled_view_runner_column_renders_value() {
        let mut row_with_runner = row_with(1, "sess-aaa-1", "projx", "merged", "-");
        row_with_runner.runner = "opencode".to_string();
        let mut app = App::new(vec![row_with_runner]);
        app.handle_key(Key::Char('t'));
        app.handle_key(Key::Enter);

        let backend = TestBackend::new(120, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let text = buffer_text(&terminal);
        assert!(text.contains("RUNNER"), "header must contain RUNNER");
        assert!(text.contains("opencode"), "runner value must render");
    }

    #[test]
    fn confirm_kill_prompt_renders_in_drilled_view() {
        let rows = vec![row_with(1, "sess-aaa-1", "projx", "unmerged", "-")];
        let mut app = App::new(rows);
        app.handle_key(Key::Enter);
        app.arm_confirm_kill(
            "sess-aaa-1".to_string(),
            crate::kill_safety::KillTier::LiveRun,
            "session is running a live task".to_string(),
        );

        let backend = TestBackend::new(120, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let text = buffer_text(&terminal);
        assert!(text.contains(CONFIRM_HELP));
        assert!(text
            .contains("Kill 'sess-aaa-1' + worktree? [live run] session is running a live task"));
        assert!(
            text.contains("projx"),
            "breadcrumb should name the project:\n{text}"
        );
    }

    #[test]
    fn tile_grid_dims_unit_test() {
        let area = Rect::new(0, 0, 80, 24);
        assert_eq!(tile_grid_dims(2, area), (2, 1));
        assert_eq!(tile_grid_dims(5, area), (2, 3));
        assert_eq!(tile_grid_dims(12, area), (2, 3));
        assert_eq!(tile_grid_dims(1, area), (1, 1));
        assert_eq!(tile_grid_dims(0, area), (1, 0));
    }

    #[test]
    fn tile_grid_fills_area_for_2_5_and_12_tiles() {
        for num_tiles in [2, 5, 12] {
            let mut rows = Vec::new();
            for i in 0..num_tiles {
                rows.push(row_with(
                    i + 1,
                    &format!("sess-{i}"),
                    &format!("p{i}"),
                    "merged",
                    "-",
                ));
            }
            let app = App::new(rows);

            let backend = TestBackend::new(80, 24);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|f| draw(f, &app)).unwrap();

            let text = buffer_text(&terminal);
            let (cols, visible_rows) = tile_grid_dims(num_tiles, Rect::new(0, 1, 80, 22));
            let max_visible = cols * visible_rows;

            let check_count = num_tiles.min(max_visible);
            for i in 0..check_count {
                assert!(
                    text.contains(&format!("p{i}")),
                    "project p{i} not found for {num_tiles} tiles (expected {check_count} visible)"
                );
            }

            let buffer = terminal.backend().buffer();
            let mut found_top_right = false;
            let mut found_bottom_right = false;

            // Check for top-right corner at x=79 (right edge)
            for y in 1..=22 {
                if buffer[(79, y as u16)].symbol() == "┐" {
                    found_top_right = true;
                    break;
                }
            }

            // Check for bottom-right corner at y=22 (bottom edge)
            for x in 0..80 {
                if buffer[(x as u16, 22)].symbol() == "┘" {
                    found_bottom_right = true;
                    break;
                }
            }

            assert!(
                found_top_right,
                "no ┐ at right edge (x=79) for {num_tiles} tiles"
            );
            assert!(
                found_bottom_right,
                "no ┘ at bottom edge (y=22) for {num_tiles} tiles"
            );
        }
    }

    #[test]
    fn tiles_view_renders_no_session_header() {
        let rows = vec![
            row_with(1, "a1", "projx", "merged", "-"),
            row_with(2, "b1", "projy", "merged", "-"),
        ];
        let app = App::new(rows);

        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let text = buffer_text(&terminal);
        assert!(
            !text.contains("SESSION"),
            "SESSION header should not appear in Tiles view"
        );
        assert!(
            !text.contains("STATUS"),
            "STATUS header should not appear in Tiles view"
        );
    }

    #[test]
    fn drilled_view_replaces_grid_with_breadcrumb_list() {
        let rows = vec![
            row_with(1, "sess-aaa-1", "projx", "merged", "-"),
            row_with(2, "sess-bbb-1", "projy", "merged", "-"),
        ];
        let mut app = App::new(rows);
        app.handle_key(Key::Enter); // Enter drilled view

        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let text = buffer_text(&terminal);
        assert!(
            text.contains("tiles › projx"),
            "breadcrumb should show drilled project: {text}"
        );
        assert!(
            text.contains("SESSION"),
            "SESSION header should appear in drilled view"
        );
        assert!(
            text.contains("sess-aaa-1"),
            "drilled project's session should appear"
        );
        assert!(
            !text.contains("sess-bbb-1"),
            "other project's session should not appear"
        );
        assert!(
            !text.contains("projy"),
            "tile grid should be hidden in drilled view"
        );

        // Press 'h' to go back to Tiles view
        app.handle_key(Key::Char('h'));
        terminal.draw(|f| draw(f, &app)).unwrap();
        let text = buffer_text(&terminal);
        assert!(
            text.contains("projy"),
            "back in Tiles view, should see other projects"
        );
        assert!(
            !text.contains("SESSION"),
            "SESSION header should not appear after returning to Tiles view"
        );
    }

    #[test]
    fn tiles_view_with_tile_info_renders_ready_values() {
        let rows = vec![
            row_with(1, "a1", "projx", "unmerged", "-"),
            row_with(2, "b1", "projy", "merged", "-"),
        ];
        let mut app = App::new(rows);
        let mut info = std::collections::HashMap::new();
        info.insert(
            "projx".to_string(),
            crate::model::TileFields {
                ready: Some("3".to_string()),
                spend: Some("$4.20/24h".to_string()),
            },
        );
        app.set_tile_info(info);

        let backend = TestBackend::new(120, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let text = buffer_text(&terminal);
        assert!(
            text.contains("3 ready"),
            "projx tile should show '3 ready':\n{text}"
        );
        assert!(
            text.contains("- ready"),
            "projy tile should show '- ready':\n{text}"
        );
        assert!(
            text.contains("$4.20/24h spend"),
            "projx tile should show '$4.20/24h spend':\n{text}"
        );
        assert!(
            text.contains("- spend"),
            "projy tile should show '- spend':\n{text}"
        );
    }

    #[test]
    fn tile_renders_worktree_count_and_disk_size_with_age() {
        let mut app = App::new(vec![row_with(1, "a1", "projx", "-", "-")]);
        let mut info = std::collections::HashMap::new();
        info.insert(
            "projx".to_string(),
            crate::model::ProjectDisk {
                worktrees: Some(3),
                usage: Some(crate::disk::DiskUsage {
                    kib: 1536,
                    measured_at: 1000,
                }),
            },
        );
        app.set_disk_info(info);

        let backend = TestBackend::new(120, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw_at(f, &app, 1240)).unwrap();

        let text = buffer_text(&terminal);
        assert!(
            text.contains("3 wt  ~1.5M disk 4m ago"),
            "tile should show disk line:\n{text}"
        );
    }

    #[test]
    fn tile_without_disk_info_renders_placeholders() {
        let app = App::new(vec![row_with(1, "a1", "projx", "-", "-")]);
        let backend = TestBackend::new(120, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw_at(f, &app, 1240)).unwrap();

        let text = buffer_text(&terminal);
        assert!(
            text.contains("- wt  - disk"),
            "tile should show placeholders:\n{text}"
        );
    }

    #[test]
    fn tiles_view_renders_active_count() {
        let mut a1 = row_with(1, "a1", "projx", "-", "-");
        a1.phase = "working".to_string();
        let mut a2 = row_with(2, "a2", "projx", "-", "-");
        a2.phase = "working".to_string();
        let a3 = row_with(3, "a3", "projx", "-", "-");
        let b1 = row_with(4, "b1", "projy", "-", "-");

        let app = App::new(vec![a1, a2, a3, b1]);

        let backend = TestBackend::new(120, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let text = buffer_text(&terminal);
        assert!(
            text.contains("2 active"),
            "projx tile should show '2 active':\n{text}"
        );
        assert!(
            text.contains("0 active"),
            "projy tile should show '0 active':\n{text}"
        );
    }

    #[test]
    fn tiles_view_marks_blocked_projects() {
        let mut a1 = row_with(1, "a1", "projx", "-", "-");
        a1.phase = "blocked".to_string();
        let a2 = row_with(2, "a2", "projx", "-", "-");
        let b1 = row_with(3, "b1", "projy", "-", "-");

        let app = App::new(vec![a1, a2, b1]);

        let backend = TestBackend::new(120, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let text = buffer_text(&terminal);
        assert!(
            text.contains("[1 blocked]"),
            "projx tile should show '[1 blocked]':\n{text}"
        );
        assert_eq!(
            text.matches("blocked").count(),
            1,
            "only the projx tile should carry a blocked marker:\n{text}"
        );
    }

    /// Foreground color of the STATUS cell on the frame line showing `name`.
    fn merged_fg(row: SessionRow) -> Option<Color> {
        let name = row.display_name.clone();
        let mut terminal = Terminal::new(TestBackend::new(120, 10)).unwrap();
        terminal.draw(|f| draw(f, &flat_app(vec![row]))).unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height).find_map(|y| {
            let line: String = (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect();
            if !line.contains(&name) {
                return None;
            }
            let x = line.find("merged")?;
            buffer[(x as u16, y)].fg.into()
        })
    }

    /// Foreground color of the PHASE cell on the frame line showing `name`.
    fn phase_fg(row: SessionRow) -> Option<Color> {
        let name = row.display_name.clone();
        let mut terminal = Terminal::new(TestBackend::new(120, 10)).unwrap();
        terminal.draw(|f| draw(f, &flat_app(vec![row]))).unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height).find_map(|y| {
            let line: String = (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect();
            if !line.contains(&name) {
                return None;
            }
            let phase_word = if line.contains("blocked") {
                "blocked"
            } else {
                "started"
            };
            let x = line.find(phase_word)?;
            buffer[(x as u16, y)].fg.into()
        })
    }

    #[test]
    fn merged_status_is_green_only_without_phase() {
        let unphased = row(1, "s1", "merged");
        let mut phased = row(1, "s1", "merged");
        phased.phase = "started".to_string();

        assert_eq!(merged_fg(unphased), Some(Color::Green));
        assert_ne!(merged_fg(phased), Some(Color::Green));
    }

    /// Style of the first cell of `name` (the session name) and of its STATUS
    /// cell, on the frame line showing `name`.
    fn name_and_status_cells(
        terminal: &Terminal<TestBackend>,
        name: &str,
    ) -> (ratatui::buffer::Cell, ratatui::buffer::Cell) {
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .find_map(|y| {
                let line: String = (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect();
                let name_x = line.find(name)?;
                let status_x = line.find("merged")?;
                Some((
                    buffer[(name_x as u16, y)].clone(),
                    buffer[(status_x as u16, y)].clone(),
                ))
            })
            .expect("row for name must be on screen")
    }

    #[test]
    fn closing_row_is_struck_through_and_gray_in_flat_view() {
        let mut app = flat_app(vec![row(1, "alpha", "merged"), row(2, "beta", "merged")]);
        app.mark_closing("alpha".to_string());
        let mut terminal = Terminal::new(TestBackend::new(120, 10)).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let (name, status) = name_and_status_cells(&terminal, "alpha");
        for cell in [&name, &status] {
            assert!(cell.modifier.contains(Modifier::CROSSED_OUT));
            assert_eq!(cell.fg, Color::DarkGray);
        }

        let (name, status) = name_and_status_cells(&terminal, "beta");
        assert!(!name.modifier.contains(Modifier::CROSSED_OUT));
        assert_eq!(status.fg, Color::Green);
    }

    #[test]
    fn closing_row_is_struck_through_and_gray_in_drilled_view() {
        let mut app = App::new(vec![
            row_with(1, "sess-a1", "proj-a", "merged", "-"),
            row_with(2, "sess-a2", "proj-a", "merged", "-"),
        ]);
        app.handle_key(Key::Enter);
        app.mark_closing("sess-a2".to_string());
        let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let (name, _) = name_and_status_cells(&terminal, "sess-a2");
        assert!(name.modifier.contains(Modifier::CROSSED_OUT));
        assert_eq!(name.fg, Color::DarkGray);
        let (name, _) = name_and_status_cells(&terminal, "sess-a1");
        assert!(!name.modifier.contains(Modifier::CROSSED_OUT));
    }

    // --- usage header ---

    #[test]
    fn flat_view_renders_usage_line_under_help_when_set() {
        let rows = vec![row(1, "alpha", "merged")];
        let mut app = App::new(rows);
        app.handle_key(Key::Char('t')); // Tiles is the default; switch to flat
        app.set_usage(Some("claude 62% | opencode 3.1M tok".into()));

        let backend = TestBackend::new(120, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let line_0 = buffer_line(&terminal, 0);
        let line_1 = buffer_line(&terminal, 1);
        let line_2 = buffer_line(&terminal, 2);

        assert!(
            line_0.contains("NORMAL —"),
            "line 0 should contain help: {}",
            line_0
        );
        assert!(
            line_1.contains("claude 62% | opencode 3.1M tok"),
            "line 1 should contain usage: {}",
            line_1
        );
        assert!(
            line_2.contains("SESSION"),
            "line 2 should contain header: {}",
            line_2
        );
    }

    #[test]
    fn tiles_view_renders_usage_line_under_help_when_set() {
        let rows = vec![
            row_with(1, "a1", "projx", "merged", "-"),
            row_with(2, "b1", "projy", "merged", "-"),
        ];
        let mut app = App::new(rows);
        app.set_usage(Some("claude 62%".into()));

        let backend = TestBackend::new(120, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let line_0 = buffer_line(&terminal, 0);
        let line_1 = buffer_line(&terminal, 1);

        assert!(
            line_0.contains("TILES —"),
            "line 0 should contain tiles help: {}",
            line_0
        );
        assert!(
            line_1.contains("claude 62%"),
            "line 1 should contain usage: {}",
            line_1
        );
    }

    #[test]
    fn header_unchanged_when_usage_unset() {
        let rows = vec![row(1, "alpha", "merged")];
        let mut app = App::new(rows);
        app.handle_key(Key::Char('t')); // Tiles is the default; switch to flat, do not set usage

        let backend = TestBackend::new(120, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let line_0 = buffer_line(&terminal, 0);
        let line_1 = buffer_line(&terminal, 1);

        assert!(
            line_0.contains("NORMAL —"),
            "line 0 should contain help: {}",
            line_0
        );
        assert!(
            line_1.contains("SESSION"),
            "line 1 should contain header directly: {}",
            line_1
        );

        let text = buffer_text(&terminal);
        assert!(
            !text.contains("claude"),
            "usage text should not appear when unset"
        );
    }

    #[test]
    fn flat_view_renders_pr_column_when_any_row_has_pr() {
        let rows = vec![
            row_with_pr(1, "session-a", "proj", "merged", "-", "ci:fail"),
            row_with_pr(2, "session-b", "proj", "merged", "-", ""),
        ];
        let app = flat_app(rows);

        let backend = TestBackend::new(120, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let text = buffer_text(&terminal);
        assert!(
            text.contains("ci:fail"),
            "PR column must render pr value:\n{text}"
        );
        assert!(
            text.contains("STATUS  PR"),
            "header must contain PR:\n{text}"
        );
    }

    #[test]
    fn flat_view_omits_pr_column_when_no_row_has_pr() {
        let rows = vec![
            row_with(1, "session-a", "proj", "merged", "-"),
            row_with(2, "session-b", "proj", "merged", "-"),
        ];
        let app = flat_app(rows);

        let backend = TestBackend::new(120, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let text = buffer_text(&terminal);
        assert!(
            !text.contains("STATUS  PR"),
            "header must not contain PR when no pr is set:\n{text}"
        );
    }

    #[test]
    fn drilled_view_renders_pr_column_in_session_list() {
        let rows = vec![
            row_with_pr(1, "sess-aaa-1", "projx", "merged", "-", "ci:pass rev:1/1"),
            row_with(2, "sess-bbb-1", "projy", "merged", "-"),
        ];
        let mut app = App::new(rows);
        app.handle_key(Key::Enter); // Enter drilled view

        let backend = TestBackend::new(120, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let text = buffer_text(&terminal);
        assert!(
            text.contains("ci:pass rev:1/1"),
            "drilled view must show pr value in session list:\n{text}"
        );
        assert!(
            text.contains("sess-aaa-1"),
            "drilled view must show the session:\n{text}"
        );
    }

    #[test]
    fn flat_view_renders_age_column() {
        let mut rows = vec![row(1, "alpha", "merged")];
        rows[0].last_active = Some(1000 - 180);
        let app = flat_app(rows);

        let backend = TestBackend::new(120, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw_at(f, &app, 1000)).unwrap();

        let text = buffer_text(&terminal);
        assert!(text.contains("AGE"), "AGE header must be present:\n{text}");
        assert!(text.contains("3m"), "age value must be present:\n{text}");
    }

    #[test]
    fn age_column_renders_red_when_stale() {
        let mut rows = vec![row(1, "alpha", "merged")];
        rows[0].last_active = Some(10_000 - 3600);
        let app = flat_app(rows);

        let backend = TestBackend::new(120, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw_at(f, &app, 10_000)).unwrap();

        let age_cell = first_row_age_cell(&terminal);
        assert_eq!(
            age_cell.symbol(),
            "1",
            "stale age (1h0m) should start with '1'"
        );
        assert_eq!(
            age_cell.style().fg,
            Some(Color::Red),
            "stale age should be red"
        );
    }

    #[test]
    fn age_column_renders_uncolored_when_fresh() {
        let mut rows = vec![row(1, "alpha", "merged")];
        rows[0].last_active = Some(1000 - 180);
        let app = flat_app(rows);

        let backend = TestBackend::new(120, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw_at(f, &app, 1000)).unwrap();

        let age_cell = first_row_age_cell(&terminal);
        assert_eq!(
            age_cell.symbol(),
            "3",
            "fresh age (3m) should start with '3'"
        );
        assert_ne!(
            age_cell.style().fg,
            Some(Color::Red),
            "fresh age should not be red"
        );
    }

    #[test]
    fn blocked_phase_cell_is_red() {
        let mut blocked_row = row_with(1, "s1", "p1", "-", "-");
        blocked_row.phase = "blocked".to_string();

        let mut started_row = row_with(1, "s1", "p1", "-", "-");
        started_row.phase = "started".to_string();

        assert_eq!(phase_fg(blocked_row), Some(Color::Red));
        assert_ne!(phase_fg(started_row), Some(Color::Red));
    }

    #[test]
    fn status_message_replaces_normal_mode_prompt() {
        let rows = vec![row(1, "alpha", "merged")];
        let mut app = App::new(rows);
        app.set_status_message("pr: some error".to_string());

        let backend = TestBackend::new(120, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let text = buffer_text(&terminal);
        assert!(text.contains("pr: some error"));
        assert!(
            !text.contains("[N] session >"),
            "normal prompt should not render"
        );
    }

    #[test]
    fn tiles_help_line_lists_search_key() {
        assert_eq!(
            TILES_HELP,
            "TILES — h/l:project | /:search | enter:open | r:refresh | t:flat | g:root | q/esc:quit"
        );
    }

    #[test]
    fn tile_search_shows_search_help_and_prompt_with_text() {
        let rows = vec![row_with(1, "a1", "projx", "merged", "-")];
        let mut app = App::new(rows);
        app.handle_key(Key::Char('/'));
        app.handle_key(Key::Char('a'));
        app.handle_key(Key::Char('b'));
        app.handle_key(Key::Char('c'));

        let backend = TestBackend::new(120, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let text = buffer_text(&terminal);
        assert!(
            text.contains("SEARCH — type to find a project | ←/→:move | enter:open | esc:cancel"),
            "search help line missing:\n{text}"
        );
        assert!(
            text.contains("[/] search > abc"),
            "search prompt missing:\n{text}"
        );
    }

    #[test]
    fn tile_search_hides_tiles_whose_project_does_not_match() {
        let rows = vec![
            row_with(1, "a1", "projx", "merged", "-"),
            row_with(2, "b1", "projy", "merged", "-"),
            row_with(3, "c1", "projz", "merged", "-"),
        ];
        let mut app = App::new(rows);
        app.handle_key(Key::Char('/'));
        app.handle_key(Key::Char('p'));
        app.handle_key(Key::Char('z'));

        let backend = TestBackend::new(120, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();

        let text = buffer_text(&terminal);
        assert!(text.contains("projz"), "matching tile missing:\n{text}");
        assert!(!text.contains("projx"), "non-matching tile shown:\n{text}");
        assert!(!text.contains("projy"), "non-matching tile shown:\n{text}");
    }

    // --- sessionless worktree rows ---

    fn worktree(path: &str, missing: bool) -> crate::worktree::LinkedWorktree {
        crate::worktree::LinkedWorktree {
            path: std::path::PathBuf::from(path),
            repo: std::path::PathBuf::from("/repo/proj-a"),
            missing,
        }
    }

    fn app_with_worktrees() -> App {
        let mut app = App::new(vec![row_with(1, "sess-a1", "proj-a", "merged", "-")]);
        let mut info = std::collections::HashMap::new();
        info.insert(
            "proj-a".to_string(),
            vec![
                worktree("/wt/clean-one", false),
                worktree("/wt/gone-two", true),
            ],
        );
        app.set_worktrees(info);
        app.handle_key(Key::Enter);
        app
    }

    fn draw_text(app: &App) -> (Terminal<TestBackend>, String) {
        let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
        terminal.draw(|f| draw(f, app)).unwrap();
        let text = buffer_text(&terminal);
        (terminal, text)
    }

    fn cell_of(terminal: &Terminal<TestBackend>, needle: &str) -> ratatui::buffer::Cell {
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .find_map(|y| {
                let line: String = (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect();
                let x = line.find(needle)?;
                Some(buffer[(x as u16, y)].clone())
            })
            .expect("text must be on screen")
    }

    #[test]
    fn worktree_rows_render_after_session_rows_dimmed() {
        let app = app_with_worktrees();
        let (terminal, text) = draw_text(&app);

        let lines: Vec<&str> = text.lines().collect();
        let line_of = |needle: &str| {
            lines
                .iter()
                .position(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("{needle} missing:\n{text}"))
        };
        assert!(line_of("sess-a1") < line_of("clean-one"));
        assert!(line_of("clean-one") < line_of("gone-two"));
        assert!(lines[line_of("clean-one")].contains("[no session]  /wt/clean-one"));
        assert!(lines[line_of("gone-two")].contains("[missing]  /wt/gone-two"));

        let cell = cell_of(&terminal, "clean-one");
        assert_eq!(cell.fg, Color::DarkGray);
        assert!(!cell.modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn selected_worktree_row_is_reversed() {
        let mut app = app_with_worktrees();
        app.handle_key(Key::Char('j'));
        let (terminal, _) = draw_text(&app);
        let cell = cell_of(&terminal, "clean-one");
        assert!(cell.modifier.contains(Modifier::REVERSED));
        assert_eq!(cell.fg, Color::DarkGray);
    }

    #[test]
    fn removing_worktree_row_is_crossed_out() {
        let mut app = app_with_worktrees();
        app.mark_removing(std::path::PathBuf::from("/wt/gone-two"));
        let (terminal, _) = draw_text(&app);
        assert!(cell_of(&terminal, "gone-two")
            .modifier
            .contains(Modifier::CROSSED_OUT));
        assert!(!cell_of(&terminal, "clean-one")
            .modifier
            .contains(Modifier::CROSSED_OUT));
    }

    #[test]
    fn force_remove_popup_explains_git_refusal_and_keys() {
        let mut app = app_with_worktrees();
        app.handle_key(Key::Char('j'));
        app.mark_refused(
            std::path::PathBuf::from("/wt/clean-one"),
            "'/wt/clean-one' contains modified or untracked files, use --force to delete it"
                .to_string(),
        );
        let (_, text) = draw_text(&app);
        assert!(
            !text.contains("[Y] Delete anyway"),
            "no popup before x:\n{text}"
        );

        app.handle_key(Key::Char('x'));
        let (_, text) = draw_text(&app);
        assert!(text.contains("Worktree has changes"), "{text}");
        assert!(
            text.contains("contains modified or untracked files"),
            "{text}"
        );
        assert!(text.contains("[Y] Delete anyway"), "{text}");
        assert!(text.contains("[N] Cancel"), "{text}");
        assert!(text.contains(FORCE_REMOVE_HELP), "{text}");

        app.handle_key(Key::Char('n'));
        let (_, text) = draw_text(&app);
        assert!(!text.contains("[Y] Delete anyway"), "{text}");
    }

    #[test]
    fn force_remove_prompt_renders() {
        let mut app = app_with_worktrees();
        app.handle_key(Key::Char('j'));
        app.mark_refused(
            std::path::PathBuf::from("/wt/clean-one"),
            "has changes".to_string(),
        );
        app.handle_key(Key::Char('x'));
        let (_, text) = draw_text(&app);
        assert!(
            text.contains("Force delete worktree 'clean-one'?") && text.contains("has changes"),
            "{text}"
        );
        app.handle_key(Key::Esc);
        app.mark_refused(std::path::PathBuf::from("/wt/clean-one"), String::new());
        app.handle_key(Key::Char('x'));
        let (_, text) = draw_text(&app);
        assert!(
            text.contains("Force delete worktree 'clean-one'?"),
            "{text}"
        );
    }
}
