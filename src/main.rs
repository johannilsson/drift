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

mod snippet;
mod status;
#[cfg(test)]
mod testing;
mod theme;
mod watch;
mod wrap;
use comment::{
    Author, Comment, CommentId, Draft, Export, Fold, Folds, Outcome, Remark, Reply, Status,
    Subject, Timestamp,
};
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

#[derive(Debug, Clone, PartialEq)]
enum EditKind {
    Modified,
    Added,
    Deleted,
    Renamed { from: String },
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct LineCounts {
    added: u32,
    removed: u32,
}

/// What git reports about a tracked file's change.
#[derive(Debug, Clone)]
struct Edit {
    kind: EditKind,
    lines: LineCounts,
}

#[derive(Debug, Clone)]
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
    fn is_deleted(&self) -> bool {
        match &self.change {
            Change::Staged(edit) | Change::Unstaged(edit) => edit.kind == EditKind::Deleted,
            Change::Untracked => false,
        }
    }

    /// The path the file had before it was renamed, if it was.
    fn renamed_from(&self) -> Option<&str> {
        match &self.change {
            Change::Staged(edit) | Change::Unstaged(edit) => match &edit.kind {
                EditKind::Renamed { from } => Some(from),
                EditKind::Modified | EditKind::Added | EditKind::Deleted => None,
            },
            Change::Untracked => None,
        }
    }

    /// Whether this change adds the file.
    fn is_added(&self) -> bool {
        match &self.change {
            Change::Staged(edit) | Change::Unstaged(edit) => edit.kind == EditKind::Added,
            Change::Untracked => true,
        }
    }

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
    /// file that was just staged moves from Unstaged to Staged), or of the file
    /// it was renamed to.
    fn find_row(&self, id: &FileId) -> Option<usize> {
        let rows = self.rows();
        let find = |wanted: &dyn Fn(&ChangedFile) -> bool| {
            rows.iter().position(|row| row.file().is_some_and(wanted))
        };
        let find_path = |path: &str| {
            find(&|f| f.path == path && f.section() == id.section)
                .or_else(|| find(&|f| f.path == path))
        };
        find_path(&id.path).or_else(|| {
            let mut files = self.files.iter();
            let renamed = files.find(|f| f.renamed_from() == Some(&id.path))?;
            find_path(&renamed.path)
        })
    }

    /// The file whose diff shows what belongs to `id`, found like [`Self::find_row`].
    fn shown_file(&self, id: &FileId) -> Option<&ChangedFile> {
        self.file_at_row(self.find_row(id)?)
    }

    /// The path `file` has in the last commit.
    fn committed_path<'a>(&'a self, file: &'a ChangedFile) -> &'a str {
        let mut parts = self.files.iter().filter(|f| f.path == file.path);
        parts
            .find_map(ChangedFile::renamed_from)
            .unwrap_or(&file.path)
    }

    /// Whether the file at `path` is one that the last commit doesn't have.
    fn is_new(&self, path: &str) -> bool {
        self.files.iter().any(|f| f.path == path && f.is_added())
    }

