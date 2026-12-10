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
                .map(|s| format!("({})", s.trim()))
                .unwrap_or_else(|| "(detached)".to_string())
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
    diff_scroll: usize,
    diff_cursor: usize,
    /// Revealed new-side line numbers per (path, staged).
    expansions: HashMap<(String, bool), BTreeSet<usize>>,
    diff_viewport_height: usize,
    use_delta: bool,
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

fn parse_status_char(c: char) -> FileStatus {
    match c {
        'M' => FileStatus::Modified,
        'A' => FileStatus::Added,
        'D' => FileStatus::Deleted,
        'R' => FileStatus::Renamed,
        _ => FileStatus::Modified,
    }
}

/// Parse `git diff --stat` output to extract per-file +/- counts.
fn parse_diff_stat(stat_output: &str) -> std::collections::HashMap<String, (i32, i32)> {
    let mut map = std::collections::HashMap::new();
    for line in stat_output.lines() {
        let parts: Vec<&str> = line.splitn(2, '|').collect();
        if parts.len() != 2 {
            continue;
        }
        let path = parts[0].trim().to_string();
        let right = parts[1].trim();
        let tokens: Vec<&str> = right.split_whitespace().collect();
        if tokens.is_empty() {
            continue;
        }
        if let Ok(total) = tokens[0].parse::<i32>() {
            let markers = if tokens.len() > 1 { tokens[1] } else { "" };
            let plus = markers.chars().filter(|&c| c == '+').count() as i32;
            let minus = markers.chars().filter(|&c| c == '-').count() as i32;
            let (added, removed) = if plus + minus > 0 {
                let a = (total as f64 * plus as f64 / (plus + minus) as f64).round() as i32;
                (a, total - a)
            } else {
                (0, 0)
            };
            map.insert(path, (added, removed));
        }
    }
    map
}

fn fetch_git_state() -> GitState {
    let mut state = GitState::default();

    // Staged files
    let staged_stat = run_git(&["diff", "--cached", "--stat"]).unwrap_or_default();
    let staged_stat_map = parse_diff_stat(&staged_stat);

    if let Some(output) = run_git(&["diff", "--cached", "--name-status"]) {
        for line in output.lines() {
            if line.is_empty() {
                continue;
            }
            let status_char = line.chars().next().unwrap_or(' ');
            let path = line[1..].trim().to_string();
            if path.is_empty() {
                continue;
            }
            let (added, removed) = staged_stat_map.get(&path).copied().unwrap_or((0, 0));
            state.staged.push(ChangedFile {
                path,
                status: parse_status_char(status_char),
                staged: true,
                added,
                removed,
            });
        }
    }

    // Unstaged files
    let unstaged_stat = run_git(&["diff", "--stat"]).unwrap_or_default();
    let unstaged_stat_map = parse_diff_stat(&unstaged_stat);

    if let Some(output) = run_git(&["diff", "--name-status"]) {
        for line in output.lines() {
            if line.is_empty() {
                continue;
            }
            let status_char = line.chars().next().unwrap_or(' ');
            let path = line[1..].trim().to_string();
            if path.is_empty() {
                continue;
            }
            let (added, removed) = unstaged_stat_map.get(&path).copied().unwrap_or((0, 0));
            state.unstaged.push(ChangedFile {
                path,
                status: parse_status_char(status_char),
                staged: false,
                added,
                removed,
            });
        }
    }

    // Untracked files
    if let Some(output) = run_git(&["ls-files", "--others", "--exclude-standard"]) {
        for line in output.lines() {
            let path = line.trim().to_string();
            if path.is_empty() {
                continue;
            }
            state.untracked.push(ChangedFile {
                path,
                status: FileStatus::Untracked,
                staged: false,
                added: 0,
                removed: 0,
            });
        }
    }

    state
}

