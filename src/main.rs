//! drift: a terminal view of a git repository's changes that keeps up as they happen.

mod diff;

use std::collections::{BTreeSet, HashMap};
use std::io::{self, stdout};
use std::path::Path;
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyModifiers,
    MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    List, ListItem, ListState, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
};

mod status;
mod theme;
mod watch;
mod wrap;
use status::fetch_git_state;

// ---------------------------------------------------------------------------
// Domain types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum FileStatus {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
}

#[derive(Debug, Clone)]
struct ChangedFile {
    path: String,
    status: FileStatus,
    staged: bool,
    added: i32,
    removed: i32,
}

#[derive(Debug, Clone, Default)]
struct GitState {
    staged: Vec<ChangedFile>,
    unstaged: Vec<ChangedFile>,
    untracked: Vec<ChangedFile>,
}

fn fetch_branch() -> String {
    run_git(&["branch", "--show-current"])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            run_git(&["rev-parse", "--short", "HEAD"])
                .map_or_else(|| "(detached)".to_string(), |s| format!("({})", s.trim()))
        })
}

impl GitState {
    fn all_files(&self) -> Vec<&ChangedFile> {
        self.staged
            .iter()
            .chain(self.unstaged.iter())
            .chain(self.untracked.iter())
            .collect()
    }

    fn file_at_index(&self, idx: usize) -> Option<&ChangedFile> {
        self.all_files().into_iter().nth(idx)
    }

    /// Finds the entry for `path` in the given section, or failing that in any
    /// section (a file that was just staged moves from Unstaged to Staged).
    fn find_index(&self, path: &str, staged: bool) -> Option<usize> {
        let files = self.all_files();
        files
            .iter()
            .position(|f| f.path == path && f.staged == staged)
            .or_else(|| files.iter().position(|f| f.path == path))
    }
}

enum AppView {
    List,
    Diff,
}

struct App {
    git_state: GitState,
    branch: String,
    list_state: ListState,
    view: AppView,
    diff_rows: Vec<diff::DiffRow>,
    /// First screen row shown, counting wrapped rows.
    diff_scroll: usize,
    diff_cursor: usize,
    /// Screen row each diff row starts at, plus the total at the end; set by
    /// `draw` for the current width.
    diff_offsets: Vec<usize>,
    /// Wrap long diff lines instead of cutting them off.
    wrap: bool,
    /// Revealed new-side line numbers per (path, staged).
    expansions: HashMap<(String, bool), BTreeSet<usize>>,
    diff_viewport_height: usize,
    /// Set when the file watcher could not start, so changes won't auto-refresh.
    watch_error: Option<String>,
}

// ---------------------------------------------------------------------------
// Git helpers
// ---------------------------------------------------------------------------

pub(crate) fn run_git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if output.status.success() {
        Some(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        None
    }
}

fn render_diff(app: &App, file: &ChangedFile) -> Vec<diff::DiffRow> {
    let empty = BTreeSet::new();
    let revealed = app
        .expansions
        .get(&(file.path.clone(), file.staged))
        .unwrap_or(&empty);
    let untracked = file.status == FileStatus::Untracked;
    diff::render(&file.path, file.staged, untracked, revealed)
}

// ---------------------------------------------------------------------------
// UI helpers
// ---------------------------------------------------------------------------

fn status_style(status: &FileStatus) -> Style {
    let t = theme::current();
    Style::default().fg(match status {
        FileStatus::Modified => t.modified,
        FileStatus::Added => t.added,
        FileStatus::Deleted => t.removed,
        FileStatus::Renamed => t.renamed,
        FileStatus::Untracked => t.untracked,
    })
}

fn status_char(status: &FileStatus) -> &'static str {
    match status {
        FileStatus::Modified => "M",
        FileStatus::Added => "A",
        FileStatus::Deleted => "D",
        FileStatus::Renamed => "R",
        FileStatus::Untracked => "?",
    }
}

/// ` drift  <branch>`: the start of the title bar in both views.
fn title_prefix(branch: &str) -> Vec<Span<'static>> {
    let t = theme::current();
    vec![
        Span::styled(" drift  ", Style::default().fg(t.text)),
        Span::styled(
            branch.to_string(),
            Style::default().fg(t.branch).add_modifier(Modifier::BOLD),
        ),
    ]
}

