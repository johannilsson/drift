//! drift: a terminal view of a git repository's changes that keeps up as they happen.

mod clipboard;
mod comment;
mod diff;

use std::collections::{BTreeSet, HashMap};
use std::io::{self, Write, stdout};
use std::ops::Range;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    List, ListItem, ListState, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
};
use ratatui::{Frame, Terminal};
use serde::{Deserialize, Serialize};

mod status;
mod theme;
mod watch;
mod wrap;
use comment::{Comment, Draft, Remark};
use status::fetch_git_state;

// ---------------------------------------------------------------------------
// Domain types
// ---------------------------------------------------------------------------

/// Where the list shows a file. A partially staged file is in two sections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
enum Section {
    Staged,
    Unstaged,
    Untracked,
}

impl Section {
    /// In the order the list shows them.
    const ALL: [Section; 3] = [Section::Staged, Section::Unstaged, Section::Untracked];

    fn label(self) -> &'static str {
        match self {
            Section::Staged => "Staged",
            Section::Unstaged => "Unstaged",
            Section::Untracked => "Untracked",
        }
    }

    /// Stands before the section's file count in the title bar.
    fn count_mark(self) -> char {
        match self {
            Section::Staged => '+',
            Section::Unstaged => '!',
            Section::Untracked => '?',
        }
    }

    fn color(self) -> Color {
        let t = theme::current();
        match self {
            Section::Staged => t.added,
            Section::Unstaged => t.modified,
            Section::Untracked => t.untracked,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum EditKind {
    Modified,
    Added,
    Deleted,
    Renamed,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct LineCounts {
    added: u32,
    removed: u32,
}

/// What git reports about a tracked file's change.
#[derive(Debug, Clone, Copy)]
struct Edit {
    kind: EditKind,
    lines: LineCounts,
}

#[derive(Debug, Clone, Copy)]
enum Change {
    Staged(Edit),
    Unstaged(Edit),
    Untracked,
}

#[derive(Debug, Clone)]
struct ChangedFile {
    path: String,
    change: Change,
}

/// Names one entry of the list, also after git's state was read again.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct FileId {
    path: String,
    section: Section,
}

impl ChangedFile {
    fn section(&self) -> Section {
        match self.change {
            Change::Staged(_) => Section::Staged,
            Change::Unstaged(_) => Section::Unstaged,
            Change::Untracked => Section::Untracked,
        }
    }

    fn id(&self) -> FileId {
        FileId {
            path: self.path.clone(),
            section: self.section(),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct GitState {
    files: Vec<ChangedFile>,
}

/// One row of the file list.
#[derive(Clone, Copy)]
enum ListRow<'a> {
    Header(Section),
    File(&'a ChangedFile),
}

impl<'a> ListRow<'a> {
    fn file(self) -> Option<&'a ChangedFile> {
        match self {
            ListRow::Header(_) => None,
            ListRow::File(file) => Some(file),
        }
    }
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
    fn in_section(&self, section: Section) -> impl Iterator<Item = &ChangedFile> {
        self.files.iter().filter(move |f| f.section() == section)
    }

    /// The list's rows: each section that has files, under its header.
    fn rows(&self) -> Vec<ListRow<'_>> {
        let mut rows = Vec::new();
        for section in Section::ALL {
            let mut files = self.in_section(section).map(ListRow::File).peekable();
            if files.peek().is_some() {
                rows.push(ListRow::Header(section));
                rows.extend(files);
            }
        }
        rows
    }

    /// `None` if there is a section header on `row`, or nothing.
    fn file_at_row(&self, row: usize) -> Option<&ChangedFile> {
        self.rows().get(row)?.file()
    }

    /// Finds the row of a file, or failing that of its path in any section (a
    /// file that was just staged moves from Unstaged to Staged).
    fn find_row(&self, id: &FileId) -> Option<usize> {
        let rows = self.rows();
        let find = |wanted: &dyn Fn(&ChangedFile) -> bool| {
            rows.iter().position(|row| row.file().is_some_and(wanted))
        };
        find(&|f| f.path == id.path && f.section() == id.section)
            .or_else(|| find(&|f| f.path == id.path))
    }

    /// The file whose diff shows what belongs to `id`, found like [`Self::find_row`].
    fn shown_file(&self, id: &FileId) -> Option<&ChangedFile> {
        self.file_at_row(self.find_row(id)?)
    }

    /// The comments that show in a file's diff.
    fn comments_on<'a>(
        &self,
        file: &ChangedFile,
        comments: &'a [Comment],
    ) -> impl Iterator<Item = &'a Comment> {
        let id = file.id();
        comments.iter().filter(move |c| {
            // Looking the file up is slow, so rule out other paths first.
            c.file.path == id.path && self.shown_file(&c.file).is_some_and(|f| f.id() == id)
        })
    }
}

/// Revealed new-side line numbers of each file's diff.
type Expansions = HashMap<FileId, BTreeSet<usize>>;

/// Whether long diff lines are wrapped or cut off.
#[derive(Clone, Copy, PartialEq)]
enum LongLines {
    Wrap,
    Cut,
}

impl LongLines {
    fn toggled(self) -> Self {
        match self {
            LongLines::Wrap => LongLines::Cut,
            LongLines::Cut => LongLines::Wrap,
        }
    }
}

/// The open diff, which is that of the file selected in the list.
struct DiffView {
    rows: Vec<diff::DiffRow>,
    /// The row under the cursor.
    cursor: usize,
    /// First screen row shown, counting wrapped rows.
    scroll: usize,
    /// Where the rows are on screen; set by `draw` for the current width.
    offsets: RowOffsets,
    /// Set by `draw`.
    viewport_height: usize,
}

/// What came of a command, for the title bar.
enum Notice {
    Done(String),
    Failed(String),
}

enum AppView {
    List,
    Diff(DiffView),
}

struct App {
    git_state: GitState,
    branch: String,
    list_state: ListState,
    view: AppView,
    long_lines: LongLines,
    expansions: Expansions,
    comments: Vec<Comment>,
    comment_store: comment::Store,
    /// Shown until the next key.
    notice: Option<Notice>,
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

/// The rows of a file's diff, with its comments and the `draft` being written.
fn render_diff(app: &App, file: &ChangedFile, draft: Option<Draft>) -> Vec<diff::DiffRow> {
    let none = BTreeSet::new();
    let revealed = app.expansions.get(&file.id()).unwrap_or(&none);
    let edited = draft.as_ref().and_then(|d| d.replaces.clone());
    // A draft goes last, so that it is right under what was there already.
    let remarks = app
        .git_state
        .comments_on(file, &app.comments)
        .filter(|c| Some(*c) != edited.as_ref())
        .cloned()
        .map(Remark::Comment)
        .chain(draft.map(Remark::Draft))
        .collect();
    diff::render(file, revealed, remarks)
}

/// Renders the open diff again, with `draft` in it.
fn rerender(app: &mut App, draft: Option<Draft>) {
    if let Some(file) = selected_file(app) {
        let rows = render_diff(app, file, draft);
        if let AppView::Diff(view) = &mut app.view {
            view.set_rows(rows);
        }
    }
}

// ---------------------------------------------------------------------------
// UI helpers
// ---------------------------------------------------------------------------

/// The colored letter in front of a file's path.
fn status_mark(change: Change) -> Span<'static> {
    let t = theme::current();
    let (letter, color) = match change {
        Change::Staged(edit) | Change::Unstaged(edit) => match edit.kind {
            EditKind::Modified => ("M ", t.modified),
            EditKind::Added => ("A ", t.added),
            EditKind::Deleted => ("D ", t.removed),
            EditKind::Renamed => ("R ", t.renamed),
        },
        Change::Untracked => ("? ", t.untracked),
    };
    Span::styled(letter, Style::default().fg(color))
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

/// How many comments there are, as the list and both titles show it.
fn comment_count(n: usize) -> Option<Span<'static>> {
    let style = Style::default().fg(theme::current().accent);
    (n > 0).then(|| Span::styled(format!("  {}", comment::count_label(n)), style))
}

fn notice_span(notice: &Notice) -> Span<'static> {
    let t = theme::current();
    let (text, color) = match notice {
        Notice::Done(text) => (text, t.added),
        Notice::Failed(text) => (text, t.error),
    };
    Span::styled(format!("   {text}"), Style::default().fg(color))
}

