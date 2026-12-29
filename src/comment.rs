//! Review comments on lines of the diff.
//!
//! Comments are kept in a JSON file inside the repository's git directory, so
//! they outlive drift without showing up in git. Each change locks the file and
//! reads it again, so several drifts, and `drift comments`, can share it.

use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::fs::{self, File};
use std::hash::{BuildHasher, RandomState};
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde::{Deserialize, Serialize};
use unicode_segmentation::UnicodeSegmentation;

use crate::diff::{self, Anchor, LineAt, PlacedRemark, Placement};
use crate::snippet::Fit;
use crate::wrap::{prose_width, wrap_words};
use crate::{ChangedFile, FileId, GitState, RowState, Section, theme};

/// Tells comments apart, also those with the same text on the same line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CommentId(u64);

impl CommentId {
    fn random() -> Self {
        CommentId(RandomState::new().hash_one(()))
    }
}

/// The short form that `drift comments` prints and takes.
impl fmt::Display for CommentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:08x}", self.0 & 0xffff_ffff)
    }
}

/// What a comment is about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subject {
    /// The file's entry in the list, kept up to date by [`follow_files`].
    pub file: FileId,
    /// The file's path in the last commit, which is another one if it was
    /// renamed since. Kept up to date likewise, for as long as the file exists.
    committed_as: String,
    pub anchor: Anchor,
}

impl Subject {
    pub fn new(file: &ChangedFile, anchor: Anchor, state: &GitState) -> Self {
        Subject {
            file: file.id(),
            committed_as: state.committed_path(file).to_string(),
            anchor,
        }
    }

    fn move_to(&mut self, file: &ChangedFile, state: &GitState) {
        self.file = file.id();
        self.committed_as = state.committed_path(file).to_string();
    }

    /// Moves to the entry the file has in the list now, if it has one.
    fn follow_file(&mut self, state: &GitState) {
        if let Some(file) = state.shown_file(&self.file) {
            self.move_to(file, state);
        } else if fs::symlink_metadata(&self.file.path).is_ok() {
            // It has no changes, so the last commit has it under this name.
            self.committed_as.clone_from(&self.file.path);
        } else if !state.is_new(&self.committed_as) {
            // Renamed back, or to yet another name: git knows either only by the
            // committed one. A new file with that name is another file.
            let committed = FileId {
                path: self.committed_as.clone(),
                section: self.file.section,
            };
            if let Some(file) = state.shown_file(&committed) {
                self.move_to(file, state);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comment {
    pub id: CommentId,
    pub subject: Subject,
    pub text: String,
    /// `None` if it was written before times were kept, or the clock can't tell.
    #[serde(default)]
    pub written: Option<Timestamp>,
    /// Absent in files written before comments had replies.
    #[serde(default)]
    pub replies: Vec<Reply>,
    #[serde(default)]
    pub status: Status,
}

/// An answer to a comment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    /// Only tools could reply in files written before authors were kept.
    #[serde(default)]
    pub author: Author,
    pub text: String,
    /// `None` as for a comment.
    #[serde(default)]
    pub written: Option<Timestamp>,
}

/// A moment, in seconds since 1970.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timestamp(u64);

impl Timestamp {
    /// `None` if the clock is set to before 1970.
    pub fn now() -> Option<Self> {
        let since = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        Some(Timestamp(since.as_secs()))
    }

    /// How long before `now` this was, such as `5m`.
    fn age(self, now: Timestamp) -> String {
        const MINUTE: u64 = 60;
        const HOUR: u64 = 60 * MINUTE;
        const DAY: u64 = 24 * HOUR;
        match now.0.saturating_sub(self.0) {
            seconds if seconds < MINUTE => "now".into(),
            seconds if seconds < HOUR => format!("{}m", seconds / MINUTE),
            seconds if seconds < DAY => format!("{}h", seconds / HOUR),
            seconds => format!("{}d", seconds / DAY),
        }
    }
}

/// The age of what was written at `written`, if both times are known.
fn age_of(written: Option<Timestamp>, now: Option<Timestamp>) -> Option<String> {
    Some(written?.age(now?))
}

/// Who wrote a reply.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Author {
    /// Through `drift comments`, without giving a name.
    #[default]
    Agent,
    /// Through `drift comments`, under this name.
    Named(String),
    /// In drift itself, where all comments are written too.
    Reviewer,
}

/// Whether a comment still asks for something.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    #[default]
    Open,
    Resolved,
}

impl Status {
    pub fn toggled(self) -> Self {
        match self {
            Status::Open => Status::Resolved,
            Status::Resolved => Status::Open,
        }
    }
}

/// A comment, or a reply to one, being written.
#[derive(Debug, Clone)]
pub struct Draft {
    /// That of the comment being edited or replied to, or a new one.
    pub id: CommentId,
    pub subject: Subject,
    pub input: Input,
    pub purpose: Purpose,
}

/// What the text of a draft becomes.
#[derive(Debug, Clone)]
pub enum Purpose {
    /// The text of a new comment.
    New,
    /// The new text of a comment, shown above the replies it has.
    Edit(Box<Comment>),
    /// A reply, shown below what it answers.
    Reply(Box<Comment>),
}

/// What saving a draft does.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// Adds the comment, or takes the place of the one with its id.
    Put(Comment),
    /// Deletes the comment, as its text was cleared.
    Remove,
    Reply {
        to: Comment,
        reply: Reply,
    },
    /// Nothing, as no reply was written.
    Nothing,
}

impl Draft {
    pub fn new(subject: Subject) -> Self {
        Draft {
            id: CommentId::random(),
            subject,
            input: Input::default(),
            purpose: Purpose::New,
        }
    }

    pub fn edit(comment: &Comment) -> Self {
        Draft {
            id: comment.id,
            subject: comment.subject.clone(),
            input: Input::new(comment.text.clone()),
            purpose: Purpose::Edit(Box::new(comment.clone())),
        }
    }

    pub fn reply(comment: &Comment) -> Self {
        Draft {
            id: comment.id,
            subject: comment.subject.clone(),
            input: Input::default(),
            purpose: Purpose::Reply(Box::new(comment.clone())),
        }
    }

    /// Takes in the replies that came while this was being written.
    pub fn refresh(&mut self, comments: &[Comment]) {
        let Some(now) = comments.iter().find(|c| c.id == self.id) else {
            return;
        };
        match &mut self.purpose {
            Purpose::New => {}
            Purpose::Edit(old) | Purpose::Reply(old) => old.as_mut().clone_from(now),
        }
    }