fn build_title(branch: &str, state: &GitState, watch_error: Option<&str>) -> Line<'static> {
    let t = theme::current();
    let mut spans = title_prefix(branch);

    let staged = state.staged.len();
    let unstaged = state.unstaged.len();
    let untracked = state.untracked.len();

    if staged > 0 || unstaged > 0 || untracked > 0 {
        spans.push(Span::raw("  "));
        if staged > 0 {
            spans.push(Span::styled(
                format!("+{staged}"),
                Style::default().fg(t.added),
            ));
            spans.push(Span::raw(" "));
        }
        if unstaged > 0 {
            spans.push(Span::styled(
                format!("!{unstaged}"),
                Style::default().fg(t.modified),
            ));
            spans.push(Span::raw(" "));
        }
        if untracked > 0 {
            spans.push(Span::styled(
                format!("?{untracked}"),
                Style::default().fg(t.untracked),
            ));
            spans.push(Span::raw(" "));
        }
    } else {
        spans.push(Span::raw(" "));
    }

    if let Some(err) = watch_error {
        spans.push(Span::styled(
            format!(" auto-refresh off: {err} "),
            Style::default().fg(t.error),
        ));
    }

    Line::from(spans)
}

/// The diff view's title: the list's title prefix, then the file as the list
/// shows it.
fn build_diff_title(branch: &str, file: Option<&ChangedFile>) -> Line<'static> {
    let mut spans = title_prefix(branch);
    spans.push(Span::raw("  "));
    if let Some(f) = file {
        spans.extend(file_spans(f, true));
    }
    Line::from(spans)
}

fn build_list_lines(state: &GitState) -> Vec<Line<'static>> {
    let t = theme::current();
    let mut items: Vec<Line<'static>> = Vec::new();

    let make_header = |label: &str, color: Color| {
        Line::from(Span::styled(
            format!("── {label} "),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ))
    };

    if !state.staged.is_empty() {
        items.push(make_header("Staged", t.added));
        for f in &state.staged {
            items.push(build_file_item(f));
        }
    }

    if !state.unstaged.is_empty() {
        items.push(make_header("Unstaged", t.modified));
        for f in &state.unstaged {
            items.push(build_file_item(f));
        }
    }

    if !state.untracked.is_empty() {
        items.push(make_header("Untracked", t.untracked));
        for f in &state.untracked {
            items.push(build_file_item(f));
        }
    }

    if items.is_empty() {
        items.push(Line::from(Span::styled(
            "  No changes detected",
            Style::default().fg(t.dim),
        )));
    }

    items
}

fn build_file_item(f: &ChangedFile) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    spans.extend(file_spans(f, false));
    Line::from(spans)
}

/// Status letter, path and line counts: one file as both views show it.
fn file_spans(f: &ChangedFile, bold: bool) -> Vec<Span<'static>> {
    let t = theme::current();
    let mut path_style = Style::default().fg(t.text);
    if bold {
        path_style = path_style.add_modifier(Modifier::BOLD);
    }
    let mut spans = vec![
        Span::styled(
            format!("{} ", status_char(&f.status)),
            status_style(&f.status),
        ),
        Span::styled(f.path.clone(), path_style),
    ];
    if f.added > 0 || f.removed > 0 {
        spans.push(Span::styled(
            format!("  +{} -{}", f.added, f.removed),
            Style::default().fg(t.dim),
        ));
    }
    spans
}

/// Returns None if the visual index points at a section header.
fn visual_to_file_index(state: &GitState, visual: usize) -> Option<usize> {
    let mut vi = 0usize;
    let mut fi = 0usize;

    if !state.staged.is_empty() {
        if vi == visual {
            return None;
        }
        vi += 1;
        for _ in &state.staged {
            if vi == visual {
                return Some(fi);
            }
            vi += 1;
            fi += 1;
        }
    }

    if !state.unstaged.is_empty() {
        if vi == visual {
            return None;
        }
        vi += 1;
        for _ in &state.unstaged {
            if vi == visual {
                return Some(fi);
            }
            vi += 1;
            fi += 1;
        }
    }

    if !state.untracked.is_empty() {
        if vi == visual {
            return None;
        }
        vi += 1;
        for _ in &state.untracked {
            if vi == visual {
                return Some(fi);
            }
            vi += 1;
            fi += 1;
        }
    }

    None
}

fn visual_len(state: &GitState) -> usize {
    let mut count = 0;
    if !state.staged.is_empty() {
        count += 1 + state.staged.len();
    }
    if !state.unstaged.is_empty() {
        count += 1 + state.unstaged.len();
    }
    if !state.untracked.is_empty() {
        count += 1 + state.untracked.len();
    }
    if count == 0 { 1 } else { count }
}