fn build_title(app: &App) -> Line<'static> {
    let t = theme::current();
    let state = &app.git_state;
    let mut spans = title_prefix(&app.branch);

    spans.push(Span::raw(if state.files.is_empty() { " " } else { "  " }));
    for section in Section::ALL {
        let count = state.in_section(section).count();
        if count > 0 {
            spans.push(Span::styled(
                format!("{}{count}", section.count_mark()),
                Style::default().fg(section.color()),
            ));
            spans.push(Span::raw(" "));
        }
    }

    // All of them, also those on files that are no longer in the list.
    spans.extend(comment_count(app.comments.len()));

    if let Some(err) = &app.watch_error {
        spans.push(Span::styled(
            format!(" auto-refresh off: {err} "),
            Style::default().fg(t.error),
        ));
    }

    Line::from(spans)
}

/// The diff view's title: the list's title prefix, then the file as the list
/// shows it.
fn build_diff_title(app: &App) -> Line<'static> {
    let mut spans = title_prefix(&app.branch);
    spans.push(Span::raw("  "));
    if let Some(f) = selected_file(app) {
        let comments = app.git_state.comments_on(f, &app.comments).count();
        spans.extend(file_spans(f, Modifier::BOLD, comments));
    }
    Line::from(spans)
}

fn build_list_lines(state: &GitState, comments: &[Comment]) -> Vec<Line<'static>> {
    let rows = state.rows();
    if rows.is_empty() {
        let dim = Style::default().fg(theme::current().dim);
        return vec![Line::from(Span::styled("  No changes detected", dim))];
    }
    rows.into_iter()
        .map(|row| match row {
            ListRow::Header(section) => Line::from(Span::styled(
                format!("── {} ", section.label()),
                Style::default()
                    .fg(section.color())
                    .add_modifier(Modifier::BOLD),
            )),
            ListRow::File(file) => {
                let mut spans = vec![Span::raw(" ")];
                let comments = state.comments_on(file, comments).count();
                spans.extend(file_spans(file, Modifier::empty(), comments));
                Line::from(spans)
            }
        })
        .collect()
}

/// Status letter, path, line counts and number of comments: one file as both
/// views show it.
fn file_spans(f: &ChangedFile, path_modifier: Modifier, comments: usize) -> Vec<Span<'static>> {
    let t = theme::current();
    let path_style = Style::default().fg(t.text).add_modifier(path_modifier);
    let mut spans = vec![
        status_mark(f.change),
        Span::styled(f.path.clone(), path_style),
    ];
    if let Change::Staged(edit) | Change::Unstaged(edit) = f.change
        && edit.lines != LineCounts::default()
    {
        let LineCounts { added, removed } = edit.lines;
        spans.push(Span::styled(
            format!("  +{added} -{removed}"),
            Style::default().fg(t.dim),
        ));
    }
    spans.extend(comment_count(comments));
    spans
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// Whether the cursor is on a row.
#[derive(Clone, Copy, PartialEq)]
enum RowState {
    UnderCursor,
    Plain,
}