    pub fn finish(&self) -> Outcome {
        let text = self.input.text.trim().to_string();
        let comment = |text, written, replies| {
            Outcome::Put(Comment {
                id: self.id,
                subject: self.subject.clone(),
                text,
                written,
                replies,
                status: Status::Open,
            })
        };
        match &self.purpose {
            Purpose::New | Purpose::Edit(_) if text.is_empty() => Outcome::Remove,
            Purpose::New => comment(text, Timestamp::now(), Vec::new()),
            Purpose::Edit(old) => comment(text, old.written, old.replies.clone()),
            Purpose::Reply(_) if text.is_empty() => Outcome::Nothing,
            Purpose::Reply(to) => Outcome::Reply {
                to: Comment {
                    subject: self.subject.clone(),
                    ..(**to).clone()
                },
                reply: Reply {
                    author: Author::Reviewer,
                    text,
                    written: Timestamp::now(),
                },
            },
        }
    }
}

/// What stands under a line of the diff.
#[derive(Debug, Clone)]
pub enum Remark {
    Comment(Box<Comment>),
    /// A comment and its replies on one row.
    Collapsed(Box<Comment>),
    Draft(Box<Draft>),
}

impl Remark {
    pub fn anchor(&self) -> &Anchor {
        match self {
            Remark::Comment(comment) | Remark::Collapsed(comment) => &comment.subject.anchor,
            Remark::Draft(draft) => &draft.subject.anchor,
        }
    }
}

// ---------------------------------------------------------------------------
// Folding
// ---------------------------------------------------------------------------

/// Whether a comment's box is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fold {
    Collapsed,
    Expanded,
}

impl Fold {
    pub fn toggled(self) -> Self {
        match self {
            Fold::Collapsed => Fold::Expanded,
            Fold::Expanded => Fold::Collapsed,
        }
    }
}

/// A fold the reviewer chose, and the comment as it was then.
#[derive(Debug)]
struct Chosen {
    fold: Fold,
    of: Comment,
}

/// Which comments are collapsed. Resolved ones are unless chosen otherwise, and
/// a choice lasts until the comment's text, replies or status change, so that
/// nothing new stays out of sight.
#[derive(Debug, Default)]
pub struct Folds(HashMap<CommentId, Chosen>);

impl Folds {
    pub fn of(&self, comment: &Comment) -> Fold {
        let chosen = self.0.get(&comment.id).filter(|chosen| {
            let then = &chosen.of;
            (&then.text, &then.replies, then.status)
                == (&comment.text, &comment.replies, comment.status)
        });
        match (chosen, comment.status) {
            (Some(chosen), _) => chosen.fold,
            (None, Status::Open) => Fold::Expanded,
            (None, Status::Resolved) => Fold::Collapsed,
        }
    }

    pub fn set(&mut self, comment: &Comment, fold: Fold) {
        let of = comment.clone();
        self.0.insert(comment.id, Chosen { fold, of });
    }
}

// ---------------------------------------------------------------------------
// Text input
// ---------------------------------------------------------------------------

/// Text with a caret in it.
#[derive(Debug, Clone, Default)]
pub struct Input {
    text: String,
    /// Byte offset the next character goes to; always between graphemes.
    caret: usize,
}

impl Input {
    pub fn text(&self) -> &str {
        &self.text
    }

    fn new(text: String) -> Self {
        Input {
            caret: text.len(),
            text,
        }
    }

    /// Inserts typed or pasted text. Terminals paste line ends as `\r`; other
    /// control characters can't be drawn and are left out.
    pub fn insert(&mut self, text: &str) {
        let clean: String = text
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\t', "    ")
            .chars()
            .filter(|&c| c == '\n' || !c.is_control())
            .collect();
        self.text.insert_str(self.caret, &clean);
        self.caret += clean.len();
    }

    pub fn left(&mut self) {
        let before = self.text[..self.caret].graphemes(true).next_back();
        self.caret -= before.map_or(0, str::len);
    }

    pub fn right(&mut self) {
        let after = self.text[self.caret..].graphemes(true).next();
        self.caret += after.map_or(0, str::len);
    }

    /// Moves to the start of the caret's line.
    pub fn home(&mut self) {
        self.caret = self.text[..self.caret].rfind('\n').map_or(0, |i| i + 1);
    }

    /// Moves to the end of the caret's line.
    pub fn end(&mut self) {
        let rest = &self.text[self.caret..];
        self.caret += rest.find('\n').unwrap_or(rest.len());
    }

    pub fn backspace(&mut self) {
        let end = self.caret;
        self.left();
        self.text.drain(self.caret..end);
    }

    pub fn delete(&mut self) {
        let start = self.caret;
        self.right();
        self.text.drain(start..self.caret);
        self.caret = start;
    }
}

// ---------------------------------------------------------------------------
// Box in the diff
// ---------------------------------------------------------------------------

/// Columns a box is indented by.
const INDENT: usize = 4;
/// Widest a box gets; prose is hard to read in longer rows.
const MAX_WIDTH: usize = 90;
/// Columns between a side of a box and its text.
const PADDING: usize = 1;

/// Columns between the sides of a box on a screen of `columns`.
fn inner_width(columns: usize) -> usize {
    let sides = 2;
    columns
        .saturating_sub(INDENT)
        .min(MAX_WIDTH)
        .saturating_sub(sides)
        .max(1 + 2 * PADDING)
}

/// Columns for the text of a box on a screen of `columns`.
fn text_width(columns: usize) -> usize {
    inner_width(columns) - 2 * PADDING
}

/// Where a label stands in a box's border.
#[derive(Clone, Copy)]
enum LabelSide {
    Left,
    Right,
}

struct Corners {
    left: char,
    right: char,
}

const TOP: Corners = Corners {
    left: '┌',
    right: '┐',
};
const DIVIDER: Corners = Corners {
    left: '├',
    right: '┤',
};
const BOTTOM: Corners = Corners {
    left: '└',
    right: '┘',
};