/// Convert file index to visual row index.
fn file_to_visual_index(state: &GitState, fi: usize) -> usize {
    let mut vi = 0usize;
    let mut cur_fi = 0usize;

    if !state.staged.is_empty() {
        vi += 1;
        for _ in &state.staged {
            if cur_fi == fi {
                return vi;
            }
            vi += 1;
            cur_fi += 1;
        }
    }

    if !state.unstaged.is_empty() {
        vi += 1;
        for _ in &state.unstaged {
            if cur_fi == fi {
                return vi;
            }
            vi += 1;
            cur_fi += 1;
        }
    }

    if !state.untracked.is_empty() {
        vi += 1;
        for _ in &state.untracked {
            if cur_fi == fi {
                return vi;
            }
            vi += 1;
            cur_fi += 1;
        }
    }

    vi
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

fn gap_line(lo: usize, hi: usize, context: &str, bar: diff::Bar, selected: bool) -> Line<'static> {
    let n = hi - lo;
    let noun = if n == 1 { "line" } else { "lines" };
    let t = theme::current();
    let dim = Style::default().fg(t.dim);
    let arrow_style = if selected {
        Style::default().fg(t.accent).add_modifier(Modifier::BOLD)
    } else {
        dim
    };
    let arrow = match bar {
        diff::Bar::Down => "↓",
        diff::Bar::Up => "↑",
        diff::Bar::Single => "⋯",
    };
    let mut spans = vec![
        Span::styled(format!("  {arrow} "), arrow_style),
        Span::styled(format!("{n} hidden {noun} ({lo}–{})", hi - 1), dim),
    ];
    if selected {
        let key = Style::default().fg(t.accent).add_modifier(Modifier::BOLD);
        let step = diff::EXPAND_STEP;
        match bar {
            diff::Bar::Down | diff::Bar::Up => {
                spans.push(Span::styled("    ⏎", key));
                spans.push(Span::styled(format!(" {arrow}{step}  "), dim));
                spans.push(Span::styled("a", key));
                spans.push(Span::styled(" all", dim));
            }
            diff::Bar::Single => {
                spans.push(Span::styled("    ⏎", key));
                spans.push(Span::styled(" expand", dim));
            }
        }
    }
    // Function context goes last so a long signature never pushes the hints off-screen.
    if !context.is_empty() {
        spans.push(Span::styled(format!("    {context}"), dim));
    }
    Line::from(spans).style(Style::default().bg(t.gap_bg))
}