impl RowState {
    fn of(row: usize, cursor: Option<usize>) -> Self {
        if cursor == Some(row) {
            RowState::UnderCursor
        } else {
            RowState::Plain
        }
    }
}

fn gap_line(gap: &diff::Gap, bar: diff::Bar, state: RowState) -> Line<'static> {
    let n = gap.lines.len();
    let noun = if n == 1 { "line" } else { "lines" };
    let t = theme::current();
    let dim = Style::default().fg(t.dim);
    let key = Style::default().fg(t.accent).add_modifier(Modifier::BOLD);
    let arrow_style = match state {
        RowState::UnderCursor => key,
        RowState::Plain => dim,
    };
    let arrow = match bar {
        diff::Bar::Down => "↓",
        diff::Bar::Up => "↑",
        diff::Bar::Single => "⋯",
    };
    let mut spans = vec![
        Span::styled(format!("  {arrow} "), arrow_style),
        Span::styled(
            format!(
                "{n} hidden {noun} ({}–{})",
                gap.lines.start,
                gap.lines.end - 1
            ),
            dim,
        ),
    ];
    if state == RowState::UnderCursor {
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
    if !gap.context.is_empty() {
        spans.push(Span::styled(format!("    {}", gap.context), dim));
    }
    Line::from(spans).style(Style::default().bg(t.gap_bg))
}