/// A border `inner` columns wide between its corners, with a label if there is
/// one and it fits.
fn border(
    corners: &Corners,
    label: Vec<Span<'static>>,
    side: LabelSide,
    inner: usize,
) -> Vec<Span<'static>> {
    let mut framed = Vec::new();
    if !label.is_empty() {
        let (before, after) = match side {
            LabelSide::Left => ("─ ", " "),
            LabelSide::Right => (" ", " ─"),
        };
        framed.push(Span::raw(before));
        framed.extend(label);
        framed.push(Span::raw(after));
    }
    let used: usize = framed.iter().map(Span::width).sum();
    let (framed, dashes) = match inner.checked_sub(used) {
        Some(left) => (framed, left),
        None => (Vec::new(), inner),
    };
    let dashes = Span::raw("─".repeat(dashes));

    let mut spans = vec![Span::raw(corners.left.to_string())];
    match side {
        LabelSide::Left => {
            spans.extend(framed);
            spans.push(dashes);
        }
        LabelSide::Right => {
            spans.push(dashes);
            spans.extend(framed);
        }
    }
    spans.push(Span::raw(corners.right.to_string()));
    spans
}

/// A key and what it does.
struct Hint {
    key: &'static str,
    action: &'static str,
}

/// Hints such as `d delete`, as shown in a box's border.
fn hint_spans(hints: &[Hint]) -> Vec<Span<'static>> {
    let t = theme::current();
    let key_style = Style::default().fg(t.accent).add_modifier(Modifier::BOLD);
    let mut spans = Vec::new();
    for Hint { key, action } in hints {
        if !spans.is_empty() {
            spans.push(Span::raw("  "));
        }
        spans.push(Span::styled(*key, key_style));
        let action = format!(" {action}");
        spans.push(Span::styled(action, Style::default().fg(t.dim)));
    }
    spans
}

/// A row of a box's text, with the grapheme at the caret, if it is in this
/// row, in reverse video.
fn text_spans(text: &str, row: Range<usize>, caret: Option<usize>) -> Vec<Span<'static>> {
    let style = Style::default().fg(theme::current().text);
    let Some(caret) = caret else {
        return vec![Span::styled(text[row].to_string(), style)];
    };
    let at_caret = text[caret..row.end].graphemes(true).next();
    let after = caret + at_caret.map_or(0, str::len);
    vec![
        Span::styled(text[row.start..caret].to_string(), style),
        Span::styled(
            at_caret.unwrap_or(" ").to_string(),
            style.add_modifier(Modifier::REVERSED),
        ),
        Span::styled(text[after..row.end].to_string(), style),
    ]
}

/// The row of `rows` the caret is in.
fn caret_in(rows: &[Range<usize>], caret: usize) -> usize {
    rows.iter()
        .rposition(|row| row.start <= caret)
        .expect("the first row starts at 0")
}

/// A part of a box: its text, under a divider if it is a reply.
struct Part<'a> {
    /// Set for a reply.
    heading: Option<Heading<'a>>,
    text: &'a str,
    /// Set in the part being written.
    caret: Option<usize>,
}

/// What a reply's divider says.
struct Heading<'a> {
    author: &'a str,
    written: Option<Timestamp>,
}

impl<'a> Part<'a> {
    fn reply(reply: &'a Reply) -> Self {
        Part {
            heading: Some(Heading {
                author: author_label(&reply.author),
                written: reply.written,
            }),
            text: &reply.text,
            caret: None,
        }
    }
}

fn author_label(author: &Author) -> &str {
    match author {
        Author::Named(name) => name,
        Author::Agent => "agent",
        Author::Reviewer => "you",
    }
}

/// The parts of a comment's box: its text, then the replies.
fn comment_parts<'a>(text: &'a str, caret: Option<usize>, replies: &'a [Reply]) -> Vec<Part<'a>> {
    let first = Part {
        heading: None,
        text,
        caret,
    };
    std::iter::once(first)
        .chain(replies.iter().map(Part::reply))
        .collect()
}

fn draft_parts(draft: &Draft) -> Vec<Part<'_>> {
    let (text, caret) = (&draft.input.text, Some(draft.input.caret));
    match &draft.purpose {
        Purpose::New => comment_parts(text, caret, &[]),
        Purpose::Edit(old) => comment_parts(text, caret, &old.replies),
        Purpose::Reply(to) => {
            let mut parts = comment_parts(&to.text, None, &to.replies);
            parts.push(Part {
                heading: Some(Heading {
                    author: author_label(&Author::Reviewer),
                    written: None,
                }),
                text,
                caret,
            });
            parts
        }
    }
}

/// A box's label: the author, how old it is, and `notes`. The age goes if there
/// is no room for it, as the notes matter more.
fn heading(
    author: Span<'static>,
    age: Option<String>,
    notes: Vec<Span<'static>>,
    inner: usize,
) -> Vec<Span<'static>> {
    let mut spans = vec![author];
    spans.extend(notes);
    if let Some(age) = age {
        let style = Style::default().fg(theme::current().dim);
        let age = Span::styled(format!(" · {age}"), style);
        // The dash and spaces around a label.
        let used: usize = spans.iter().map(Span::width).sum();
        if used + age.width() + 3 <= inner {
            spans.insert(1, age);
        }
    }
    spans
}

/// The screen row of a draft's box that holds its caret.
pub fn caret_row(draft: &Draft, columns: usize) -> usize {
    // The top border comes first.
    let mut above = 1;
    for part in draft_parts(draft) {
        above += usize::from(part.heading.is_some());
        let rows = wrap_words(part.text, text_width(columns));
        match part.caret {
            Some(caret) => return above + caret_in(&rows, caret),
            None => above += rows.len(),
        }
    }
    unreachable!("a draft's box has a part with the caret")
}

/// The rows of a box that hold `text`, with a caret if it is being written.
fn body(text: &str, caret: Option<usize>, columns: usize) -> Vec<Line<'static>> {
    let inner = inner_width(columns);
    let rows = wrap_words(text, text_width(columns));
    let caret_row = caret.map(|caret| caret_in(&rows, caret));
    let mut lines = Vec::new();
    for (i, row) in rows.into_iter().enumerate() {
        let caret = caret.filter(|_| caret_row == Some(i));
        let spans = text_spans(text, row, caret);
        let used: usize = spans.iter().map(|s| prose_width(&s.content)).sum();
        let mut line = vec![Span::raw(format!("│{}", " ".repeat(PADDING)))];
        line.extend(spans);
        // The space a row breaks after may take the padding's column.
        let padding = " ".repeat((inner - PADDING).saturating_sub(used));
        line.push(Span::raw(format!("{padding}│")));
        lines.push(Line::from(line));
    }
    lines
}