/// Marks the row under the cursor: the theme's cursor background (added and
/// removed lines keep their color, in its cursor variant), or, for themes
/// without one, the row's text in reverse video.
fn cursor_line(line: Line<'static>) -> Line<'static> {
    let t = theme::current();
    match t.cursor_bg {
        Some(bg) => {
            let spans: Vec<Span<'static>> = line
                .spans
                .into_iter()
                .map(|mut s| {
                    s.style.bg = t.cursor_variant(s.style.bg);
                    s
                })
                .collect();
            Line::from(spans).style(line.style.bg(bg))
        }
        None => Line::from(
            line.spans
                .into_iter()
                .map(|s| Span::raw(s.content))
                .collect::<Vec<_>>(),
        )
        .style(Style::default().add_modifier(Modifier::REVERSED)),
    }
}

/// One screen row, the same in the list and the diff: a cursor mark in the
/// gutter, the cursor treatment, and padding so backgrounds span the row.
fn screen_row(line: Line<'static>, selected: bool, width: usize) -> Line<'static> {
    let line = if selected { cursor_line(line) } else { line };
    let gutter = if selected {
        Span::styled("▎", Style::default().fg(theme::current().accent))
    } else {
        Span::raw(" ")
    };
    let mut spans = vec![gutter];
    let style = line.style;
    spans.extend(line.spans);
    let mut row = Line::from(spans).style(style);
    let used = row.width();
    if used < width {
        row.spans.push(Span::raw(" ".repeat(width - used)));
    }
    row
}

/// Screen rows of one diff row, wrapped to `wrap_width` columns if set.
fn diff_row_lines(
    row: &diff::DiffRow,
    selected: bool,
    wrap_width: Option<usize>,
) -> Vec<Line<'static>> {
    match row {
        diff::DiffRow::Gap {
            lo,
            hi,
            context,
            bar,
        } => vec![gap_line(*lo, *hi, context, *bar, selected)],
        diff::DiffRow::Line { line, indent } => match wrap_width {
            Some(w) => wrap::wrap(line, *indent, w),
            None => vec![line.clone()],
        },
    }
}

/// Screen row each of `rows` starts at, plus the total row count at the end.
fn diff_offsets(rows: &[diff::DiffRow], wrap_width: Option<usize>) -> Vec<usize> {
    let mut offsets = Vec::with_capacity(rows.len() + 1);
    let mut at = 0;
    offsets.push(at);
    for row in rows {
        at += match (row, wrap_width) {
            (diff::DiffRow::Line { line, indent }, Some(w)) => wrap::height(line, *indent, w),
            _ => 1,
        };
        offsets.push(at);
    }
    offsets
}

/// The diff row shown on screen row `screen_row`, given [`diff_offsets`].
fn row_at(offsets: &[usize], screen_row: usize) -> usize {
    let last = offsets.len().saturating_sub(2);
    offsets
        .partition_point(|&o| o <= screen_row)
        .saturating_sub(1)
        .min(last)
}

fn draw(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>, app: &mut App) -> io::Result<()> {
    let t = theme::current();
    terminal.draw(|frame| {
        let size = frame.area();
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Min(0)])
            .split(size);

        match app.view {
            AppView::List => {
                let title_para = Paragraph::new(build_title(
                    &app.branch,
                    &app.git_state,
                    app.watch_error.as_deref(),
                ))
                .style(Style::default().bg(t.title_bg));
                frame.render_widget(title_para, chunks[0]);

                let width = chunks[1].width as usize;
                let selected = app.list_state.selected();
                let items: Vec<ListItem<'static>> = build_list_lines(&app.git_state)
                    .into_iter()
                    .enumerate()
                    .map(|(i, l)| ListItem::new(screen_row(l, selected == Some(i), width)))
                    .collect();
                frame.render_stateful_widget(List::new(items), chunks[1], &mut app.list_state);
            }

            AppView::Diff => {
                let file = app
                    .list_state
                    .selected()
                    .and_then(|vi| visual_to_file_index(&app.git_state, vi))
                    .and_then(|fi| app.git_state.file_at_index(fi));
                let title = build_diff_title(&app.branch, file);

                let title_para = Paragraph::new(title).style(Style::default().bg(t.title_bg));
                frame.render_widget(title_para, chunks[0]);

                let view_h = chunks[1].height as usize;
                let width = chunks[1].width as usize;
                app.diff_viewport_height = view_h.max(1);
                // Leave room for the cursor mark and the scrollbar.
                let wrap_width = app.wrap.then(|| width.saturating_sub(2));
                app.diff_offsets = diff_offsets(&app.diff_rows, wrap_width);
                scroll_to_cursor(app);

                let first = row_at(&app.diff_offsets, app.diff_scroll);
                let skip = app.diff_scroll - app.diff_offsets[first];
                let cursor = app.diff_cursor;
                let diff_text: Vec<Line<'static>> = app.diff_rows[first..]
                    .iter()
                    .zip(first..)
                    .flat_map(|(row, i)| {
                        let selected = i == cursor;
                        diff_row_lines(row, selected, wrap_width)
                            .into_iter()
                            .map(move |line| screen_row(line, selected, width))
                    })
                    .skip(skip)
                    .take(view_h)
                    .collect();

                let para = Paragraph::new(diff_text);
                frame.render_widget(para, chunks[1]);

                // Scrollbar
                let content_len = app.diff_offsets.last().copied().unwrap_or(0);
                if content_len > view_h {
                    let mut sb_state = ScrollbarState::new(content_len.saturating_sub(view_h))
                        .position(app.diff_scroll);
                    let sb = Scrollbar::new(ScrollbarOrientation::VerticalRight);
                    frame.render_stateful_widget(sb, chunks[1], &mut sb_state);
                }
            }
        }
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Editor
// ---------------------------------------------------------------------------

/// Runs `$EDITOR` the way git does: through the shell, so values with
/// arguments such as `code --wait` work. Falls back to nvim, vim and vi.
fn open_editor(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    path: &str,
) -> io::Result<()> {
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        DisableMouseCapture,
        LeaveAlternateScreen
    )?;

    let from_env = std::env::var("EDITOR")
        .ok()
        .filter(|e| !e.trim().is_empty())
        .and_then(|editor| {
            Command::new("sh")
                .arg("-c")
                .arg(format!("{editor} \"$@\""))
                .arg("sh")
                .arg(path)
                .status()
                .ok()
        })
        // 127: the shell could not find the editor.
        .is_some_and(|status| status.code() != Some(127));

    if !from_env {
        for candidate in ["nvim", "vim", "vi"] {
            // Exit code is the editor's business; only a failed spawn moves on.
            if Command::new(candidate).arg(path).status().is_ok() {
                break;
            }
        }
    }

    enable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        EnterAlternateScreen,
        EnableMouseCapture
    )?;
    terminal.clear()?;

    Ok(())
}

const USAGE: &str = "usage: drift [--theme <name>] [--list-themes]

Options:
  --theme <name>   color theme (also $DRIFT_THEME); default: auto, which
                   picks light or dark to match the terminal
  --list-themes    print the available themes and exit
  -h, --help       print this help and exit";