/// Marks the row under the cursor: the theme's cursor background (added and
/// removed lines keep their color, in its cursor variant), or, for themes
/// without one, the row's text in reverse video.
fn cursor_line(line: Line<'static>) -> Line<'static> {
    match theme::current().backgrounds {
        Some(backgrounds) => {
            let spans: Vec<Span<'static>> = line
                .spans
                .into_iter()
                .map(|mut s| {
                    s.style.bg = backgrounds.on_cursor_row(s.style.bg);
                    s
                })
                .collect();
            Line::from(spans).style(line.style.bg(backgrounds.cursor))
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
fn screen_row(line: Line<'static>, state: RowState, width: usize) -> Line<'static> {
    let (gutter, line) = match state {
        RowState::UnderCursor => {
            let mark = Style::default().fg(theme::current().accent);
            (Span::styled("▎", mark), cursor_line(line))
        }
        RowState::Plain => (Span::raw(" "), line),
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

/// The space diff rows are drawn in.
#[derive(Clone, Copy)]
struct RowSpace {
    /// Columns between the cursor mark and the scrollbar.
    columns: usize,
    long_lines: LongLines,
}

/// Screen rows of one diff row.
fn diff_row_lines(row: &diff::DiffRow, state: RowState, space: RowSpace) -> Vec<Line<'static>> {
    match row {
        diff::DiffRow::Gap { gap, bar } => vec![gap_line(gap, *bar, state)],
        diff::DiffRow::Line { line, indent } | diff::DiffRow::Code { line, indent, .. } => {
            match space.long_lines {
                LongLines::Wrap => wrap::wrap(line, *indent, space.columns),
                LongLines::Cut => vec![line.clone()],
            }
        }
        diff::DiffRow::Remark(placed) => comment::box_lines(placed, state, space.columns),
    }
}

/// Number of screen rows [`diff_row_lines`] makes of `row`.
fn diff_row_height(row: &diff::DiffRow, space: RowSpace) -> usize {
    match row {
        diff::DiffRow::Line { line, indent } | diff::DiffRow::Code { line, indent, .. } => {
            match space.long_lines {
                LongLines::Wrap => wrap::height(line, *indent, space.columns),
                LongLines::Cut => 1,
            }
        }
        diff::DiffRow::Gap { .. } => 1,
        diff::DiffRow::Remark(_) => diff_row_lines(row, RowState::Plain, space).len(),
    }
}

/// Which screen rows each diff row takes, counted from the top of the diff.
#[derive(Default)]
struct RowOffsets {
    /// The first screen row of each diff row.
    starts: Vec<usize>,
    /// Screen rows in the whole diff.
    total: usize,
}

impl RowOffsets {
    fn new(rows: &[diff::DiffRow], space: RowSpace) -> Self {
        Self::from_heights(rows.iter().map(|row| diff_row_height(row, space)))
    }

    fn from_heights(heights: impl Iterator<Item = usize>) -> Self {
        let mut offsets = RowOffsets::default();
        for height in heights {
            offsets.starts.push(offsets.total);
            offsets.total += height;
        }
        offsets
    }

    /// The screen rows of diff row `row`; none if the diff has no such row.
    fn screen_rows(&self, row: usize) -> Range<usize> {
        let start = |row: usize| self.starts.get(row).copied().unwrap_or(self.total);
        start(row)..start(row + 1)
    }

    /// The diff row shown on `screen_row`, or the last one if that is past the end.
    fn row_at(&self, screen_row: usize) -> usize {
        self.starts
            .partition_point(|&start| start <= screen_row)
            .saturating_sub(1)
    }
}

fn draw(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>, app: &mut App) -> io::Result<()> {
    terminal.draw(|frame| {
        let [title_area, content_area] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(frame.area());

        let mut title = match app.view {
            AppView::List => build_title(app),
            AppView::Diff(_) => build_diff_title(app),
        };
        title.spans.extend(app.notice.as_ref().map(notice_span));
        let title_style = Style::default().bg(theme::current().title_bg);
        frame.render_widget(Paragraph::new(title).style(title_style), title_area);

        match &mut app.view {
            AppView::List => {
                let lines = build_list_lines(&app.git_state, &app.comments);
                draw_list(frame, content_area, lines, &mut app.list_state);
            }
            AppView::Diff(view) => draw_diff(frame, content_area, view, app.long_lines),
        }
    })?;
    Ok(())
}

fn draw_list(frame: &mut Frame, area: Rect, lines: Vec<Line<'static>>, list_state: &mut ListState) {
    let selected = list_state.selected();
    let items: Vec<ListItem<'static>> = lines
        .into_iter()
        .enumerate()
        .map(|(i, line)| {
            let state = RowState::of(i, selected);
            ListItem::new(screen_row(line, state, area.width as usize))
        })
        .collect();
    frame.render_stateful_widget(List::new(items), area, list_state);
}

fn draw_diff(frame: &mut Frame, area: Rect, view: &mut DiffView, long_lines: LongLines) {
    let width = area.width as usize;
    let space = RowSpace {
        // Leave room for the cursor mark and the scrollbar.
        columns: width.saturating_sub(2),
        long_lines,
    };
    view.viewport_height = area.height as usize;
    view.offsets = RowOffsets::new(&view.rows, space);
    view.scroll_to_cursor(space);

    let first = view.offsets.row_at(view.scroll);
    let skip = view.scroll - view.offsets.screen_rows(first).start;
    let cursor = Some(view.cursor);
    let lines: Vec<Line<'static>> = view.rows[first..]
        .iter()
        .zip(first..)
        .flat_map(|(row, i)| {
            // A draft has a caret of its own.
            let state = if row.draft().is_some() {
                RowState::Plain
            } else {
                RowState::of(i, cursor)
            };
            diff_row_lines(row, state, space)
                .into_iter()
                .map(move |line| screen_row(line, state, width))
        })
        .skip(skip)
        .take(view.viewport_height)
        .collect();
    frame.render_widget(Paragraph::new(lines), area);

    if view.offsets.total > view.viewport_height {
        let mut state =
            ScrollbarState::new(view.offsets.total - view.viewport_height).position(view.scroll);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight);
        frame.render_stateful_widget(scrollbar, area, &mut state);
    }
}

// ---------------------------------------------------------------------------
// Terminal modes
// ---------------------------------------------------------------------------

/// Takes over the terminal. Pastes are bracketed so that a pasted line end is
/// not taken for the Enter that saves a comment.
fn enter_tui(out: &mut impl Write) -> io::Result<()> {
    enable_raw_mode()?;
    execute!(
        out,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )
}

fn leave_tui(out: &mut impl Write) -> io::Result<()> {
    disable_raw_mode()?;
    execute!(
        out,
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen
    )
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
    leave_tui(terminal.backend_mut())?;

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

    enter_tui(terminal.backend_mut())?;
    terminal.clear()?;

    Ok(())
}

const USAGE: &str = "usage: drift [--theme <name>] [--list-themes]
       drift comments [--clear]

Commands:
  comments          print the review comments as markdown
  comments --clear  delete all of them

Options:
  --theme <name>   color theme (also $DRIFT_THEME); default: auto, which
                   picks light or dark to match the terminal
  --list-themes    print the available themes and exit
  -h, --help       print this help and exit";

/// What drift was started to do.
enum Invocation {
    Watch(theme::Theme),
    PrintComments,
    ClearComments,
}

/// Picks the theme from `--theme`, then `$DRIFT_THEME`, then the default.
/// Exits on bad arguments or an unknown theme name.
fn parse_args() -> Invocation {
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
            "comments" => match args.next().as_deref() {
                None => return Invocation::PrintComments,
                Some("--clear") => return Invocation::ClearComments,
                Some(other) => fail(format!("unknown argument '{other}'\n\n{USAGE}")),
            },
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
            _ => return Invocation::Watch(theme::detect()),
        },
    };
    let theme = theme::by_name(&name).unwrap_or_else(|| {
        fail(format!(
            "unknown theme '{name}' (from {source}); available: {}",
            theme::names().join(", ")
        ))
    });
    Invocation::Watch(theme)
}

fn print_comments(store: &comment::Store) -> io::Result<()> {
    let comments = store.load().unwrap_or_else(|e| {
        eprintln!("drift: can't read {}: {e}", store.path().display());
        std::process::exit(1);
    });
    if comments.is_empty() {
        eprintln!("drift: no comments");
        return Ok(());
    }
    let markdown = comment::to_markdown(&comments, &fetch_git_state());
    stdout().write_all(markdown.as_bytes())
}

fn main() -> io::Result<()> {
    let invocation = parse_args();

    let rev_parse = |what| run_git(&["rev-parse", what]).map(|s| s.trim().to_string());
    let (Some(repo_root), Some(git_dir)) = (
        rev_parse("--show-toplevel"),
        rev_parse("--absolute-git-dir"),
    ) else {
        eprintln!("drift: not a git repository");
        std::process::exit(1);
    };
    let git_dir = Path::new(&git_dir);

    let _ = std::env::set_current_dir(&repo_root);

    let comment_store = comment::Store::new(git_dir);
    match invocation {
        Invocation::Watch(theme) => theme::init(theme),
        Invocation::PrintComments => return print_comments(&comment_store),
        Invocation::ClearComments => return comment_store.clear(),
    }

    let mut out = stdout();
    enter_tui(&mut out)?;
    let backend = CrosstermBackend::new(out);
    let mut terminal = Terminal::new(backend)?;

    let git_state = fetch_git_state();
    let branch = fetch_branch();
    let initial_selection = nearest_file_row(&git_state, 0);

    let mut app = App {
        git_state,
        branch,
        list_state: ListState::default().with_selected(initial_selection),
        view: AppView::List,
        long_lines: LongLines::Wrap,
        expansions: HashMap::new(),
        comments: Vec::new(),
        comment_store,
        notice: None,
        watch_error: None,
    };
    load_comments(&mut app);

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
    if !git_dir.starts_with(&repo_root)
        && let Err(e) = watcher.watch(git_dir, RecursiveMode::Recursive)
    {
        app.watch_error.get_or_insert_with(|| e.to_string());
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
                Ok(Event::Paste(text)) => {
                    if let Some(draft) = open_draft(&mut app) {
                        draft.input.insert(&text);
                    }
                    KeyAction::None
                }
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

    leave_tui(terminal.backend_mut())?;
    terminal.show_cursor()?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// The file row closest to `row`, preferring rows above it.
fn nearest_file_row(state: &GitState, row: usize) -> Option<usize> {
    let rows = state.rows();
    let is_file = |row: &usize| rows[*row].file().is_some();
    let row = row.min(rows.len().checked_sub(1)?);
    (0..=row).rev().chain(row + 1..rows.len()).find(is_file)
}

fn refresh_state(app: &mut App) {
    let current = selected_file(app).map(ChangedFile::id);
    let previous_row = app.list_state.selected();

    let draft = open_draft(app).cloned();

    app.git_state = fetch_git_state();
    app.branch = fetch_branch();
    load_comments(app);

    // Keep the cursor on the same file (same section if possible).
    let found = current.as_ref().and_then(|id| app.git_state.find_row(id));
    if found.is_some() {
        app.list_state.select(found);
    } else {
        // The file is gone: select the nearest remaining file, and leave a
        // diff that no longer exists.
        app.list_state
            .select(nearest_file_row(&app.git_state, previous_row.unwrap_or(0)));
        if let Some(id) = current {
            app.view = AppView::List;
            // What was typed so far must not go with it.
            if let Some(draft) = &draft
                && let Some(comment) = draft.finish(id)
                && replace_comment(app, draft.replaces.as_ref(), Some(comment))
            {
                app.notice = Some(Notice::Done("file is gone; comment saved".into()));
            }
        }
    }

    // Refresh diff content if in diff view
    let on_gap = match &app.view {
        AppView::Diff(view) => view.gap_at_cursor(),
        AppView::List => return,
    };
    rerender(app, draft);
    // Keep the cursor on the gap it was on, if that gap still overlaps.
    if let Some(old) = on_gap
        && let AppView::Diff(view) = &mut app.view
    {
        view.follow_gap(old.bar, |now| {
            now.start < old.lines.end && now.end > old.lines.start
        });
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
    app.notice = None;
    if open_draft(app).is_some() {
        handle_draft_key(app, key);
        return KeyAction::None;
    }

    match &mut app.view {
        AppView::List => match key.code {
            KeyCode::Char('q') => return KeyAction::Quit,

            KeyCode::Char('y') => copy_comments(app),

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

        AppView::Diff(view) => {
            let last = view.last_row();
            let half = (view.viewport_height / 2).max(1).cast_signed();
            let full = view.viewport_height.max(1).cast_signed();
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

            // Page moves shift both cursor and viewport, like a pager.
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => app.view = AppView::List,

                KeyCode::Up | KeyCode::Char('k') => view.cursor = view.cursor.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => view.cursor = (view.cursor + 1).min(last),

                KeyCode::Char('u') if ctrl => view.page(-half),
                KeyCode::Char('d') if ctrl => view.page(half),
                KeyCode::Char('b') if ctrl => view.page(-full),
                KeyCode::Char('f') if ctrl => view.page(full),
                KeyCode::PageUp => view.page(-full),
                KeyCode::PageDown => view.page(full),

                KeyCode::Char('g') => view.cursor = 0,
                KeyCode::Char('G') => view.cursor = last,

                // Jump between collapsed regions
                KeyCode::Char(']') => view.jump_to_next(is_gap),
                KeyCode::Char('[') => view.jump_to_previous(is_gap),

                // Comments
                KeyCode::Char('n') => view.jump_to_next(diff::DiffRow::is_remark),
                KeyCode::Char('N') => view.jump_to_previous(diff::DiffRow::is_remark),
                KeyCode::Char('c') => start_draft(app),
                KeyCode::Char('d') => delete_comment_at_cursor(app),
                KeyCode::Char('y') => copy_comments(app),

                // Expand the collapsed region under the cursor
                KeyCode::Enter | KeyCode::Char(' ') => expand_bar_at_cursor(app),
                KeyCode::Char('a') => expand_at_cursor(app, diff::ExpandDir::All),
                KeyCode::Char('J') => expand_at_cursor(app, diff::ExpandDir::Down),
                KeyCode::Char('K') => expand_at_cursor(app, diff::ExpandDir::Up),

                // Collapse everything back to git's default context
                KeyCode::Char('x') => {
                    if let Some(id) = selected_file(app).map(ChangedFile::id) {
                        app.expansions.remove(&id);
                        rerender(app, None);
                    }
                }

                KeyCode::Char('w') => app.long_lines = app.long_lines.toggled(),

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

/// Keys while a comment is being written.
fn handle_draft_key(app: &mut App, key: KeyEvent) {
    let Some(Draft { input, .. }) = open_draft(app) else {
        return;
    };
    let command = KeyModifiers::CONTROL | KeyModifiers::ALT;
    match key.code {
        KeyCode::Esc => close_draft(app),
        // Not every terminal tells Alt+Enter from Enter; Ctrl+j works in all.
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::ALT) => input.insert("\n"),
        KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => input.insert("\n"),
        KeyCode::Enter => save_draft(app),
        KeyCode::Backspace => input.backspace(),
        KeyCode::Delete => input.delete(),
        KeyCode::Left => input.left(),
        KeyCode::Right => input.right(),
        KeyCode::Home => input.home(),
        KeyCode::End => input.end(),
        KeyCode::Tab => input.insert("\t"),
        KeyCode::Char(c) if !key.modifiers.intersects(command) => {
            input.insert(c.encode_utf8(&mut [0; 4]));
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Comments
// ---------------------------------------------------------------------------

/// Reads the comments again. If that fails, keeps those it has and says so.
fn load_comments(app: &mut App) {
    match app.comment_store.load() {
        Ok(comments) => app.comments = comments,
        Err(e) => app.notice = Some(Notice::Failed(format!("can't read comments: {e}"))),
    }
}

/// Changes the stored comments, see [`comment::Store::replace`]. Returns whether
/// it worked, and says so in the title bar if not.
fn replace_comment(app: &mut App, old: Option<&Comment>, new: Option<Comment>) -> bool {
    match app.comment_store.replace(old, new) {
        Ok(comments) => {
            app.comments = comments;
            true
        }
        Err(e) => {
            app.notice = Some(Notice::Failed(format!("can't save comments: {e}")));
            false
        }
    }
}

/// The comment being written, if any.
fn open_draft(app: &mut App) -> Option<&mut Draft> {
    match &mut app.view {
        AppView::Diff(view) => view.draft_mut(),
        AppView::List => None,
    }
}

/// Starts writing a comment on the line under the cursor, or editing the one
/// that is there.
fn start_draft(app: &mut App) {
    let AppView::Diff(view) = &app.view else {
        return;
    };
    let draft = match view.comment_at_cursor() {
        Some(comment) => Some(Draft::edit(comment.clone())),
        None => view.anchor_at_cursor().cloned().map(Draft::new),
    };
    if draft.is_some() {
        rerender(app, draft);
    } else {
        app.notice = Some(Notice::Done("move to a line of code to comment".into()));
    }
}

/// Saves the comment being written. It stays open if that fails.
fn save_draft(app: &mut App) {
    let Some(file) = selected_file(app).map(ChangedFile::id) else {
        return;
    };
    let Some(draft) = open_draft(app).cloned() else {
        return;
    };
    if replace_comment(app, draft.replaces.as_ref(), draft.finish(file)) {
        close_draft(app);
    }
}

fn close_draft(app: &mut App) {
    rerender(app, None);
    if let AppView::Diff(view) = &mut app.view {
        view.step_back_to_line();
    }
}

fn delete_comment_at_cursor(app: &mut App) {
    let AppView::Diff(view) = &app.view else {
        return;
    };
    let on_comment = view
        .rows
        .get(view.cursor)
        .is_some_and(diff::DiffRow::is_remark);
    let Some(comment) = view.comment_at_cursor().cloned() else {
        return;
    };
    if replace_comment(app, Some(&comment), None) {
        rerender(app, None);
        if on_comment && let AppView::Diff(view) = &mut app.view {
            view.step_back_to_line();
        }
    }
}

/// Copies all comments as markdown.
fn copy_comments(app: &mut App) {
    if app.comments.is_empty() {
        app.notice = Some(Notice::Done("no comments to copy".into()));
        return;
    }
    let markdown = comment::to_markdown(&app.comments, &app.git_state);
    app.notice = Some(match clipboard::copy(&markdown) {
        Ok(()) => Notice::Done(format!(
            "copied {}",
            comment::count_label(app.comments.len())
        )),
        Err(e) => Notice::Failed(format!("can't copy: {e}")),
    });
}

fn selected_file(app: &App) -> Option<&ChangedFile> {
    app.git_state.file_at_row(app.list_state.selected()?)
}

/// Moves the list's cursor `delta` rows, over section headers.
fn move_cursor(app: &mut App, delta: isize) {
    let rows = app.git_state.rows();
    let Some(last) = rows.len().checked_sub(1) else {
        return;
    };
    let step = |row: usize, by: isize| row.saturating_add_signed(by).min(last);
    let mut next = step(app.list_state.selected().unwrap_or(0), delta);

    // Skip header rows in the direction of movement
    let mut attempts = 0;
    while rows[next].file().is_none() && attempts < rows.len() {
        next = step(next, delta.signum());
        attempts += 1;
    }

    // If we still landed on a header (e.g. clamped at boundary), don't move
    if rows[next].file().is_some() {
        app.list_state.select(Some(next));
    }
}

/// The gap bar under the cursor, as it was before the rows are rendered again.
struct GapAtCursor {
    lines: Range<usize>,
    bar: diff::Bar,
}

fn is_gap(row: &diff::DiffRow) -> bool {
    row.hidden_lines().is_some()
}

impl DiffView {
    fn new(rows: Vec<diff::DiffRow>) -> Self {
        let first_gap = rows.iter().position(is_gap);
        DiffView {
            rows,
            cursor: first_gap.unwrap_or(0),
            scroll: 0,
            offsets: RowOffsets::default(),
            viewport_height: 0,
        }
    }

    fn last_row(&self) -> usize {
        self.rows.len().saturating_sub(1)
    }

    /// Replaces the rows and keeps the cursor on one, that of the draft if there
    /// is one; `draw` brings the viewport back in range.
    fn set_rows(&mut self, rows: Vec<diff::DiffRow>) {
        let draft = rows.iter().position(|row| row.draft().is_some());
        self.rows = rows;
        self.cursor = draft.unwrap_or(self.cursor.min(self.last_row()));
    }

    /// The comment being written. The cursor is always on it: `set_rows` puts it
    /// there, and no key or click moves it away.
    fn draft(&self) -> Option<&Draft> {
        self.rows.get(self.cursor)?.draft()
    }

    fn draft_mut(&mut self) -> Option<&mut Draft> {
        match self.rows.get_mut(self.cursor)? {
            diff::DiffRow::Remark(diff::PlacedRemark {
                remark: Remark::Draft(draft),
                ..
            }) => Some(draft),
            _ => None,
        }
    }

    /// The comment under the cursor, or else the one on the line under the
    /// cursor. One whose line has changed only counts if the cursor is on it, so
    /// that the line that is there now can get its own.
    fn comment_at_cursor(&self) -> Option<&Comment> {
        let mut rows = self.rows.get(self.cursor..)?.iter();
        match rows.next()?.remark() {
            Some(placed) => placed.comment(),
            None => rows
                .map_while(diff::DiffRow::remark)
                .find(|placed| placed.placement.fit == diff::Fit::Same)?
                .comment(),
        }
    }

    /// The line of code under the cursor, as a comment on it is anchored.
    fn anchor_at_cursor(&self) -> Option<&diff::Anchor> {
        match self.rows.get(self.cursor)? {
            diff::DiffRow::Code { anchor, .. } => Some(anchor),
            _ => None,
        }
    }

    /// After the remark under the cursor went away, moves to the line it was on.
    fn step_back_to_line(&mut self) {
        if !self
            .rows
            .get(self.cursor)
            .is_some_and(diff::DiffRow::is_remark)
        {
            self.cursor = self.cursor.saturating_sub(1);
        }
    }

    /// Adjusts the viewport so the cursor's row is visible, or, if it is taller
    /// than the viewport, its start, or the caret if it is a draft.
    fn scroll_to_cursor(&mut self, space: RowSpace) {
        let row = self.offsets.screen_rows(self.cursor);
        let caret = self
            .draft()
            .map(|draft| row.start + comment::caret_row(draft, space.columns));
        self.scroll_to(&row);
        if let Some(caret) = caret {
            self.scroll_to(&(caret..caret + 1));
        }
        let height = self.viewport_height.max(1);
        self.scroll = self.scroll.min(self.offsets.total.saturating_sub(height));
    }

    fn scroll_to(&mut self, screen_rows: &Range<usize>) {
        let height = self.viewport_height.max(1);
        if screen_rows.start < self.scroll {
            self.scroll = screen_rows.start;
        } else if screen_rows.end > self.scroll + height {
            self.scroll = (screen_rows.end - height).min(screen_rows.start);
        }
    }

    /// Moves cursor and viewport together by `delta` screen rows, like a pager.
    fn page(&mut self, delta: isize) {
        let top = self.offsets.screen_rows(self.cursor).start;
        let target = self.offsets.row_at(top.saturating_add_signed(delta));
        self.cursor = if delta > 0 {
            // Step off a wrapped row taller than `delta`, or the viewport would
            // snap back to it.
            target.max(self.cursor + 1).min(self.last_row())
        } else {
            target
        };
        self.scroll = self.scroll.saturating_add_signed(delta);
    }

    fn gap_at_cursor(&self) -> Option<GapAtCursor> {
        match self.rows.get(self.cursor)? {
            diff::DiffRow::Gap { gap, bar } => Some(GapAtCursor {
                lines: gap.lines.clone(),
                bar: *bar,
            }),
            _ => None,
        }
    }

    /// Moves the cursor down to the next row that matches `wanted`, if any.
    fn jump_to_next(&mut self, wanted: impl Fn(&diff::DiffRow) -> bool) {
        let mut below = self.cursor + 1..self.rows.len();
        if let Some(i) = below.find(|&i| wanted(&self.rows[i])) {
            self.cursor = i;
        }
    }

    /// Moves the cursor up to the previous row that matches `wanted`, if any.
    fn jump_to_previous(&mut self, wanted: impl Fn(&diff::DiffRow) -> bool) {
        if let Some(i) = (0..self.cursor).rfind(|&i| wanted(&self.rows[i])) {
            self.cursor = i;
        }
    }

    /// Moves the cursor to a gap bar whose hidden lines match `pred`, preferring
    /// one of the same kind as `bar`; stays put if there is none.
    fn follow_gap(&mut self, bar: diff::Bar, pred: impl Fn(&Range<usize>) -> bool) {
        let matches = |r: &diff::DiffRow| r.hidden_lines().is_some_and(&pred);
        let same_bar =
            |r: &diff::DiffRow| matches!(r, diff::DiffRow::Gap { bar: b, .. } if *b == bar);
        let found = self
            .rows
            .iter()
            .position(|r| matches(r) && same_bar(r))
            .or_else(|| self.rows.iter().position(matches));
        if let Some(i) = found {
            self.cursor = i;
        }
    }
}

fn expand_at_cursor(app: &mut App, dir: diff::ExpandDir) {
    let Some(id) = selected_file(app).map(ChangedFile::id) else {
        return;
    };
    let AppView::Diff(view) = &app.view else {
        return;
    };
    let Some(GapAtCursor { lines, bar }) = view.gap_at_cursor() else {
        return;
    };
    let revealed = app.expansions.entry(id).or_default();
    diff::expand(revealed, lines.clone(), dir);
    rerender(app, None);
    if let AppView::Diff(view) = &mut app.view {
        // Follow what's left of the same gap; otherwise stay put (now on revealed lines).
        view.follow_gap(bar, |now| now.start >= lines.start && now.end <= lines.end);
    }
}

fn open_diff(app: &mut App) {
    if let Some(file) = selected_file(app) {
        app.view = AppView::Diff(DiffView::new(render_diff(app, file, None)));
    }
}

/// Expands the bar under the cursor in its own direction (↓, ↑ or all).
fn expand_bar_at_cursor(app: &mut App) {
    if let AppView::Diff(view) = &app.view
        && let Some(gap) = view.gap_at_cursor()
    {
        expand_at_cursor(app, gap.bar.default_dir());
    }
}

/// Lines scrolled per mouse wheel notch in the diff view.
const WHEEL_STEP: isize = 3;

fn handle_mouse(app: &mut App, mouse: MouseEvent) -> KeyAction {
    // The cursor stays on a comment while it is being written.
    if open_draft(app).is_some() {
        return KeyAction::None;
    }
    // Row 0 is the title bar; content starts at row 1.
    let content_row = (mouse.row as usize).checked_sub(1);
    match &mut app.view {
        AppView::List => match mouse.kind {
            MouseEventKind::ScrollDown => move_cursor(app, 1),
            MouseEventKind::ScrollUp => move_cursor(app, -1),
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(row) = content_row else {
                    return KeyAction::None;
                };
                let visual = app.list_state.offset() + row;
                if app.git_state.file_at_row(visual).is_some() {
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
        AppView::Diff(view) => match mouse.kind {
            MouseEventKind::ScrollDown => view.page(WHEEL_STEP),
            MouseEventKind::ScrollUp => view.page(-WHEEL_STEP),
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(row) = content_row else {
                    return KeyAction::None;
                };
                let screen_row = view.scroll + row;
                if screen_row < view.offsets.total {
                    view.cursor = view.offsets.row_at(screen_row);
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

    fn file(path: &str, change: fn(Edit) -> Change) -> ChangedFile {
        ChangedFile {
            path: path.to_string(),
            change: change(Edit {
                kind: EditKind::Modified,
                lines: LineCounts::default(),
            }),
        }
    }

    fn id(path: &str, section: Section) -> FileId {
        FileId {
            path: path.to_string(),
            section,
        }
    }

    #[test]
    fn find_row_prefers_same_section() {
        // a.rs is partially staged: it appears in both sections.
        // Rows: 0 Staged, 1 a.rs, 2 Unstaged, 3 b.rs, 4 a.rs
        let state = GitState {
            files: vec![
                file("a.rs", Change::Staged),
                file("b.rs", Change::Unstaged),
                file("a.rs", Change::Unstaged),
            ],
        };
        assert_eq!(state.find_row(&id("a.rs", Section::Unstaged)), Some(4));
        assert_eq!(state.find_row(&id("a.rs", Section::Staged)), Some(1));
        // Fully staged since: falls back to the other section.
        assert_eq!(state.find_row(&id("b.rs", Section::Staged)), Some(3));
        assert_eq!(state.find_row(&id("gone.rs", Section::Unstaged)), None);
    }

    #[test]
    fn comments_show_in_one_section() {
        let comment = |section| Comment {
            file: id("a.rs", section),
            anchor: diff::Anchor {
                at: diff::LineAt::New(1),
                text: String::new(),
                landmark: None,
            },
            text: "why?".into(),
        };
        let counts = |files: Vec<ChangedFile>, comments: &[Comment]| -> Vec<usize> {
            let state = GitState { files };
            let count = |f| state.comments_on(f, comments).count();
            state.files.iter().map(count).collect()
        };
        let comments = [comment(Section::Unstaged)];
        // Partially staged: only in the section it was written in.
        let both = vec![file("a.rs", Change::Staged), file("a.rs", Change::Unstaged)];
        assert_eq!(counts(both, &comments), vec![0, 1]);
        // Fully staged since: moves along.
        let staged = vec![file("a.rs", Change::Staged), file("b.rs", Change::Staged)];
        assert_eq!(counts(staged, &comments), vec![1, 0]);
    }

    #[test]
    fn row_offsets_map_screen_rows_to_wrapped_rows() {
        let offsets = RowOffsets::from_heights([1, 3, 2].into_iter());
        let rows: Vec<usize> = (0..8).map(|r| offsets.row_at(r)).collect();
        assert_eq!(rows, vec![0, 1, 1, 1, 2, 2, 2, 2]);
        assert_eq!(offsets.screen_rows(1), 1..4);
        assert_eq!(offsets.screen_rows(2), 4..6);
        let empty = RowOffsets::default();
        assert_eq!(empty.row_at(3), 0);
        assert_eq!(empty.screen_rows(0), 0..0);
    }

    #[test]
    fn nearest_file_row_skips_headers() {
        // Rows: 0 Staged, 1 s.rs, 2 Unstaged, 3 u.rs
        let state = GitState {
            files: vec![file("s.rs", Change::Staged), file("u.rs", Change::Unstaged)],
        };
        assert_eq!(nearest_file_row(&state, 4), Some(3));
        assert_eq!(nearest_file_row(&state, 2), Some(1));
        assert_eq!(nearest_file_row(&state, 0), Some(1));
        assert_eq!(nearest_file_row(&GitState::default(), 3), None);
    }
}