    /// The entry of a partially staged file for its other part.
    fn other_part(&self, file: &ChangedFile) -> Option<&ChangedFile> {
        self.files
            .iter()
            .find(|f| f.path == file.path && f.section() != file.section())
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

/// The open diff.
struct DiffView {
    /// The file it is of: the one selected in the list, unless that file is gone
    /// and the diff only stays for the comment being written on it.
    file: ChangedFile,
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
    /// Why nothing happened.
    Hint(String),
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
    folds: Folds,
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
fn render_diff(app: &App, file: &ChangedFile, mut draft: Option<Draft>) -> Vec<diff::DiffRow> {
    if let Some(draft) = &mut draft {
        draft.refresh(&app.comments);
    }
    let none = BTreeSet::new();
    let id = file.id();
    let revealed = app.expansions.get(&id).unwrap_or(&none);
    let edited = draft.as_ref().map(|draft| draft.id);
    // A draft goes last, so that it is right under what was there already.
    let remarks = comment::on_file(&app.comments, &id)
        .filter(|c| Some(c.id) != edited)
        .map(|c| match app.folds.of(c) {
            Fold::Expanded => Remark::Comment(Box::new(c.clone())),
            Fold::Collapsed => Remark::Collapsed(Box::new(c.clone())),
        })
        .chain(draft.map(|draft| Remark::Draft(Box::new(draft))))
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
fn status_mark(change: &Change) -> Span<'static> {
    let t = theme::current();
    let (letter, color) = match change {
        Change::Staged(edit) | Change::Unstaged(edit) => match &edit.kind {
            EditKind::Modified => ("M ", t.modified),
            EditKind::Added => ("A ", t.added),
            EditKind::Deleted => ("D ", t.removed),
            EditKind::Renamed { .. } => ("R ", t.renamed),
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
#[derive(Clone, Copy)]
struct CommentCount {
    total: usize,
    resolved: usize,
}

impl CommentCount {
    fn of<'a>(comments: impl Iterator<Item = &'a Comment>) -> Self {
        let none = CommentCount {
            total: 0,
            resolved: 0,
        };
        comments.fold(none, |count, c| CommentCount {
            total: count.total + 1,
            resolved: count.resolved + usize::from(c.status == Status::Resolved),
        })
    }

    fn span(self) -> Option<Span<'static>> {
        let style = Style::default().fg(theme::current().accent);
        let resolved = match self.resolved {
            0 => String::new(),
            n => format!(" ({n} resolved)"),
        };
        let label = comment::count_label(self.total);
        (self.total > 0).then(|| Span::styled(format!("  {label}{resolved}"), style))
    }
}

fn notice_span(notice: &Notice) -> Span<'static> {
    let t = theme::current();
    let (text, color) = match notice {
        Notice::Done(text) => (text, t.added),
        Notice::Hint(text) => (text, t.modified),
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
    spans.extend(CommentCount::of(app.comments.iter()).span());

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
        let comments = CommentCount::of(comment::on_file(&app.comments, &f.id()));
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
                let comments = CommentCount::of(comment::on_file(comments, &file.id()));
                spans.extend(file_spans(file, Modifier::empty(), comments));
                Line::from(spans)
            }
        })
        .collect()
}

/// Status letter, path, line counts and number of comments: one file as both
/// views show it.
fn file_spans(
    f: &ChangedFile,
    path_modifier: Modifier,
    comments: CommentCount,
) -> Vec<Span<'static>> {
    let t = theme::current();
    let path_style = Style::default().fg(t.text).add_modifier(path_modifier);
    let mut spans = vec![
        status_mark(&f.change),
        Span::styled(f.path.clone(), path_style),
    ];
    if let Change::Staged(edit) | Change::Unstaged(edit) = &f.change
        && edit.lines != LineCounts::default()
    {
        let LineCounts { added, removed } = edit.lines;
        spans.push(Span::styled(
            format!("  +{added} -{removed}"),
            Style::default().fg(t.dim),
        ));
    }
    spans.extend(comments.span());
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
    /// What the ages of comments are counted from.
    now: Option<Timestamp>,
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
        diff::DiffRow::Remark(placed) => {
            comment::box_lines(placed, state, space.columns, space.now)
        }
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
        let gone = "the file has no changes anymore; you can still save";
        let gone = is_file_gone(app).then(|| Notice::Hint(gone.into()));
        let notice = app.notice.as_ref().or(gone.as_ref());
        title.spans.extend(notice.map(notice_span));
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
        now: Timestamp::now(),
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

/// How often the screen is drawn when nothing happens.
const AGE_TICK: Duration = Duration::from_secs(20);

const USAGE: &str = "usage: drift [--theme <name>] [--list-themes]
       drift comments [--all | --clear]
       drift comments reply [--author <name>] <id> <text>
       drift comments resolve [--author <name>] <id> <text>
       drift comments resolve <id>
       drift comments reopen <id>

Commands:
  comments          print the open review comments as markdown
  comments --all    also print the resolved ones
  comments --clear  delete all of them
  comments reply    answer a comment
  comments resolve  mark a comment as dealt with, with an answer if given
  comments reopen   mark it as open again

A <text> of - is read from standard input. --author says who the answer is
from; without it, it is shown as from the agent.

Options:
  --theme <name>   color theme (also $DRIFT_THEME); default: auto, which
                   picks light or dark to match the terminal
  --list-themes    print the available themes and exit
  -h, --help       print this help and exit";

/// What drift was started to do.
enum Invocation {
    Watch(theme::Theme),
    PrintComments(Export),
    ClearComments,
    Answer(Answer),
}

/// A change to one comment from the command line.
struct Answer {
    /// As `drift comments` prints it.
    id: String,
    change: AnswerChange,
}

enum AnswerChange {
    Reply(Reply),
    Resolve(Option<Reply>),
    Reopen,
}

/// Picks the theme from `--theme`, then `$DRIFT_THEME`, then the default.
/// Exits on bad arguments or an unknown theme name.
fn parse_args() -> Invocation {
    let fail = |msg: String| -> ! {
        eprintln!("drift: {msg}");
        std::process::exit(2);
    };
    let help = || -> ! {
        println!("{USAGE}");
        std::process::exit(0);
    };
    let mut from_arg = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => help(),
            "--list-themes" => {
                for name in theme::names() {
                    println!("{name}");
                }
                std::process::exit(0);
            }
            "comments" => {
                let rest: Vec<String> = args.collect();
                let reply = |author, text: &str| {
                    read_reply(author, text).unwrap_or_else(|e| fail(format!("can't reply: {e}")))
                };
                let named = |name: &str| {
                    read_author(name).unwrap_or_else(|e| fail(format!("can't reply: {e}")))
                };
                let answer = |id: &str, change| {
                    Invocation::Answer(Answer {
                        id: id.to_string(),
                        change,
                    })
                };
                match rest.iter().map(String::as_str).collect::<Vec<_>>()[..] {
                    [] => return Invocation::PrintComments(Export::Open),
                    ["--all"] => return Invocation::PrintComments(Export::All),
                    ["--clear"] => return Invocation::ClearComments,
                    ["reply", "--author", name, id, text] => {
                        return answer(id, AnswerChange::Reply(reply(named(name), text)));
                    }
                    ["reply", id, text] => {
                        return answer(id, AnswerChange::Reply(reply(Author::Agent, text)));
                    }
                    ["resolve", id] => return answer(id, AnswerChange::Resolve(None)),
                    ["resolve", "--author", name, id, text] => {
                        let reply = reply(named(name), text);
                        return answer(id, AnswerChange::Resolve(Some(reply)));
                    }
                    ["resolve", id, text] => {
                        let reply = reply(Author::Agent, text);
                        return answer(id, AnswerChange::Resolve(Some(reply)));
                    }
                    ["reopen", id] => return answer(id, AnswerChange::Reopen),
                    ["-h" | "--help"] => help(),
                    _ => fail(format!(
                        "unexpected arguments '{}'\n\n{USAGE}",
                        rest.join(" ")
                    )),
                }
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

/// `text` cleaned like typed text, as it is drawn the same way.
fn clean(text: &str) -> io::Result<String> {
    let mut input = comment::Input::default();
    input.insert(text);
    let text = input.text().trim().to_string();
    if text.is_empty() {
        return Err(io::Error::other("the text is empty"));
    }
    Ok(text)
}

/// The author that `--author name` gives.
fn read_author(name: &str) -> io::Result<Author> {
    // It stands in a box's border, so on one line.
    Ok(Author::Named(clean(&name.replace(['\r', '\n'], " "))?))
}

/// The reply that the argument `text` gives.
fn read_reply(author: Author, text: &str) -> io::Result<Reply> {
    let text = if text == "-" {
        io::read_to_string(io::stdin())?
    } else {
        text.to_string()
    };
    Ok(Reply {
        author,
        text: clean(&text)?,
        written: Timestamp::now(),
    })
}

fn answer_comment(store: &comment::Store, answer: Answer) -> io::Result<()> {
    let Answer { id, change } = answer;
    let updated = store.update(|comments| {
        let mut matching = comments.iter_mut().filter(|c| c.id.to_string() == id);
        let (Some(comment), None) = (matching.next(), matching.next()) else {
            return false;
        };
        match change {
            AnswerChange::Reply(reply) => comment.replies.push(reply),
            AnswerChange::Resolve(reply) => {
                comment.replies.extend(reply);
                comment.status = Status::Resolved;
            }
            AnswerChange::Reopen => comment.status = Status::Open,
        }
        true
    })?;
    if !updated.outcome {
        eprintln!("drift: no comment with id '{id}'; see `drift comments --all`");
        std::process::exit(1);
    }
    Ok(())
}

fn print_comments(store: &comment::Store, export: Export) -> io::Result<()> {
    let mut comments = store.load().unwrap_or_else(|e| {
        eprintln!("drift: can't read {}: {e}", store.path().display());
        std::process::exit(1);
    });
    if export.pick(&comments).next().is_none() {
        eprintln!("drift: {}", none_to_export(&comments));
        return Ok(());
    }
    // Not saved, so that this only reads and works in a read-only sandbox.
    let state = fetch_git_state();
    comment::follow_files(comments.iter_mut().map(|c| &mut c.subject), &state);
    let markdown = comment::to_markdown(&comments, &state, export);
    match stdout().write_all(markdown.as_bytes()) {
        // The reader, such as `head`, has seen enough.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

fn none_to_export(comments: &[Comment]) -> &'static str {
    if comments.is_empty() {
        "no comments"
    } else {
        "no open comments"
    }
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
        Invocation::PrintComments(export) => return print_comments(&comment_store, export),
        Invocation::ClearComments => return comment_store.clear(),
        Invocation::Answer(answer) => return answer_comment(&comment_store, answer),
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
        folds: Folds::default(),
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
    let mut last_tick = std::time::Instant::now();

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

        // The ages of comments go up also when nothing happens.
        if last_tick.elapsed() > AGE_TICK {
            last_tick = std::time::Instant::now();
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
    app.branch = fetch_branch();
    show_state(app, fetch_git_state());
}

/// Shows a new state of the repository, and keeps the place in it.
fn show_state(app: &mut App, git_state: GitState) {
    let current = selected_file(app).map(ChangedFile::id);
    let previous_row = app.list_state.selected();

    app.git_state = git_state;
    load_comments(app);

    // Keep the cursor on the same file (same section if possible), or if it is
    // gone, on the nearest remaining one.
    let mut draft = open_draft(app).cloned();
    if let Some(draft) = &mut draft {
        comment::follow_files([&mut draft.subject], &app.git_state);
    }
    let current = match &draft {
        Some(draft) => Some(draft.subject.file.clone()),
        None => current,
    };
    let found = current.and_then(|id| app.git_state.find_row(&id));
    let nearest = || nearest_file_row(&app.git_state, previous_row.unwrap_or(0));
    app.list_state.select(found.or_else(nearest));

    // Refresh diff content if in diff view
    let AppView::Diff(view) = &mut app.view else {
        return;
    };
    let Some(file) = found.and_then(|row| app.git_state.file_at_row(row)) else {
        // Leave a diff that no longer exists. But a comment being written stays
        // open until it is saved or cancelled: what is typed next is still meant
        // for it, and not for the list.
        if draft.is_none() {
            app.view = AppView::List;
        }
        return;
    };
    view.file = file.clone();
    let on_gap = view.gap_at_cursor();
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
    app.notice = None;
    if open_draft(app).is_some() {
        handle_draft_key(app, key);
        return KeyAction::None;
    }
    if is_ctrl_c(key) {
        return KeyAction::Quit;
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
                KeyCode::Char('r') => toggle_resolved_at_cursor(app),
                KeyCode::Char('R') => start_reply(app),
                KeyCode::Char('z') => toggle_fold_at_cursor(app),
                KeyCode::Char('Z') => toggle_all_folds(app),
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

fn is_ctrl_c(key: KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c')
}

/// Keys while a comment is being written.
fn handle_draft_key(app: &mut App, key: KeyEvent) {
    let Some(Draft { input, .. }) = open_draft(app) else {
        return;
    };
    let command = KeyModifiers::CONTROL | KeyModifiers::ALT;
    match key.code {
        KeyCode::Esc => close_draft(app),
        _ if is_ctrl_c(key) => close_draft(app),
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

/// Reads the comments again and moves them along with their files. If that
/// fails, keeps those it has and says so.
fn load_comments(app: &mut App) {
    match app.comment_store.load() {
        Ok(comments) => app.comments = comments,
        Err(e) => {
            app.notice = Some(Notice::Failed(format!("can't read comments: {e}")));
            return;
        }
    }
    let state = &app.git_state;
    let follow = |comments: &mut Vec<Comment>| {
        comment::follow_files(comments.iter_mut().map(|c| &mut c.subject), state)
    };
    if follow(&mut app.comments) == comment::Followed::Moved {
        // Again on what is there now, which may have new replies.
        match app.comment_store.update(follow) {
            Ok(updated) => app.comments = updated.comments,
            Err(e) => app.notice = Some(save_failed(&e)),
        }
    }
}

fn save_failed(e: &io::Error) -> Notice {
    Notice::Failed(format!("can't save comments: {e}"))
}

/// The comment or reply being written, if any.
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
    let draft = if let Some(comment) = view.comment_at_cursor() {
        Ok(Draft::edit(comment))
    } else if let Some(code) = view.code_at_cursor() {
        diff::anchor(&view.file, code)
            .map(|anchor| Draft::new(Subject::new(&view.file, anchor, &app.git_state)))
            .ok_or("the file no longer has this line")
    } else {
        Err("move to a line of code to comment")
    };
    match draft {
        Ok(draft) => rerender(app, Some(draft)),
        Err(hint) => app.notice = Some(Notice::Hint(hint.into())),
    }
}

/// Starts a reply to the comment at the cursor.
fn start_reply(app: &mut App) {
    let AppView::Diff(view) = &app.view else {
        return;
    };
    match view.comment_at_cursor().map(Draft::reply) {
        Some(draft) => rerender(app, Some(draft)),
        None => app.notice = Some(Notice::Hint("move to a comment to reply to it".into())),
    }
}

/// Saves the comment or reply being written. It stays open if that fails.
fn save_draft(app: &mut App) {
    let Some(draft) = open_draft(app).cloned() else {
        return;
    };
    let saved = match draft.finish() {
        Outcome::Put(comment) => app.comment_store.put(comment),
        Outcome::Remove => app.comment_store.remove(draft.id),
        Outcome::Reply { to, reply } => app.comment_store.reply(to, reply),
        Outcome::Nothing => return close_draft(app),
    };
    match saved {
        Ok(comments) => {
            app.comments = comments;
            close_draft(app);
        }
        Err(e) => app.notice = Some(save_failed(&e)),
    }
}

/// Whether the open diff's file has no changes anymore. The diff then only stays
/// for the comment being written on it.
fn is_file_gone(app: &App) -> bool {
    match &app.view {
        AppView::Diff(view) => app.git_state.shown_file(&view.file.id()).is_none(),
        AppView::List => false,
    }
}

/// Closes the comment being written, and also the diff if its file is gone. The
/// cursor goes to the comment as it is saved, or to its line if there is none.
fn close_draft(app: &mut App) {
    let edited = open_draft(app).map(|draft| draft.id);
    if is_file_gone(app) {
        app.view = AppView::List;
    } else {
        close_remark(app, edited);
    }
}

fn delete_comment_at_cursor(app: &mut App) {
    let AppView::Diff(view) = &app.view else {
        return;
    };
    let next = view.neighbour_comment();
    let Some(id) = view.comment_at_cursor().map(|comment| comment.id) else {
        app.notice = Some(Notice::Hint("move to a comment to delete it".into()));
        return;
    };
    match app.comment_store.remove(id) {
        Ok(comments) => app.comments = comments,
        Err(e) => {
            app.notice = Some(save_failed(&e));
            return;
        }
    }
    close_remark(app, next);
}

/// Resolves the comment at the cursor, or reopens it.
fn toggle_resolved_at_cursor(app: &mut App) {
    let AppView::Diff(view) = &app.view else {
        return;
    };
    let Some(comment) = view.comment_at_cursor() else {
        app.notice = Some(Notice::Hint("move to a comment to resolve it".into()));
        return;
    };
    let (id, status) = (comment.id, comment.status.toggled());
    let updated = app.comment_store.update(|comments| {
        if let Some(comment) = comments.iter_mut().find(|c| c.id == id) {
            comment.status = status;
        }
    });
    match updated {
        Ok(updated) => app.comments = updated.comments,
        Err(e) => {
            app.notice = Some(save_failed(&e));
            return;
        }
    }
    close_remark(app, Some(id));
}

/// Collapses the comment at the cursor, or expands it.
fn toggle_fold_at_cursor(app: &mut App) {
    let AppView::Diff(view) = &app.view else {
        return;
    };
    let Some(comment) = view.comment_at_cursor() else {
        app.notice = Some(Notice::Hint("move to a comment to collapse it".into()));
        return;
    };
    let id = comment.id;
    let fold = app.folds.of(comment).toggled();
    app.folds.set(comment, fold);
    close_remark(app, Some(id));
}

/// Collapses all comments, or expands them if they all are collapsed.
fn toggle_all_folds(app: &mut App) {
    let AppView::Diff(view) = &app.view else {
        return;
    };
    let at_cursor = view.comment_at_cursor().map(|comment| comment.id);
    let mut comments = app.comments.iter();
    let fold = if comments.any(|c| app.folds.of(c) == Fold::Expanded) {
        Fold::Collapsed
    } else {
        Fold::Expanded
    };
    for comment in &app.comments {
        app.folds.set(comment, fold);
    }
    close_remark(app, at_cursor);
}

/// Renders the open diff after the draft or a comment at the cursor went away,
/// with the cursor on the comment `next`, or else on the line it was at.
fn close_remark(app: &mut App, next: Option<CommentId>) {
    let AppView::Diff(view) = &app.view else {
        return;
    };
    let line = view.line_at_cursor();
    rerender(app, None);
    let AppView::Diff(view) = &mut app.view else {
        return;
    };
    let comment = next.and_then(|id| view.row_of_comment(id));
    // The line itself may be hidden now, if only the comment kept it visible.
    if let Some(row) = comment.or_else(|| view.row_of_line(line?)) {
        view.cursor = row;
    }
}

/// Copies the open comments as markdown.
fn copy_comments(app: &mut App) {
    let open = Export::Open.pick(&app.comments).count();
    if open == 0 {
        let hint = format!("{} to copy", none_to_export(&app.comments));
        app.notice = Some(Notice::Hint(hint));
        return;
    }
    let markdown = comment::to_markdown(&app.comments, &app.git_state, Export::Open);
    app.notice = Some(match clipboard::copy(&markdown) {
        Ok(()) => Notice::Done(format!("copied {}", comment::count_label(open))),
        Err(e) => Notice::Failed(format!("can't copy: {e}")),
    });
}

/// The file of the open diff, or else the one selected in the list.
fn selected_file(app: &App) -> Option<&ChangedFile> {
    match &app.view {
        AppView::Diff(view) => Some(&view.file),
        AppView::List => app.git_state.file_at_row(app.list_state.selected()?),
    }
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
    fn new(file: ChangedFile, rows: Vec<diff::DiffRow>) -> Self {
        let first_gap = rows.iter().position(is_gap);
        DiffView {
            file,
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
        self.rows.get_mut(self.cursor)?.draft_mut()
    }

    /// The comment under the cursor, or else the one on the line under the
    /// cursor. One that is resolved, or whose line has changed, only counts if
    /// the cursor is on it, so that the line that is there now can get its own.
    fn comment_at_cursor(&self) -> Option<&Comment> {
        let mut rows = self.rows.get(self.cursor..)?.iter();
        match rows.next()?.remark() {
            Some(placed) => placed.comment(),
            None => rows
                .map_while(diff::DiffRow::remark)
                .filter_map(|placed| {
                    let comment = placed.comment()?;
                    (placed.placement.fit == snippet::Fit::Same).then_some(comment)
                })
                .find(|comment| comment.status == Status::Open),
        }
    }

    fn code_at_cursor(&self) -> Option<&diff::CodeLine> {
        match self.rows.get(self.cursor)? {
            diff::DiffRow::Code { code, .. } => Some(code),
            _ => None,
        }
    }

    /// The line under the cursor, or the one the remark under the cursor is on.
    fn line_at_cursor(&self) -> Option<diff::LineAt> {
        let mut rows = self.rows.get(..=self.cursor)?.iter();
        match rows.rfind(|row| !row.is_remark())? {
            diff::DiffRow::Code { code, .. } => Some(code.at),
            _ => None,
        }
    }

    /// If the cursor is on a comment: the one below it on the same line, or else
    /// the one above it.
    fn neighbour_comment(&self) -> Option<CommentId> {
        let id_at = |row: usize| Some(self.rows.get(row)?.remark()?.comment()?.id);
        id_at(self.cursor)?;
        id_at(self.cursor + 1).or_else(|| id_at(self.cursor.checked_sub(1)?))
    }

    fn row_of_comment(&self, id: CommentId) -> Option<usize> {
        let mut rows = self.rows.iter();
        rows.position(|row| {
            let comment = row.remark().and_then(diff::PlacedRemark::comment);
            comment.is_some_and(|comment| comment.id == id)
        })
    }

    /// The row of a line of code, or of the gap bar that hides it.
    fn row_of_line(&self, at: diff::LineAt) -> Option<usize> {
        let mut rows = self.rows.iter();
        rows.position(|row| match row {
            diff::DiffRow::Code { code, .. } => code.at == at,
            _ => row
                .hidden_lines()
                .is_some_and(|hidden| hidden.contains(&at.new_line())),
        })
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
        app.view = AppView::Diff(DiffView::new(file.clone(), render_diff(app, file, None)));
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
    use crate::comment::Purpose;
    use crate::testing::TempDir;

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
    fn find_row_follows_renames() {
        let renamed = file("new.rs", |edit| {
            Change::Staged(Edit {
                kind: EditKind::Renamed {
                    from: "old.rs".into(),
                },
                ..edit
            })
        });
        // Renamed in the index and edited since. Rows: 1 staged, 3 unstaged.
        let state = GitState {
            files: vec![renamed, file("new.rs", Change::Unstaged)],
        };
        assert_eq!(state.find_row(&id("old.rs", Section::Unstaged)), Some(3));
        assert_eq!(state.find_row(&id("old.rs", Section::Staged)), Some(1));
        assert_eq!(state.find_row(&id("other.rs", Section::Staged)), None);
    }

    /// An app showing `a.rs` and `b.rs`, with an empty comment store in `dir`.
    /// Neither file exists, so their diffs hold nothing but comments.
    fn app(dir: &TempDir) -> App {
        App {
            git_state: two_files(),
            branch: "main".into(),
            list_state: ListState::default().with_selected(Some(1)),
            view: AppView::List,
            long_lines: LongLines::Wrap,
            expansions: HashMap::new(),
            folds: Folds::default(),
            comments: Vec::new(),
            comment_store: comment::Store::new(dir.path()),
            notice: None,
            watch_error: None,
        }
    }

    fn two_files() -> GitState {
        GitState {
            files: vec![
                file("a.rs", Change::Unstaged),
                file("b.rs", Change::Unstaged),
            ],
        }
    }

    /// Opens the diff of the selected file with a comment being written.
    fn open_with_draft(app: &mut App) {
        open_diff(app);
        let file = selected_file(app).unwrap().clone();
        let code = ["one", "two"];
        let anchor = diff::Anchor {
            at: diff::LineAt::New(1),
            snippet: snippet::Snippet::of(1, &code),
        };
        let subject = Subject::new(&file, anchor, &app.git_state);
        rerender(app, Some(Draft::new(subject)));
        assert!(open_draft(app).is_some());
    }

    /// Types `text` and returns what drift was asked to do besides.
    fn type_text(app: &mut App, text: &str) -> Vec<KeyAction> {
        let keys = text.chars().map(|c| KeyEvent::from(KeyCode::Char(c)));
        keys.map(|key| handle_key(app, key))
            .filter(|action| !matches!(action, KeyAction::None))
            .collect()
    }

    #[test]
    fn typing_goes_on_when_the_file_is_gone() {
        let dir = TempDir::new("gone");
        let mut app = app(&dir);
        open_with_draft(&mut app);
        assert!(type_text(&mut app, "a qu").is_empty());
        let only_b = GitState {
            files: vec![file("b.rs", Change::Unstaged)],
        };
        show_state(&mut app, only_b);
        // In the list these would quit, stage and open the editor.
        assert!(type_text(&mut app, "ick eye").is_empty());
        assert!(is_file_gone(&app));
        handle_key(&mut app, KeyEvent::from(KeyCode::Enter));
        assert!(matches!(app.view, AppView::List));
        assert_eq!(app.comments.len(), 1);
        assert_eq!(app.comments[0].text, "a quick eye");
        assert_eq!(app.comments[0].subject.file, id("a.rs", Section::Unstaged));
    }

    #[test]
    fn draft_survives_a_file_that_comes_back() {
        let dir = TempDir::new("back");
        let mut app = app(&dir);
        open_with_draft(&mut app);
        type_text(&mut app, "half ");
        show_state(&mut app, GitState::default());
        show_state(&mut app, two_files());
        type_text(&mut app, "typed");
        assert_eq!(selected_file(&app).unwrap().path, "a.rs");
        handle_key(&mut app, KeyEvent::from(KeyCode::Enter));
        assert!(matches!(app.view, AppView::Diff(_)));
        assert_eq!(app.comments[0].text, "half typed");
    }

    #[test]
    fn edited_comment_is_not_doubled_when_its_file_is_staged() {
        let dir = TempDir::new("staged");
        let mut app = app(&dir);
        open_with_draft(&mut app);
        type_text(&mut app, "first");
        handle_key(&mut app, KeyEvent::from(KeyCode::Enter));
        handle_key(&mut app, KeyEvent::from(KeyCode::Char('c')));
        type_text(&mut app, " second");
        let staged = GitState {
            files: vec![file("a.rs", Change::Staged)],
        };
        show_state(&mut app, staged);
        handle_key(&mut app, KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.comments.len(), 1);
        assert_eq!(app.comments[0].text, "first second");
        assert_eq!(app.comments[0].subject.file, id("a.rs", Section::Staged));
    }

    #[test]
    fn edited_comment_is_not_doubled_when_a_rename_is_undone() {
        let dir = TempDir::new("renamed");
        let mut app = app(&dir);
        open_with_draft(&mut app);
        type_text(&mut app, "first");
        handle_key(&mut app, KeyEvent::from(KeyCode::Enter));
        let renamed = file("c.rs", |edit| {
            Change::Staged(Edit {
                kind: EditKind::Renamed {
                    from: "a.rs".into(),
                },
                ..edit
            })
        });
        show_state(
            &mut app,
            GitState {
                files: vec![renamed],
            },
        );
        assert_eq!(app.comments[0].subject.file, id("c.rs", Section::Staged));
        handle_key(&mut app, KeyEvent::from(KeyCode::Char('c')));
        type_text(&mut app, " second");
        show_state(&mut app, two_files());
        assert_eq!(selected_file(&app).unwrap().path, "a.rs");
        handle_key(&mut app, KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.comments.len(), 1);
        assert_eq!(app.comments[0].text, "first second");
        assert_eq!(app.comments[0].subject.file, id("a.rs", Section::Unstaged));
    }

    #[test]
    fn cursor_goes_back_to_the_line_of_a_closed_comment() {
        let dir = TempDir::new("cursor");
        let mut app = app(&dir);
        let path = dir.path().join("new.txt");
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let path = path.to_str().unwrap().to_string();
        let change = Change::Untracked;
        app.git_state.files = vec![ChangedFile { path, change }];
        open_diff(&mut app);
        let line_at_cursor = |app: &App| match &app.view {
            AppView::Diff(view) => view.code_at_cursor().map(|code| code.text.clone()),
            AppView::List => None,
        };
        let press = |app: &mut App, code| {
            handle_key(app, KeyEvent::from(code));
        };
        // On the last row, and on one in the middle.
        for (moves, line) in [("G", "three"), ("Gk", "two")] {
            type_text(&mut app, moves);
            type_text(&mut app, "cno");
            press(&mut app, KeyCode::Esc);
            assert_eq!(line_at_cursor(&app).as_deref(), Some(line));
            type_text(&mut app, "cyes");
            press(&mut app, KeyCode::Enter);
            assert_eq!(line_at_cursor(&app), None, "on the saved comment");
            assert_eq!(app.comments[0].subject.anchor.snippet.line(), line);
            type_text(&mut app, "d");
            assert_eq!(line_at_cursor(&app).as_deref(), Some(line));
        }
    }

    #[test]
    fn cursor_stays_with_the_comments_of_a_line() {
        let dir = TempDir::new("two-comments");
        let mut app = app(&dir);
        let path = dir.path().join("new.txt");
        let path = path.to_str().unwrap().to_string();
        let show = |app: &mut App, text: &str| {
            std::fs::write(&path, text).unwrap();
            let (path, change) = (path.clone(), Change::Untracked);
            let files = vec![ChangedFile { path, change }];
            show_state(app, GitState { files });
        };
        // What the comment under the cursor says, or the line.
        let at_cursor = |app: &App| match &app.view {
            AppView::Diff(view) => match view.code_at_cursor() {
                Some(code) => code.text.clone(),
                None => view.comment_at_cursor().unwrap().text.clone(),
            },
            AppView::List => String::new(),
        };
        let press = |app: &mut App, code| {
            handle_key(app, KeyEvent::from(code));
        };
        show(&mut app, "one\ntwo\nthree\n");
        app.list_state.select(Some(1));
        open_diff(&mut app);
        type_text(&mut app, "Gkcfirst");
        press(&mut app, KeyCode::Enter);
        // The first comment is marked now, so that the line can get another.
        show(&mut app, "one\ntwo!\nthree\n");
        type_text(&mut app, "kcno");
        press(&mut app, KeyCode::Esc);
        assert_eq!(at_cursor(&app), "two!");
        type_text(&mut app, "csecond");
        press(&mut app, KeyCode::Enter);
        assert_eq!(at_cursor(&app), "second");
        type_text(&mut app, "kc!");
        press(&mut app, KeyCode::Enter);
        assert_eq!(at_cursor(&app), "first!");
        type_text(&mut app, "d");
        assert_eq!(at_cursor(&app), "second");
        type_text(&mut app, "d");
        assert_eq!(at_cursor(&app), "two!");
        assert_eq!(app.comments, vec![]);
    }

    #[test]
    fn reply_is_written_under_a_comment() {
        let dir = TempDir::new("reply");
        let mut app = app(&dir);
        open_with_draft(&mut app);
        type_text(&mut app, "why?");
        handle_key(&mut app, KeyEvent::from(KeyCode::Enter));
        type_text(&mut app, "rR");
        // One from a tool arrives while the reviewer is typing.
        let id = app.comments[0].id.to_string();
        let change = AnswerChange::Reply(read_reply(Author::Agent, "because").unwrap());
        answer_comment(&app.comment_store, Answer { id, change }).unwrap();
        show_state(&mut app, two_files());
        let shown = open_draft(&mut app).map(|draft| match &draft.purpose {
            Purpose::Reply(to) => to.replies.len(),
            Purpose::New | Purpose::Edit(_) => 0,
        });
        assert_eq!(shown, Some(1));
        type_text(&mut app, "but why?");
        handle_key(&mut app, KeyEvent::from(KeyCode::Enter));

        let comment = &app.comments[0];
        assert_eq!(
            (comment.text.as_str(), comment.status),
            ("why?", Status::Open)
        );
        let replies: Vec<(Author, &str)> = comment
            .replies
            .iter()
            .map(|r| (r.author.clone(), r.text.as_str()))
            .collect();
        let expected = [(Author::Agent, "because"), (Author::Reviewer, "but why?")];
        assert_eq!(replies, expected);
    }

    #[test]
    fn comments_collapse_and_expand() {
        let dir = TempDir::new("fold");
        let mut app = app(&dir);
        open_with_draft(&mut app);
        type_text(&mut app, "why?");
        handle_key(&mut app, KeyEvent::from(KeyCode::Enter));
        let collapsed = |app: &App| match &app.view {
            AppView::Diff(view) => view.rows[view.cursor]
                .remark()
                .map(|placed| matches!(placed.remark, Remark::Collapsed(_))),
            AppView::List => None,
        };
        // The cursor stays on the comment through all of these.
        for (key, expected) in [
            ('z', true),
            ('z', false),
            ('Z', true),
            ('Z', false),
            // Resolved, then reopened.
            ('r', true),
            ('r', false),
        ] {
            type_text(&mut app, &key.to_string());
            assert_eq!(collapsed(&app), Some(expected), "after {key}");
        }
    }

    #[test]
    fn hidden_line_is_found_at_the_gap_that_hides_it() {
        let code = |number: usize| diff::DiffRow::Code {
            line: Line::default(),
            indent: 0,
            code: diff::CodeLine {
                at: diff::LineAt::New(number),
                text: String::new(),
            },
        };
        let gap = |lines| diff::DiffRow::Gap {
            gap: diff::Gap {
                lines,
                context: String::new(),
            },
            bar: diff::Bar::Single,
        };
        let rows = vec![gap(1..5), code(5), gap(6..50), code(50)];
        let view = DiffView::new(file("a.rs", Change::Unstaged), rows);
        let row_of = |number| view.row_of_line(diff::LineAt::New(number));
        assert_eq!([3, 5, 20, 50].map(row_of), [0, 1, 2, 3].map(Some));
        assert_eq!(row_of(51), None);
    }

    #[test]
    fn ctrl_c_cancels_a_comment_before_it_quits() {
        let dir = TempDir::new("ctrl-c");
        let mut app = app(&dir);
        open_with_draft(&mut app);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(matches!(handle_key(&mut app, ctrl_c), KeyAction::None));
        assert!(open_draft(&mut app).is_none());
        assert!(matches!(handle_key(&mut app, ctrl_c), KeyAction::Quit));
    }

    #[test]
    fn draft_stays_open_when_saving_fails() {
        let dir = TempDir::new("fails");
        let mut app = app(&dir);
        open_with_draft(&mut app);
        type_text(&mut app, "keep me");
        let path = app.comment_store.path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not json").unwrap();
        show_state(&mut app, GitState::default());
        handle_key(&mut app, KeyEvent::from(KeyCode::Enter));
        assert!(matches!(app.notice, Some(Notice::Failed(_))));
        app.comment_store.clear().unwrap();
        handle_key(&mut app, KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.comments[0].text, "keep me");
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