/// Picks the theme from `--theme`, then `$DRIFT_THEME`, then the default.
/// Exits on bad arguments or an unknown theme name.
fn parse_args() -> theme::Theme {
    let fail = |msg: String| -> ! {
        eprintln!("drift: {msg}");
        std::process::exit(2);
    };
    let mut from_arg = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            "--list-themes" => {
                for name in theme::names() {
                    println!("{name}");
                }
                std::process::exit(0);
            }
            "--theme" => match args.next() {
                Some(name) => from_arg = Some(name),
                None => fail("--theme needs a name".into()),
            },
            _ => match arg.strip_prefix("--theme=") {
                Some(name) => from_arg = Some(name.to_string()),
                None => fail(format!("unknown argument '{arg}'\n\n{USAGE}")),
            },
        }
    }
    let (name, source) = match from_arg {
        Some(name) => (name, "--theme"),
        None => match std::env::var("DRIFT_THEME") {
            Ok(name) if !name.trim().is_empty() => (name, "DRIFT_THEME"),
            _ => return theme::detect(),
        },
    };
    theme::by_name(&name).unwrap_or_else(|| {
        fail(format!(
            "unknown theme '{name}' (from {source}); available: {}",
            theme::names().join(", ")
        ))
    })
}

fn main() -> io::Result<()> {
    theme::init(parse_args());

    let Some(repo_root) = run_git(&["rev-parse", "--show-toplevel"]).map(|s| s.trim().to_string())
    else {
        eprintln!("drift: not a git repository");
        std::process::exit(1);
    };

    let git_dir = run_git(&["rev-parse", "--absolute-git-dir"]).map(|s| s.trim().to_string());

    let _ = std::env::set_current_dir(&repo_root);

    enable_raw_mode()?;
    let mut out = stdout();
    execute!(out, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(out);
    let mut terminal = Terminal::new(backend)?;

    let git_state = fetch_git_state();
    let branch = fetch_branch();
    let initial_selection = first_file_visual(&git_state);

    let mut app = App {
        git_state,
        branch,
        list_state: ListState::default().with_selected(initial_selection),
        view: AppView::List,
        diff_rows: Vec::new(),
        diff_scroll: 0,
        diff_cursor: 0,
        diff_offsets: vec![0],
        wrap: true,
        expansions: HashMap::new(),
        diff_viewport_height: 24,
        watch_error: None,
    };

    // FS watcher sends on a channel; key events are polled directly in the main loop
    let (fs_tx, fs_rx) = mpsc::channel::<()>();
    let ignore = std::sync::Arc::new(watch::IgnoreFilter::new(Path::new(&repo_root)));
    let watcher_ignore = ignore.clone();
    let mut watcher: RecommendedWatcher =
        notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res {
                match ev.kind {
                    EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                        if watcher_ignore.is_relevant(&ev.paths) =>
                    {
                        let _ = fs_tx.send(());
                    }
                    _ => {}
                }
            }
        })
        .expect("failed to create watcher");

    // Writing to stderr would draw over the TUI, so report failures in the title bar.
    // On macOS this fails when fseventsd has reached its system-wide client limit.
    if let Err(e) = watcher.watch(Path::new(&repo_root), RecursiveMode::Recursive) {
        app.watch_error = Some(e.to_string());
    }

    // For worktrees the gitdir lives outside the repo root (e.g. .git/worktrees/<name>
    // inside the main repo), so watch it separately to catch HEAD changes there too.
    if let Some(ref gd) = git_dir {
        let gd_path = Path::new(gd);
        if !gd_path.starts_with(&repo_root)
            && let Err(e) = watcher.watch(gd_path, RecursiveMode::Recursive)
        {
            app.watch_error.get_or_insert_with(|| e.to_string());
        }
    }

    let mut pending_refresh = false;
    let mut last_refresh = std::time::Instant::now();

    draw(&mut terminal, &mut app)?;

    loop {
        // Drain all pending FS events
        if fs_rx.try_recv().is_ok() {
            while fs_rx.try_recv().is_ok() {}
            pending_refresh = true;
        }

        if pending_refresh && last_refresh.elapsed() > Duration::from_millis(300) {
            pending_refresh = false;
            last_refresh = std::time::Instant::now();
            // .gitignore may have changed, or a new ignored directory appeared.
            ignore.reload();
            refresh_state(&mut app);
            draw(&mut terminal, &mut app)?;
        }

        // Poll for input; short timeout so FS events stay responsive
        if event::poll(Duration::from_millis(50))? {
            let action = match event::read() {
                Ok(Event::Key(key)) => handle_key(&mut app, key),
                Ok(Event::Mouse(mouse)) => handle_mouse(&mut app, mouse),
                Ok(Event::Resize(..)) => KeyAction::None,
                _ => continue,
            };
            match action {
                KeyAction::Quit => break,
                KeyAction::OpenEditor(path) => {
                    open_editor(&mut terminal, &path)?;
                    draw(&mut terminal, &mut app)?;
                }
                KeyAction::GitAdd(path) => {
                    let _ = Command::new("git")
                        .args(["add", &path])
                        .current_dir(&repo_root)
                        .status();
                }
                KeyAction::None => {
                    draw(&mut terminal, &mut app)?;
                }
            }
        }
    }

    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        DisableMouseCapture,
        LeaveAlternateScreen
    )?;
    terminal.show_cursor()?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// The file row closest to `row`, preferring rows above it.