fn delta_available() -> bool {
    Command::new("delta")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn render_diff(app: &App, file: &ChangedFile) -> Vec<diff::DiffRow> {
    let empty = BTreeSet::new();
    let revealed = app
        .expansions
        .get(&(file.path.clone(), file.staged))
        .unwrap_or(&empty);
    let untracked = file.status == FileStatus::Untracked;
    diff::render(&file.path, file.staged, untracked, app.use_delta, revealed)
}

// ---------------------------------------------------------------------------
// UI helpers
// ---------------------------------------------------------------------------

fn status_style(status: &FileStatus) -> Style {
    match status {
        FileStatus::Modified => Style::default().fg(Color::Yellow),
        FileStatus::Added => Style::default().fg(Color::Green),
        FileStatus::Deleted => Style::default().fg(Color::Red),
        FileStatus::Renamed => Style::default().fg(Color::Cyan),
        FileStatus::Untracked => Style::default().fg(Color::Magenta),
    }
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

fn build_title(branch: &str, state: &GitState) -> Line<'static> {
    let mut spans = vec![
        Span::raw(" drift  "),
        Span::styled(
            branch.to_string(),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
    ];

    let staged = state.staged.len();
    let unstaged = state.unstaged.len();
    let untracked = state.untracked.len();

    if staged > 0 || unstaged > 0 || untracked > 0 {
        spans.push(Span::raw("  "));
        if staged > 0 {
            spans.push(Span::styled(
                format!("+{staged}"),
                Style::default().fg(Color::Green),
            ));
            spans.push(Span::raw(" "));
        }
        if unstaged > 0 {
            spans.push(Span::styled(
                format!("!{unstaged}"),
                Style::default().fg(Color::Yellow),
            ));
            spans.push(Span::raw(" "));
        }
        if untracked > 0 {
            spans.push(Span::styled(
                format!("?{untracked}"),
                Style::default().fg(Color::Magenta),
            ));
            spans.push(Span::raw(" "));
        }
    } else {
        spans.push(Span::raw(" "));
    }

    Line::from(spans)
}

fn build_list_items(state: &GitState) -> Vec<ListItem<'static>> {
    let mut items: Vec<ListItem<'static>> = Vec::new();

    let make_header = |label: &str, color: Color| {
        ListItem::new(Line::from(Span::styled(
            format!("── {} ", label),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )))
    };

    if !state.staged.is_empty() {
        items.push(make_header("Staged", Color::Green));
        for f in &state.staged {
            items.push(build_file_item(f));
        }
    }

    if !state.unstaged.is_empty() {
        items.push(make_header("Unstaged", Color::Yellow));
        for f in &state.unstaged {
            items.push(build_file_item(f));
        }
    }

    if !state.untracked.is_empty() {
        items.push(make_header("Untracked", Color::Magenta));
        for f in &state.untracked {
            items.push(build_file_item(f));
        }
    }

    if items.is_empty() {
        items.push(ListItem::new(Line::from(Span::styled(
            "  No changes detected",
            Style::default().fg(Color::DarkGray),
        ))));
    }

    items
}

fn build_file_item(f: &ChangedFile) -> ListItem<'static> {
    let sc = status_char(&f.status);
    let style = status_style(&f.status);

    let mut spans = vec![
        Span::styled(format!(" {} ", sc), style),
        Span::styled(f.path.clone(), Style::default()),
    ];

    if f.added > 0 || f.removed > 0 {
        spans.push(Span::styled(
            format!("  +{} -{}", f.added, f.removed),
            Style::default().fg(Color::DarkGray),
        ));
    }

    ListItem::new(Line::from(spans))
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

const TITLE_BG: Color = Color::Rgb(32, 32, 44);
const GAP_BG: Color = Color::Rgb(24, 28, 40);
const CURSOR_BG: Color = Color::Rgb(44, 48, 66);
const ACCENT: Color = Color::Rgb(122, 162, 247);

fn gap_line(lo: usize, hi: usize, context: &str, bar: diff::Bar, selected: bool) -> Line<'static> {
    let n = hi - lo;
    let noun = if n == 1 { "line" } else { "lines" };
    let dim = Style::default().fg(Color::DarkGray);
    let arrow_style = if selected {
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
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
        let key = Style::default().fg(ACCENT).add_modifier(Modifier::BOLD);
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
    let bg = if selected { CURSOR_BG } else { GAP_BG };
    Line::from(spans).style(Style::default().bg(bg))
}

fn draw(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>, app: &mut App) -> io::Result<()> {
    terminal.draw(|frame| {
        let size = frame.area();
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Min(0)])
            .split(size);

        match app.view {
            AppView::List => {
                let title_para = Paragraph::new(build_title(&app.branch, &app.git_state))
                    .style(Style::default().bg(TITLE_BG));
                frame.render_widget(title_para, chunks[0]);

                let items = build_list_items(&app.git_state);
                let list = List::new(items)
                    .highlight_symbol("› ")
                    .highlight_style(Style::default().add_modifier(Modifier::BOLD));
                frame.render_stateful_widget(list, chunks[1], &mut app.list_state);
            }

            AppView::Diff => {
                let title = app
                    .list_state
                    .selected()
                    .and_then(|vi| visual_to_file_index(&app.git_state, vi))
                    .and_then(|fi| app.git_state.file_at_index(fi))
                    .map(|f| format!(" {} ", f.path))
                    .unwrap_or_else(|| " diff ".to_string());

                let title_para = Paragraph::new(title).style(Style::default().bg(TITLE_BG));
                frame.render_widget(title_para, chunks[0]);

                let view_h = chunks[1].height as usize;
                app.diff_viewport_height = view_h.max(1);
                scroll_to_cursor(app);

                let diff_text: Vec<Line<'static>> = app
                    .diff_rows
                    .iter()
                    .enumerate()
                    .skip(app.diff_scroll)
                    .take(view_h)
                    .map(|(i, row)| {
                        let selected = i == app.diff_cursor;
                        let line = match row {
                            diff::DiffRow::Gap {
                                lo,
                                hi,
                                context,
                                bar,
                            } => gap_line(*lo, *hi, context, *bar, selected),
                            diff::DiffRow::Line(l) => {
                                let l = l.clone();
                                if selected {
                                    l.patch_style(Style::default().bg(CURSOR_BG))
                                } else {
                                    l
                                }
                            }
                        };
                        let gutter = if selected {
                            Span::styled("▎", Style::default().fg(ACCENT))
                        } else {
                            Span::raw(" ")
                        };
                        let mut spans = vec![gutter];
                        let style = line.style;
                        spans.extend(line.spans);
                        Line::from(spans).style(style)
                    })
                    .collect();

                let para = Paragraph::new(diff_text);
                frame.render_widget(para, chunks[1]);

                // Scrollbar
                let content_len = app.diff_rows.len();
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

fn open_editor(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    path: &str,
) -> io::Result<()> {
    let editor = std::env::var("EDITOR").ok();
    let fallbacks = ["nvim", "vim", "vi"];

    // Build candidate list: $EDITOR first, then fallbacks (deduped)
    let mut candidates: Vec<&str> = Vec::new();
    if let Some(ref e) = editor {
        candidates.push(e.as_str());
    }
    for fb in &fallbacks {
        if !candidates.contains(fb) {
            candidates.push(fb);
        }
    }

    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        DisableMouseCapture,
        LeaveAlternateScreen
    )?;

    let mut launched = false;
    for candidate in candidates {
        if let Ok(status) = Command::new(candidate).arg(path).status() {
            let _ = status; // exit code is the editor's business
            launched = true;
            break;
        }
    }

    enable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        EnterAlternateScreen,
        EnableMouseCapture
    )?;
    terminal.clear()?;

    if !launched {
        // Nothing we can do — silently continue; user will see drift again
    }

    Ok(())
}

fn main() -> io::Result<()> {
    let repo_root = run_git(&["rev-parse", "--show-toplevel"])
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| {
            eprintln!("drift: not a git repository");
            std::process::exit(1);
        });

    let git_dir = run_git(&["rev-parse", "--git-dir"]).map(|s| s.trim().to_string());

    let _ = std::env::set_current_dir(&repo_root);

    enable_raw_mode()?;
    let mut out = stdout();
    execute!(out, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(out);
    let mut terminal = Terminal::new(backend)?;

    let git_state = fetch_git_state();
    let branch = fetch_branch();
    let initial_selection = first_file_visual(&git_state);
    let use_delta = delta_available();

    let mut app = App {
        git_state,
        branch,
        list_state: ListState::default().with_selected(initial_selection),
        view: AppView::List,
        diff_rows: Vec::new(),
        diff_scroll: 0,
        diff_cursor: 0,
        expansions: HashMap::new(),
        diff_viewport_height: 24,
        use_delta,
    };

    // FS watcher sends on a channel; key events are polled directly in the main loop
    let (fs_tx, fs_rx) = mpsc::channel::<()>();
    let mut watcher: RecommendedWatcher =
        notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res {
                match ev.kind {
                    EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) => {
                        let _ = fs_tx.send(());
                    }
                    _ => {}
                }
            }
        })
        .expect("failed to create watcher");

    watcher
        .watch(Path::new(&repo_root), RecursiveMode::Recursive)
        .unwrap_or_else(|e| eprintln!("watcher error: {e}"));

    // For worktrees the gitdir lives outside the repo root (e.g. .git/worktrees/<name>
    // inside the main repo), so watch it separately to catch HEAD changes there too.
    if let Some(ref gd) = git_dir {
        let gd_path = Path::new(gd);
        if !gd_path.starts_with(&repo_root) {
            watcher
                .watch(gd_path, RecursiveMode::Recursive)
                .unwrap_or_else(|e| eprintln!("watcher error (git-dir): {e}"));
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
    match found {
        Some(fi) => {
            let vi = file_to_visual_index(&app.git_state, fi);
            app.list_state.select(Some(vi));
        }
        None => {
            // The file is gone: select the nearest remaining file, and leave a
            // diff that no longer exists.
            app.list_state
                .select(nearest_file_row(&app.git_state, previous_row.unwrap_or(0)));
            if current.is_some() {
                app.view = AppView::List;
            }
        }
    }

    // Refresh diff content if in diff view
    if matches!(app.view, AppView::Diff)
        && let Some(vi) = app.list_state.selected()
        && let Some(fi) = visual_to_file_index(&app.git_state, vi)
        && let Some(file) = app.git_state.file_at_index(fi)
    {
        let file = file.clone();
        let on_gap = app.diff_rows.get(app.diff_cursor).and_then(|r| r.gap());
        let bar = app.diff_rows.get(app.diff_cursor).and_then(|r| r.bar());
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
            let half = (app.diff_viewport_height / 2).max(1);
            let full = app.diff_viewport_height.max(1);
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

                KeyCode::Char('u') if ctrl => page_diff(app, -(half as isize)),
                KeyCode::Char('d') if ctrl => page_diff(app, half as isize),
                KeyCode::Char('b') if ctrl => page_diff(app, -(full as isize)),
                KeyCode::Char('f') if ctrl => page_diff(app, full as isize),
                KeyCode::PageUp => page_diff(app, -(full as isize)),
                KeyCode::PageDown => page_diff(app, full as isize),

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

fn move_cursor(app: &mut App, delta: i32) {
    let vlen = visual_len(&app.git_state);
    if vlen == 0 {
        return;
    }
    let current = app.list_state.selected().unwrap_or(0) as i32;
    let mut next = (current + delta).clamp(0, (vlen as i32) - 1);

    // Skip header rows in the direction of movement
    let mut attempts = 0;
    while visual_to_file_index(&app.git_state, next as usize).is_none() && attempts < vlen {
        next = (next + delta.signum()).clamp(0, (vlen as i32) - 1);
        attempts += 1;
    }

    // If we still landed on a header (e.g. clamped at boundary), don't move
    if visual_to_file_index(&app.git_state, next as usize).is_some() {
        app.list_state.select(Some(next as usize));
    }
}

fn first_gap_or_change(rows: &[diff::DiffRow]) -> usize {
    rows.iter().position(|r| r.gap().is_some()).unwrap_or(0)
}

fn clamp_diff_position(app: &mut App) {
    let last = app.diff_rows.len().saturating_sub(1);
    app.diff_cursor = app.diff_cursor.min(last);
    app.diff_scroll = app.diff_scroll.min(last);
}

/// Adjusts the viewport so the cursor stays visible.
fn scroll_to_cursor(app: &mut App) {
    let h = app.diff_viewport_height.max(1);
    let max_scroll = app.diff_rows.len().saturating_sub(h);
    if app.diff_cursor < app.diff_scroll {
        app.diff_scroll = app.diff_cursor;
    } else if app.diff_cursor >= app.diff_scroll + h {
        app.diff_scroll = app.diff_cursor + 1 - h;
    }
    app.diff_scroll = app.diff_scroll.min(max_scroll);
}

fn expand_at_cursor(app: &mut App, dir: diff::ExpandDir) {
    let Some((lo, hi)) = app.diff_rows.get(app.diff_cursor).and_then(|r| r.gap()) else {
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

/// Moves cursor and viewport together, like a pager.
fn page_diff(app: &mut App, delta: isize) {
    let last = app.diff_rows.len().saturating_sub(1);
    let step = delta.unsigned_abs();
    if delta < 0 {
        app.diff_cursor = app.diff_cursor.saturating_sub(step);
        app.diff_scroll = app.diff_scroll.saturating_sub(step);
    } else {
        app.diff_cursor = (app.diff_cursor + step).min(last);
        app.diff_scroll += step;
    }
}

/// Expands the bar under the cursor in its own direction (↓, ↑ or all).
fn expand_bar_at_cursor(app: &mut App) {
    if let Some(bar) = app.diff_rows.get(app.diff_cursor).and_then(|r| r.bar()) {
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
                let idx = app.diff_scroll + row;
                if idx < app.diff_rows.len() {
                    app.diff_cursor = idx;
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