/// The one row of a collapsed comment: who wrote it, what became of it and how
/// its text starts.
fn collapsed_line(
    placed: &PlacedRemark,
    comment: &Comment,
    state: RowState,
    columns: usize,
    now: Option<Timestamp>,
) -> Line<'static> {
    let t = theme::current();
    let dim = Style::default().fg(t.dim);
    let author = author_label(&Author::Reviewer);
    let mut spans = vec![Span::styled(
        format!("{}▸ {author}", " ".repeat(INDENT)),
        Style::default().fg(t.accent),
    )];
    if comment.status == Status::Resolved {
        spans.push(Span::styled(" · resolved", Style::default().fg(t.added)));
    }
    if placed.placement.fit == Fit::Changed {
        let style = Style::default().fg(t.modified);
        spans.push(Span::styled(" · line changed since", style));
    }
    match comment.replies.len() {
        0 => {}
        1 => spans.push(Span::styled(" · 1 reply", dim)),
        n => spans.push(Span::styled(format!(" · {n} replies"), dim)),
    }
    // Of what came last.
    let latest = comment
        .replies
        .last()
        .map_or(comment.written, |r| r.written);
    if let Some(age) = age_of(latest, now) {
        spans.push(Span::styled(format!(" · {age}"), dim));
    }

    let hint = match state {
        RowState::UnderCursor => {
            let mut hint = vec![Span::raw("  ")];
            hint.extend(hint_spans(&[Hint {
                key: "z",
                action: "expand",
            }]));
            hint
        }
        RowState::Plain => Vec::new(),
    };
    // Two spaces before the text, and a column for the ellipsis.
    let used: usize = spans.iter().chain(&hint).map(Span::width).sum();
    let room = columns.saturating_sub(used + 3);
    if room > 0 {
        let rows = wrap_words(&comment.text, room);
        let mut start = comment.text[rows[0].clone()].trim_end().to_string();
        if rows.len() > 1 {
            start.push('…');
        }
        spans.push(Span::styled(format!("  {start}"), dim));
    }
    spans.extend(hint);
    Line::from(spans)
}