fn nearest_file_row(state: &GitState, row: usize) -> Option<usize> {
    let last = visual_len(state).saturating_sub(1);
    let row = row.min(last);
    (0..=row)
        .rev()
        .chain(row + 1..=last)
        .find(|&vi| visual_to_file_index(state, vi).is_some())
}

fn first_file_visual(state: &GitState) -> Option<usize> {
    if state.staged.is_empty() && state.unstaged.is_empty() && state.untracked.is_empty() {
        return None;
    }
    // First file row is always visual index 1 (after the first section header)
    Some(1)
}

fn refresh_state(app: &mut App) {
    let current = selected_file(app).map(|f| (f.path.clone(), f.staged));
    let previous_row = app.list_state.selected();

    app.git_state = fetch_git_state();
    app.branch = fetch_branch();

    // Keep the cursor on the same file (same section if possible).
    let found = current
        .as_ref()
        .and_then(|(path, staged)| app.git_state.find_index(path, *staged));
    if let Some(fi) = found {
        let vi = file_to_visual_index(&app.git_state, fi);
        app.list_state.select(Some(vi));
    } else {
        // The file is gone: select the nearest remaining file, and leave a
        // diff that no longer exists.
        app.list_state
            .select(nearest_file_row(&app.git_state, previous_row.unwrap_or(0)));
        if current.is_some() {
            app.view = AppView::List;
        }
    }

    // Refresh diff content if in diff view
    if matches!(app.view, AppView::Diff)
        && let Some(vi) = app.list_state.selected()
        && let Some(fi) = visual_to_file_index(&app.git_state, vi)
        && let Some(file) = app.git_state.file_at_index(fi)
    {
        let file = file.clone();
        let on_gap = app
            .diff_rows
            .get(app.diff_cursor)
            .and_then(diff::DiffRow::gap);
        let bar = app
            .diff_rows
            .get(app.diff_cursor)
            .and_then(diff::DiffRow::bar);
        app.diff_rows = render_diff(app, &file);
        // Keep the cursor on the gap it was on, if that gap still overlaps.
        if let Some((lo, hi)) = on_gap
            && let Some(i) = find_bar(&app.diff_rows, bar, |l, h| l < hi && h > lo)
        {
            app.diff_cursor = i;
        }
        clamp_diff_position(app);
    }
}

enum KeyAction {
    Quit,
    OpenEditor(String),
    GitAdd(String),
    None,
}

fn handle_key(app: &mut App, key: KeyEvent) -> KeyAction {
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return KeyAction::Quit;
    }

    match app.view {
        AppView::List => match key.code {
            KeyCode::Char('q') => return KeyAction::Quit,

            KeyCode::Up | KeyCode::Char('k') => move_cursor(app, -1),
            KeyCode::Down | KeyCode::Char('j') => move_cursor(app, 1),

            KeyCode::Enter => open_diff(app),

            KeyCode::Char('e') => {
                if let Some(file) = selected_file(app) {
                    return KeyAction::OpenEditor(file.path.clone());
                }
            }

            KeyCode::Char('a') => {
                if let Some(file) = selected_file(app) {
                    return KeyAction::GitAdd(file.path.clone());
                }
            }

            _ => {}
        },

        AppView::Diff => {
            let last = app.diff_rows.len().saturating_sub(1);
            let half = (app.diff_viewport_height / 2).max(1).cast_signed();
            let full = app.diff_viewport_height.max(1).cast_signed();
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

            // Page moves shift both cursor and viewport, like a pager.
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    app.view = AppView::List;
                }

                KeyCode::Up | KeyCode::Char('k') => {
                    app.diff_cursor = app.diff_cursor.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    app.diff_cursor = (app.diff_cursor + 1).min(last);
                }

                KeyCode::Char('u') if ctrl => page_diff(app, -half),
                KeyCode::Char('d') if ctrl => page_diff(app, half),
                KeyCode::Char('b') if ctrl => page_diff(app, -full),
                KeyCode::Char('f') if ctrl => page_diff(app, full),
                KeyCode::PageUp => page_diff(app, -full),
                KeyCode::PageDown => page_diff(app, full),

                KeyCode::Char('g') => app.diff_cursor = 0,
                KeyCode::Char('G') => app.diff_cursor = last,

                // Jump between collapsed regions
                KeyCode::Char(']') => {
                    if let Some(i) = (app.diff_cursor + 1..app.diff_rows.len())
                        .find(|&i| app.diff_rows[i].gap().is_some())
                    {
                        app.diff_cursor = i;
                    }
                }
                KeyCode::Char('[') => {
                    if let Some(i) = (0..app.diff_cursor)
                        .rev()
                        .find(|&i| app.diff_rows[i].gap().is_some())
                    {
                        app.diff_cursor = i;
                    }
                }

                // Expand the collapsed region under the cursor
                KeyCode::Enter | KeyCode::Char(' ') => expand_bar_at_cursor(app),
                KeyCode::Char('a') => expand_at_cursor(app, diff::ExpandDir::All),
                KeyCode::Char('J') => expand_at_cursor(app, diff::ExpandDir::Down),
                KeyCode::Char('K') => expand_at_cursor(app, diff::ExpandDir::Up),

                // Collapse everything back to git's default context
                KeyCode::Char('x') => {
                    if let Some(file) = selected_file(app).cloned() {
                        app.expansions.remove(&(file.path.clone(), file.staged));
                        app.diff_rows = render_diff(app, &file);
                        clamp_diff_position(app);
                    }
                }

                KeyCode::Char('w') => app.wrap = !app.wrap,

                KeyCode::Char('e') => {
                    if let Some(file) = selected_file(app) {
                        return KeyAction::OpenEditor(file.path.clone());
                    }
                }

                _ => {}
            }
        }
    }

    KeyAction::None
}

fn selected_file(app: &App) -> Option<&ChangedFile> {
    let vi = app.list_state.selected()?;
    let fi = visual_to_file_index(&app.git_state, vi)?;
    app.git_state.file_at_index(fi)
}

fn move_cursor(app: &mut App, delta: isize) {
    let vlen = visual_len(&app.git_state);
    if vlen == 0 {
        return;
    }
    let step = |row: usize, by: isize| row.saturating_add_signed(by).min(vlen - 1);
    let mut next = step(app.list_state.selected().unwrap_or(0), delta);

    // Skip header rows in the direction of movement
    let mut attempts = 0;
    while visual_to_file_index(&app.git_state, next).is_none() && attempts < vlen {
        next = step(next, delta.signum());
        attempts += 1;
    }

    // If we still landed on a header (e.g. clamped at boundary), don't move
    if visual_to_file_index(&app.git_state, next).is_some() {
        app.list_state.select(Some(next));
    }
}

fn first_gap_or_change(rows: &[diff::DiffRow]) -> usize {
    rows.iter().position(|r| r.gap().is_some()).unwrap_or(0)
}

/// Keeps the cursor on a row; `draw` brings the viewport back in range.
fn clamp_diff_position(app: &mut App) {
    let last = app.diff_rows.len().saturating_sub(1);
    app.diff_cursor = app.diff_cursor.min(last);
}

/// Adjusts the viewport so the cursor's row is visible, or, if it is taller
/// than the viewport, its start.
fn scroll_to_cursor(app: &mut App) {
    let h = app.diff_viewport_height.max(1);
    let offsets = &app.diff_offsets;
    let total = offsets.last().copied().unwrap_or(0);
    let top = offsets.get(app.diff_cursor).copied().unwrap_or(0);
    let bottom = offsets.get(app.diff_cursor + 1).copied().unwrap_or(top + 1);
    if top < app.diff_scroll {
        app.diff_scroll = top;
    } else if bottom > app.diff_scroll + h {
        app.diff_scroll = (bottom - h).min(top);
    }
    app.diff_scroll = app.diff_scroll.min(total.saturating_sub(h));
}

fn expand_at_cursor(app: &mut App, dir: diff::ExpandDir) {
    let Some((lo, hi)) = app
        .diff_rows
        .get(app.diff_cursor)
        .and_then(diff::DiffRow::gap)
    else {
        return;
    };
    let bar = app.diff_rows[app.diff_cursor].bar();
    let Some(file) = selected_file(app).cloned() else {
        return;
    };
    let revealed = app
        .expansions
        .entry((file.path.clone(), file.staged))
        .or_default();
    diff::expand(revealed, lo, hi, dir);
    app.diff_rows = render_diff(app, &file);

    // Follow what's left of the same gap; otherwise stay put (now on revealed lines).
    if let Some(i) = find_bar(&app.diff_rows, bar, |l, h| l >= lo && h <= hi) {
        app.diff_cursor = i;
    }
    clamp_diff_position(app);
}

/// Finds a gap bar matching `pred`, preferring one of the same kind as `bar`.
fn find_bar(
    rows: &[diff::DiffRow],
    bar: Option<diff::Bar>,
    pred: impl Fn(usize, usize) -> bool,
) -> Option<usize> {
    let matches = |r: &diff::DiffRow| r.gap().is_some_and(|(l, h)| pred(l, h));
    rows.iter()
        .position(|r| matches(r) && r.bar() == bar)
        .or_else(|| rows.iter().position(matches))
}