/// The screen rows of a remark: its text and the replies to it in a box, unless
/// it is collapsed.
pub fn box_lines(
    placed: &PlacedRemark,
    state: RowState,
    columns: usize,
    now: Option<Timestamp>,
) -> Vec<Line<'static>> {
    let t = theme::current();
    let label = |text: String, color: Color| Span::styled(text, Style::default().fg(color));

    // Named by its author, like the replies under it.
    let author = label(author_label(&Author::Reviewer).into(), t.accent);
    let mut notes = Vec::new();
    if let Some(Status::Resolved) = placed.comment().map(|c| c.status) {
        notes.push(label(" · resolved".into(), t.added));
    }
    if placed.placement.fit == Fit::Changed {
        notes.push(label(" · line changed since".into(), t.modified));
    }
    let written = match &placed.remark {
        Remark::Comment(comment) | Remark::Collapsed(comment) => comment.written,
        Remark::Draft(draft) => match &draft.purpose {
            Purpose::New => None,
            Purpose::Edit(old) | Purpose::Reply(old) => old.written,
        },
    };
    let (parts, border_color, footer) = match &placed.remark {
        Remark::Collapsed(comment) => {
            return vec![collapsed_line(placed, comment, state, columns, now)];
        }
        Remark::Draft(draft) => (
            draft_parts(draft),
            t.accent,
            hint_spans(&[
                Hint {
                    key: "⏎",
                    action: "save",
                },
                Hint {
                    key: "esc",
                    action: "cancel",
                },
            ]),
        ),
        Remark::Comment(comment) => {
            let toggle = match comment.status {
                Status::Open => "resolve",
                Status::Resolved => "reopen",
            };
            let footer = match state {
                RowState::UnderCursor => hint_spans(&[
                    Hint {
                        key: "c",
                        action: "edit",
                    },
                    Hint {
                        key: "R",
                        action: "reply",
                    },
                    Hint {
                        key: "r",
                        action: toggle,
                    },
                    Hint {
                        key: "z",
                        action: "collapse",
                    },
                    Hint {
                        key: "d",
                        action: "delete",
                    },
                ]),
                RowState::Plain => Vec::new(),
            };
            let parts = comment_parts(&comment.text, None, &comment.replies);
            (parts, t.dim, footer)
        }
    };

    let inner = inner_width(columns);
    let title = heading(author, age_of(written, now), notes, inner);
    let mut lines = vec![Line::from(border(&TOP, title, LabelSide::Left, inner))];
    for part in parts {
        if let Some(Heading { author, written }) = part.heading {
            let author = label(author.to_string(), t.dim);
            let title = heading(author, age_of(written, now), Vec::new(), inner);
            let divider = border(&DIVIDER, title, LabelSide::Left, inner);
            lines.push(Line::from(divider));
        }
        lines.extend(body(part.text, part.caret, columns));
    }
    lines.push(Line::from(border(&BOTTOM, footer, LabelSide::Right, inner)));

    lines
        .into_iter()
        .map(|mut line| {
            line.spans.insert(0, Span::raw(" ".repeat(INDENT)));
            line.style(Style::default().fg(border_color))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Storage
// ---------------------------------------------------------------------------

/// What [`Store::update`] leaves behind.
#[derive(Debug)]
pub struct Updated<T> {
    pub comments: Vec<Comment>,
    /// What the change returned.
    pub outcome: T,
}

/// Where comments are kept.
#[derive(Debug)]
pub struct Store {
    /// drift's directory in the git directory, which may not exist yet.
    dir: PathBuf,
}

impl Store {
    pub fn new(git_dir: &Path) -> Self {
        Store {
            dir: git_dir.join("drift"),
        }
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join("comments.json")
    }

    pub fn load(&self) -> io::Result<Vec<Comment>> {
        match fs::read(self.path()) {
            Ok(json) => Ok(serde_json::from_slice(&json)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    /// Changes the comments as they are now, while no one else can, and saves
    /// them if that changed any. Returns all there are then.
    pub fn update<T>(&self, change: impl FnOnce(&mut Vec<Comment>) -> T) -> io::Result<Updated<T>> {
        let _lock = self.lock()?;
        let mut comments = self.load()?;
        let before = comments.clone();
        let outcome = change(&mut comments);
        if comments != before {
            self.save(&comments)?;
        }
        Ok(Updated { comments, outcome })
    }

    /// Held until dropped.
    fn lock(&self) -> io::Result<File> {
        fs::create_dir_all(&self.dir)?;
        let file = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.dir.join("comments.lock"))?;
        file.lock()?;
        Ok(file)
    }

    /// Adds a comment, or takes over the line and text of the one with its id,
    /// which keeps the replies it has by now. A new text reopens it. Returns
    /// all comments there are then.
    pub fn put(&self, comment: Comment) -> io::Result<Vec<Comment>> {
        let updated =
            self.update(
                |comments| match comments.iter_mut().find(|c| c.id == comment.id) {
                    Some(old) => {
                        old.subject = comment.subject;
                        if old.text != comment.text {
                            old.text = comment.text;
                            old.status = Status::Open;
                        }
                    }
                    None => comments.push(comment),
                },
            )?;
        Ok(updated.comments)
    }

    /// Adds a reply to the comment `to`, which reopens it. If that was deleted
    /// meanwhile, it comes back. Returns all comments there are then.
    pub fn reply(&self, to: Comment, reply: Reply) -> io::Result<Vec<Comment>> {
        let updated = self.update(|comments| {
            let at = comments.iter().position(|c| c.id == to.id);
            let at = at.unwrap_or_else(|| {
                comments.push(to);
                comments.len() - 1
            });
            comments[at].replies.push(reply);
            comments[at].status = Status::Open;
        })?;
        Ok(updated.comments)
    }

    /// Removes a comment, if it is still there. Returns those that are left.
    pub fn remove(&self, id: CommentId) -> io::Result<Vec<Comment>> {
        let updated = self.update(|comments| comments.retain(|c| c.id != id))?;
        Ok(updated.comments)
    }

    /// Writes a new file and moves it in place, so a crash can't leave half of one.
    pub fn save(&self, comments: &[Comment]) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let new = self.dir.join("comments.json.new");
        fs::write(&new, serde_json::to_vec_pretty(comments)?)?;
        fs::rename(&new, self.path())
    }

    pub fn clear(&self) -> io::Result<()> {
        let _lock = self.lock()?;
        match fs::remove_file(self.path()) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

/// Whether anything was changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Followed {
    Moved,
    Unchanged,
}

/// Moves comments along with files that got another entry in the list: when they
/// are staged, unstaged or renamed. Those on files that left it stay as they are.
///
/// A comment stays with the part of a file it is about: once it is on the staged
/// part, new unstaged changes don't take it along.
pub fn follow_files<'a>(
    subjects: impl IntoIterator<Item = &'a mut Subject>,
    state: &GitState,
) -> Followed {
    let mut subjects: Vec<&mut Subject> = subjects.into_iter().collect();
    let before: Vec<Subject> = subjects.iter().map(|s| (**s).clone()).collect();
    for subject in &mut subjects {
        subject.follow_file(state);
    }
    // Only the files with comments: there can be very many others.
    let commented: HashSet<FileId> = subjects.iter().map(|s| s.file.clone()).collect();
    for id in &commented {
        if let Some(file) = state.shown_file(id)
            && let Some(other) = state.other_part(file)
        {
            follow_lines(&mut subjects, file, other, state);
        }
    }
    if subjects
        .iter()
        .zip(&before)
        .all(|(now, then)| **now == *then)
    {
        Followed::Unchanged
    } else {
        Followed::Moved
    }
}

/// Moves those whose line went from one part of a partially staged file,
/// `file`, to the `other`.
fn follow_lines(
    subjects: &mut [&mut Subject],
    file: &ChangedFile,
    other: &ChangedFile,
    state: &GitState,
) {
    let has_moved = |subject: &Subject| match subject.anchor.at {
        // Only the part that removes a line has it.
        LineAt::Removed { .. } => true,
        // Unstaged. The other way around, the line was edited since it was
        // staged, and the comment is about the line that is gone.
        LineAt::New(_) => file.section() == Section::Staged,
    };
    let mut lost: Vec<&mut Subject> = subjects
        .iter_mut()
        .map(|subject| &mut **subject)
        .filter(|subject| subject.file == file.id() && has_moved(subject))
        .collect();
    // Each part is read once for all of them: that runs git.
    retain_by_fit(&mut lost, file, Fit::Changed);
    retain_by_fit(&mut lost, other, Fit::Same);
    for subject in lost {
        subject.move_to(other, state);
    }
}

/// Keeps those whose line fits `file`'s diff like `wanted`.
fn retain_by_fit(subjects: &mut Vec<&mut Subject>, file: &ChangedFile, wanted: Fit) {
    if subjects.is_empty() {
        return;
    }
    let places = diff::place_all(file, subjects.iter().map(|s| &s.anchor));
    let mut fits = places.into_iter().map(|place| place.fit);
    subjects.retain(|_| fits.next().expect("each has a place") == wanted);
}

/// The comments on one entry of the list.
pub fn on_file<'a>(comments: &'a [Comment], file: &FileId) -> impl Iterator<Item = &'a Comment> {
    comments.iter().filter(move |c| c.subject.file == *file)
}

// ---------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------

/// `1 comment`, `2 comments`.
pub fn count_label(n: usize) -> String {
    format!("{n} comment{}", if n == 1 { "" } else { "s" })
}

/// Which comments an export holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Export {
    Open,
    All,
}

impl Export {
    pub fn pick(self, comments: &[Comment]) -> impl Iterator<Item = &Comment> {
        comments
            .iter()
            .filter(move |c| self == Export::All || c.status == Status::Open)
    }
}

/// Tells whoever is handed the comments how to answer them.
const HOW_TO_ANSWER: &str = "\
---

To answer a comment, run `drift comments reply --author <your name> <id> \"<text>\"`.
When you have dealt with it, run
`drift comments resolve --author <your name> <id> \"<what you did>\"`.
";

/// The comments `export` picks as markdown, in the order of the file list and
/// the diff, each with the place its line is at now. Last come those on files
/// that are no longer in the list, with the place they were at. Empty if there
/// are none. The comments must be up to date with `state`, see [`follow_files`].
pub fn to_markdown(comments: &[Comment], state: &GitState, export: Export) -> String {
    let comments: Vec<&Comment> = export.pick(comments).collect();
    let mut entries = Vec::new();
    for file in &state.files {
        let id = file.id();
        let here: Vec<&Comment> = comments
            .iter()
            .copied()
            .filter(|c| c.subject.file == id)
            .collect();
        if here.is_empty() {
            continue;
        }
        let places = diff::place_all(file, here.iter().map(|c| &c.subject.anchor));
        entries.extend(file_entries(here, places, file));
    }
    for comment in comments {
        if state.shown_file(&comment.subject.file).is_none() {
            let gone = "no longer in the diff".to_string();
            entries.push(entry(
                comment,
                comment.subject.anchor.at.new_line(),
                &[gone],
            ));
        }
    }
    if !entries.is_empty() {
        entries.push(HOW_TO_ANSWER.to_string());
    }
    entries.join("\n")
}