fn open_diff(app: &mut App) {
    if let Some(file) = selected_file(app).cloned() {
        app.diff_rows = render_diff(app, &file);
        app.diff_scroll = 0;
        app.diff_cursor = first_gap_or_change(&app.diff_rows);
        app.view = AppView::Diff;
    }
}

/// Moves cursor and viewport together by `delta` screen rows, like a pager.
fn page_diff(app: &mut App, delta: isize) {
    let last = app.diff_rows.len().saturating_sub(1);
    let top = app.diff_offsets.get(app.diff_cursor).copied().unwrap_or(0);
    let target = row_at(&app.diff_offsets, top.saturating_add_signed(delta));
    app.diff_cursor = if delta > 0 {
        // Step off a wrapped row taller than `delta`, or the viewport would
        // snap back to it.
        target.max(app.diff_cursor + 1).min(last)
    } else {
        target
    };
    app.diff_scroll = app.diff_scroll.saturating_add_signed(delta);
}

/// Expands the bar under the cursor in its own direction (↓, ↑ or all).
fn expand_bar_at_cursor(app: &mut App) {
    if let Some(bar) = app
        .diff_rows
        .get(app.diff_cursor)
        .and_then(diff::DiffRow::bar)
    {
        expand_at_cursor(app, bar.default_dir());
    }
}

/// Lines scrolled per mouse wheel notch in the diff view.
const WHEEL_STEP: isize = 3;

fn handle_mouse(app: &mut App, mouse: MouseEvent) -> KeyAction {
    // Row 0 is the title bar; content starts at row 1.
    let content_row = (mouse.row as usize).checked_sub(1);
    match app.view {
        AppView::List => match mouse.kind {
            MouseEventKind::ScrollDown => move_cursor(app, 1),
            MouseEventKind::ScrollUp => move_cursor(app, -1),
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(row) = content_row else {
                    return KeyAction::None;
                };
                let visual = app.list_state.offset() + row;
                if visual_to_file_index(&app.git_state, visual).is_some() {
                    // Click selects; clicking the selected file opens it.
                    if app.list_state.selected() == Some(visual) {
                        open_diff(app);
                    } else {
                        app.list_state.select(Some(visual));
                    }
                }
            }
            _ => {}
        },
        AppView::Diff => match mouse.kind {
            MouseEventKind::ScrollDown => page_diff(app, WHEEL_STEP),
            MouseEventKind::ScrollUp => page_diff(app, -WHEEL_STEP),
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(row) = content_row else {
                    return KeyAction::None;
                };
                let screen_row = app.diff_scroll + row;
                if screen_row < app.diff_offsets.last().copied().unwrap_or(0) {
                    app.diff_cursor = row_at(&app.diff_offsets, screen_row);
                    expand_bar_at_cursor(app);
                }
            }
            _ => {}
        },
    }
    KeyAction::None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, staged: bool) -> ChangedFile {
        ChangedFile {
            path: path.to_string(),
            status: FileStatus::Modified,
            staged,
            added: 0,
            removed: 0,
        }
    }

    #[test]
    fn find_index_prefers_same_section() {
        // a.rs is partially staged: it appears in both sections.
        let state = GitState {
            staged: vec![file("a.rs", true)],
            unstaged: vec![file("b.rs", false), file("a.rs", false)],
            untracked: vec![],
        };
        assert_eq!(state.find_index("a.rs", false), Some(2));
        assert_eq!(state.find_index("a.rs", true), Some(0));
        // Fully staged since: falls back to the other section.
        assert_eq!(state.find_index("b.rs", true), Some(1));
        assert_eq!(state.find_index("gone.rs", false), None);
    }

    #[test]
    fn row_at_maps_screen_rows_to_wrapped_rows() {
        // Rows of height 1, 3 and 2.
        let offsets = [0, 1, 4, 6];
        let rows: Vec<usize> = (0..8).map(|r| row_at(&offsets, r)).collect();
        assert_eq!(rows, vec![0, 1, 1, 1, 2, 2, 2, 2]);
        assert_eq!(row_at(&[0], 3), 0);
    }

    #[test]
    fn nearest_file_row_skips_headers() {
        // Rows: 0 Staged, 1 s.rs, 2 Unstaged, 3 u.rs
        let state = GitState {
            staged: vec![file("s.rs", true)],
            unstaged: vec![file("u.rs", false)],
            untracked: vec![],
        };
        assert_eq!(nearest_file_row(&state, 4), Some(3));
        assert_eq!(nearest_file_row(&state, 2), Some(1));
        assert_eq!(nearest_file_row(&state, 0), Some(1));
        assert_eq!(nearest_file_row(&GitState::default(), 3), None);
    }
}