/// The entries of one file's comments, in the order of its diff.
fn file_entries(
    comments: Vec<&Comment>,
    places: Vec<Placement>,
    file: &ChangedFile,
) -> Vec<String> {
    let mut in_order: Vec<_> = comments.into_iter().zip(places).collect();
    in_order.sort_by(|(_, a), (_, b)| a.at.cmp_in_diff(b.at));
    in_order
        .into_iter()
        .map(|(comment, place)| placed_entry(comment, place, file))
        .collect()
}

/// The entry of a comment in `file`'s diff, with what a reader must know about
/// its line besides the number.
fn placed_entry(comment: &Comment, place: Placement, file: &ChangedFile) -> String {
    let mut notes = Vec::new();
    if file.section() == Section::Staged {
        notes.push("staged".to_string());
    }
    let has_changed = place.fit == Fit::Changed;
    if file.is_deleted() {
        // There is nothing to look at but the number the line had.
        notes.push("the file is deleted".to_string());
        let at = if has_changed {
            comment.subject.anchor.at
        } else {
            place.at
        };
        return entry(comment, at.number(), &notes);
    }
    let number = match place.at {
        LineAt::Removed { old, above } => {
            notes.push(format!("removed from above this line, was line {old}"));
            above
        }
        LineAt::New(number) => number,
    };
    if has_changed {
        notes.push("line changed since the comment".to_string());
    }
    entry(comment, number, &notes)
}

fn entry(comment: &Comment, line: usize, notes: &[String]) -> String {
    let mut out = format!("## {}:{line}", comment.subject.file.path);
    let resolved = (comment.status == Status::Resolved).then_some("resolved");
    let notes: Vec<&str> = resolved
        .into_iter()
        .chain(notes.iter().map(String::as_str))
        .collect();
    if !notes.is_empty() {
        let _ = write!(out, " ({})", notes.join(", "));
    }
    let _ = write!(out, "\n\nid: {}", comment.id);
    let code = comment.subject.anchor.snippet.line();
    let fence = fence_for(code);
    let _ = write!(out, "\n\n{fence}\n{code}\n{fence}\n\n{}\n", comment.text);
    for reply in &comment.replies {
        // Quoted, so that nothing in it passes for another comment.
        let quoted: Vec<String> = reply.text.lines().map(|l| format!("> {l}")).collect();
        let from = match &reply.author {
            Author::Named(name) => name,
            Author::Agent => "the agent",
            Author::Reviewer => "the reviewer",
        };
        let _ = write!(out, "\nReply from {from}:\n\n{}\n", quoted.join("\n"));
    }
    out
}

/// A code fence longer than any run of backticks in `code`.
fn fence_for(code: &str) -> String {
    let longest = code.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    "`".repeat((longest + 1).max(3))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snippet::Snippet;
    use crate::testing::TempDir;
    use crate::{Change, Edit, EditKind, LineCounts};

    fn id(path: &str, section: Section) -> FileId {
        FileId {
            path: path.into(),
            section,
        }
    }

    fn comment(text: &str) -> Comment {
        comment_on("let x = 1;", text)
    }

    fn comment_on(code: &str, text: &str) -> Comment {
        Comment {
            id: CommentId::random(),
            subject: Subject {
                file: id("a.rs", Section::Unstaged),
                committed_as: "a.rs".into(),
                anchor: Anchor {
                    at: LineAt::New(3),
                    snippet: Snippet::of(1, &[code]),
                },
            },
            text: text.into(),
            written: None,
            replies: Vec::new(),
            status: Status::Open,
        }
    }

    const NOW: u64 = 1_000_000;

    fn boxed(remark: Remark, columns: usize) -> Vec<String> {
        let placed = PlacedRemark {
            remark,
            placement: Placement {
                at: LineAt::New(3),
                fit: Fit::Same,
            },
        };
        box_lines(&placed, RowState::Plain, columns, Some(Timestamp(NOW)))
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn input_edits_at_the_caret() {
        let mut input = Input::default();
        input.insert("aåb");
        input.left();
        input.backspace();
        assert_eq!((input.text.as_str(), input.caret), ("ab", 1));
        input.delete();
        input.delete();
        assert_eq!(input.text, "a");
        input.insert("\tx\r\ny\u{1b}\rz");
        assert_eq!(input.text, "a    x\ny\nz");
        input.left();
        input.left();
        input.home();
        input.insert("<");
        input.end();
        input.insert(">");
        assert_eq!(input.text, "a    x\n<y>\nz");
    }

    #[test]
    fn box_rows_are_equally_wide() {
        let text = "a comment that is long enough to wrap, 你好 👨‍👩‍👧 ⚠️\nand a second line";
        for columns in [20, 31, 60, 200] {
            let rows = boxed(Remark::Comment(Box::new(comment(text))), columns);
            let widths: Vec<usize> = rows.iter().map(|r| Line::raw(r.as_str()).width()).collect();
            assert!(widths.iter().all(|w| *w == widths[0]), "{rows:#?}");
            assert!(widths[0] <= columns, "{rows:#?}");
        }
    }

    #[test]
    fn draft_box_has_a_row_for_the_caret() {
        let mut draft = Draft::edit(&comment(""));
        assert_eq!(caret_row(&draft, 20), 1);
        draft.input.insert("one two three\n");
        // 12 columns of text: "one two " / "three" / "".
        assert_eq!(caret_row(&draft, 20), 3);
        assert_eq!(boxed(Remark::Draft(Box::new(draft)), 20).len(), 5);
    }

    #[test]
    fn draft_becomes_a_comment() {
        let old = comment("old");
        let mut draft = Draft::edit(&old);
        draft.input.insert(" and new \n");
        let Outcome::Put(new) = draft.finish() else {
            panic!("a comment");
        };
        assert_eq!(new.text, "old and new");
        assert_eq!((new.id, &new.subject), (old.id, &old.subject));

        let mut empty = Draft::new(old.subject.clone());
        empty.input.insert("  \n");
        assert_eq!(empty.finish(), Outcome::Remove);
        assert_eq!(Draft::reply(&old).finish(), Outcome::Nothing);
    }

    #[test]
    fn store_adds_replaces_and_removes() {
        let dir = TempDir::new("store");
        let store = Store::new(dir.path());
        assert_eq!(store.load().unwrap(), vec![]);
        let (a, b, c) = (comment("a"), comment("b"), comment("c"));
        // Two that are equal but for their id.
        let twin = Comment {
            id: CommentId::random(),
            ..a.clone()
        };
        for new in [&a, &twin, &b] {
            store.put(new.clone()).unwrap();
        }
        let edited = Comment {
            text: "edited".into(),
            ..twin.clone()
        };
        store.put(edited.clone()).unwrap();
        let all = vec![a.clone(), edited, b.clone()];
        assert_eq!(store.load().unwrap(), all);
        store.put(twin.clone()).unwrap();
        store.remove(twin.id).unwrap();
        store.remove(twin.id).unwrap();
        assert_eq!(store.load().unwrap(), vec![a, b]);

        // An unreadable file is reported and left alone, until cleared.
        fs::write(store.path(), "not json").unwrap();
        assert!(store.put(c).is_err());
        assert_eq!(fs::read_to_string(store.path()).unwrap(), "not json");
        store.clear().unwrap();
        store.clear().unwrap();
        assert_eq!(store.load().unwrap(), vec![]);
    }

    #[test]
    fn edit_keeps_the_replies_that_came_meanwhile() {
        let dir = TempDir::new("replies");
        let store = Store::new(dir.path());
        let old = comment("why?");
        store.put(old.clone()).unwrap();
        let draft = Draft::edit(&old);
        let reply = Reply {
            author: Author::Agent,
            text: "because".into(),
            written: None,
        };
        store
            .update(|comments| {
                comments[0].replies.push(reply.clone());
                comments[0].status = Status::Resolved;
            })
            .unwrap();

        // Saved as it was: still resolved.
        let put = |draft: &Draft| match draft.finish() {
            Outcome::Put(comment) => store.put(comment).unwrap(),
            other => panic!("{other:?}"),
        };
        let saved = put(&draft);
        assert_eq!(saved[0].status, Status::Resolved);
        assert_eq!(saved[0].replies, std::slice::from_ref(&reply));

        let mut draft = draft;
        draft.input.insert(" Really?");
        let saved = put(&draft);
        assert_eq!(saved[0].status, Status::Open);
        assert_eq!(saved[0].replies, [reply]);
    }

    #[test]
    fn reply_reopens_a_comment_and_brings_back_a_deleted_one() {
        let dir = TempDir::new("reviewer-reply");
        let store = Store::new(dir.path());
        let mut old = comment("why?");
        old.status = Status::Resolved;
        store.put(old.clone()).unwrap();
        let reply = Reply {
            author: Author::Reviewer,
            text: "still why?".into(),
            written: None,
        };
        let saved = store.reply(old.clone(), reply.clone()).unwrap();
        assert_eq!(saved[0].status, Status::Open);
        assert_eq!(saved[0].replies, std::slice::from_ref(&reply));

        store.remove(old.id).unwrap();
        let saved = store.reply(old, reply.clone()).unwrap();
        assert_eq!(saved[0].replies, [reply]);
    }

    #[test]
    fn caret_of_a_reply_is_below_what_it_answers() {
        let mut old = comment("one two three");
        old.replies.push(Reply {
            author: Author::Agent,
            text: "four".into(),
            written: None,
        });
        let draft = Draft::reply(&old);
        let rows = boxed(Remark::Draft(Box::new(draft.clone())), 20);
        // Border, two rows of text, divider, reply, divider, then the caret.
        assert_eq!(caret_row(&draft, 20), 6);
        assert!(rows[5].contains("you"), "{rows:#?}");
        assert_eq!(rows.len(), 8, "{rows:#?}");
    }

    #[test]
    fn replies_are_in_the_box() {
        let mut c = comment("why?");
        c.status = Status::Resolved;
        c.replies.push(Reply {
            author: Author::Agent,
            text: "because".into(),
            written: None,
        });
        let rows = boxed(Remark::Comment(Box::new(c)), 30);
        assert_eq!(rows.len(), 5, "{rows:#?}");
        assert!(rows[0].contains("resolved"), "{rows:#?}");
        assert!(rows[2].contains("├─ agent ─"), "{rows:#?}");
        assert!(rows[3].contains("because"), "{rows:#?}");
        let widths: Vec<usize> = rows.iter().map(|r| Line::raw(r.as_str()).width()).collect();
        assert!(widths.iter().all(|w| *w == widths[0]), "{rows:#?}");
    }

    #[test]
    fn resolved_is_collapsed_until_chosen_otherwise() {
        let mut c = comment("why?");
        let mut folds = Folds::default();
        assert_eq!(folds.of(&c), Fold::Expanded);
        folds.set(&c, Fold::Collapsed);
        assert_eq!(folds.of(&c), Fold::Collapsed);
        // Something new is shown.
        c.replies.push(Reply {
            author: Author::Agent,
            text: "because".into(),
            written: None,
        });
        assert_eq!(folds.of(&c), Fold::Expanded);
        c.status = Status::Resolved;
        assert_eq!(folds.of(&c), Fold::Collapsed);
        folds.set(&c, Fold::Expanded);
        assert_eq!(folds.of(&c), Fold::Expanded);
    }

    #[test]
    fn collapsed_comment_takes_one_row() {
        let text = "a comment that is too long for one row, 你好\nand a second line";
        for columns in [4, 20, 40, 200] {
            let rows = boxed(Remark::Collapsed(Box::new(comment(text))), columns);
            assert_eq!(rows.len(), 1, "{rows:#?}");
            let width = Line::raw(rows[0].as_str()).width();
            // Narrower than its label, the screen cuts it off.
            assert!(width <= columns.max(9), "{rows:#?}");
        }
        let rows = boxed(Remark::Collapsed(Box::new(comment(text))), 40);
        assert!(rows[0].contains("▸ you  a comment"), "{rows:#?}");
        assert!(rows[0].ends_with('…'), "{rows:#?}");
    }

    #[test]
    fn ages_are_short() {
        let age = |seconds| Timestamp(NOW - seconds).age(Timestamp(NOW));
        let ages = [0, 59, 60, 3599, 3600, 86_399, 86_400, 900_000].map(age);
        let expected = ["now", "now", "1m", "59m", "1h", "23h", "1d", "10d"];
        assert_eq!(ages, expected);
        // Written by a clock that was ahead.
        assert_eq!(Timestamp(NOW + 100).age(Timestamp(NOW)), "now");
    }

    #[test]
    fn boxes_show_ages() {
        let mut c = comment("why?");
        c.written = Some(Timestamp(NOW - 7200));
        c.replies.push(Reply {
            author: Author::Agent,
            text: "because".into(),
            written: Some(Timestamp(NOW - 120)),
        });
        let rows = boxed(Remark::Comment(Box::new(c.clone())), 40);
        assert!(rows[0].contains("you · 2h ─"), "{rows:#?}");
        assert!(rows[2].contains("agent · 2m ─"), "{rows:#?}");
        let row = boxed(Remark::Collapsed(Box::new(c.clone())), 60);
        assert!(row[0].contains("1 reply · 2m  why?"), "{row:#?}");

        // The age goes before what became of the comment does.
        c.status = Status::Resolved;
        let rows = boxed(Remark::Comment(Box::new(c)), 26);
        assert!(rows[0].contains("you · resolved ─"), "{rows:#?}");
    }

    #[test]
    fn caret_moves_over_whole_graphemes() {
        let mut input = Input::default();
        input.insert("a👨‍👩‍👧b");
        input.left();
        input.backspace();
        assert_eq!((input.text.as_str(), input.caret), ("ab", 1));
    }

    #[test]
    fn markdown_entry_quotes_the_code() {
        let c = comment_on("/// ```", "why?");
        let removed = Placement {
            at: LineAt::Removed { old: 9, above: 7 },
            fit: Fit::Same,
        };
        let staged = changed_file("a.rs", EditKind::Modified, Change::Staged);
        assert_eq!(
            placed_entry(&c, removed, &staged),
            format!(
                "## a.rs:7 (staged, removed from above this line, was line 9)\n\n\
                 id: {}\n\n````\n/// ```\n````\n\nwhy?\n",
                c.id
            )
        );
        // A deleted file has no line 7 to look at.
        let deleted = changed_file("a.rs", EditKind::Deleted, Change::Unstaged);
        let text = placed_entry(&c, removed, &deleted);
        assert!(text.starts_with("## a.rs:9 (the file is deleted)\n"));
        // The comment was on line 3, which was not removed then.
        let gone = Placement {
            at: LineAt::New(1),
            fit: Fit::Changed,
        };
        let text = placed_entry(&c, gone, &deleted);
        assert!(text.starts_with("## a.rs:3 (the file is deleted)\n"));
    }

    #[test]
    fn entries_are_in_the_order_of_the_diff() {
        let place = |at| Placement { at, fit: Fit::Same };
        let removed = |old| place(LineAt::Removed { old, above: 1 });
        let comments = [
            comment("second line"),
            comment("removed 30"),
            comment("removed 2"),
            comment("first line"),
        ];
        let places = vec![
            place(LineAt::New(2)),
            removed(30),
            removed(2),
            place(LineAt::New(1)),
        ];
        let file = changed_file("a.rs", EditKind::Modified, Change::Unstaged);
        let entries = file_entries(comments.iter().collect(), places, &file);
        let texts: Vec<&str> = entries.iter().filter_map(|e| e.lines().last()).collect();
        let expected = ["removed 2", "removed 30", "first line", "second line"];
        assert_eq!(texts, expected);
    }

    fn changed_file(path: &str, kind: EditKind, change: fn(Edit) -> Change) -> ChangedFile {
        let lines = LineCounts::default();
        ChangedFile {
            path: path.into(),
            change: change(Edit { kind, lines }),
        }
    }

    #[test]
    fn comments_follow_their_file() {
        use EditKind::Modified;
        use Followed::{Moved, Unchanged};
        use Section::{Staged, Unstaged};
        let mut comments = [comment("c")];
        let unstaged = || changed_file("a.rs", Modified, Change::Unstaged);
        let staged = || changed_file("a.rs", Modified, Change::Staged);
        let renamed = |path| {
            let from = "a.rs".into();
            changed_file(path, EditKind::Renamed { from }, Change::Staged)
        };
        let mut check = |files, followed, path, section| {
            let subjects = comments.iter_mut().map(|c| &mut c.subject);
            assert_eq!(follow_files(subjects, &GitState { files }), followed);
            assert_eq!(comments[0].subject.file, id(path, section));
        };
        // Partially staged: stays with the part it is about.
        check(vec![staged(), unstaged()], Unchanged, "a.rs", Unstaged);
        // Then all of it is staged, and edited again.
        check(vec![staged()], Moved, "a.rs", Staged);
        check(vec![staged(), unstaged()], Unchanged, "a.rs", Staged);
        // Gone, then back under another name, and another, then that is undone.
        check(vec![], Unchanged, "a.rs", Staged);
        check(vec![renamed("c.rs")], Moved, "c.rs", Staged);
        check(vec![renamed("b.rs")], Moved, "b.rs", Staged);
        check(vec![], Unchanged, "b.rs", Staged);
        check(vec![unstaged()], Moved, "a.rs", Unstaged);
    }

    #[test]
    fn unchanged_file_has_its_own_name_in_the_last_commit() {
        // Renamed from a.rs, and that was committed.
        let dir = TempDir::new("committed-name");
        let path = dir.path().join("b.rs");
        fs::write(&path, "").unwrap();
        let mut subject = comment("c").subject;
        subject.file.path = path.to_str().unwrap().into();
        let state = |files| GitState { files };
        let follow = |subject: &mut Subject, state| follow_files([subject], &state);
        assert_eq!(follow(&mut subject, state(vec![])), Followed::Moved);
        assert_eq!(follow(&mut subject, state(vec![])), Followed::Unchanged);

        // On a branch without that commit.
        fs::remove_file(&path).unwrap();
        let old_name = changed_file("a.rs", EditKind::Modified, Change::Unstaged);
        let there = state(vec![old_name]);
        assert_eq!(follow(&mut subject, there), Followed::Unchanged);
    }

    #[test]
    fn comment_stays_put_if_neither_part_has_its_line() {
        // Or it would go back and forth, and be saved again each time.
        let part = |change| changed_file("a.rs", EditKind::Modified, change);
        let state = GitState {
            files: vec![part(Change::Staged), part(Change::Unstaged)],
        };
        let mut lost = comment("c").subject;
        lost.anchor.at = LineAt::Removed { old: 3, above: 3 };
        assert_eq!(follow_files([&mut lost], &state), Followed::Unchanged);
    }

    #[test]
    fn comments_on_files_that_left_the_list_are_exported() {
        let comments = [comment("still here")];
        let text = to_markdown(&comments, &GitState::default(), Export::Open);
        assert!(text.starts_with("## a.rs:3 (no longer in the diff)\n"));
        assert!(text.contains("still here"));
    }
}
