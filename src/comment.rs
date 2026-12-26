//! Review comments on lines of the diff.
//!
//! Comments are kept in a JSON file inside the repository's git directory, so
//! they outlive drift without showing up in git. The file is read again before
//! each change, so several drifts, and `drift comments --clear`, can share it.

use std::fmt::Write as _;
use std::fs;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde::{Deserialize, Serialize};
use unicode_segmentation::UnicodeSegmentation;

use crate::diff::{self, Anchor, LineAt, PlacedRemark, Placement};
use crate::snippet::Fit;
use crate::wrap::{prose_width, wrap_words};
use crate::{ChangedFile, FileId, GitState, RowState, Section, theme};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comment {
    /// The file's entry in the list, kept up to date by [`follow_files`].
    pub file: FileId,
    /// The entry it was first written on.
    pub written_on: FileId,
    pub anchor: Anchor,
    pub text: String,
}

impl Comment {
    /// Whether this is `other`, which may have moved to another entry since.
    pub fn is(&self, other: &Comment) -> bool {
        self.written_on == other.written_on
            && self.anchor == other.anchor
            && self.text == other.text
    }
}

/// A comment being written.
#[derive(Debug, Clone)]
pub struct Draft {
    pub file: FileId,
    pub written_on: FileId,
    pub anchor: Anchor,
    /// The comment being edited; `None` for a new one.
    pub replaces: Option<Comment>,
    pub input: Input,
}

impl Draft {
    pub fn new(file: FileId, anchor: Anchor) -> Self {
        Draft {
            written_on: file.clone(),
            file,
            anchor,
            replaces: None,
            input: Input::default(),
        }
    }

    pub fn edit(comment: Comment) -> Self {
        Draft {
            file: comment.file.clone(),
            written_on: comment.written_on.clone(),
            anchor: comment.anchor.clone(),
            input: Input::new(comment.text.clone()),
            replaces: Some(comment),
        }
    }

    /// The comment this makes when saved, or `None` if nothing was written.
    pub fn finish(&self) -> Option<Comment> {
        let text = self.input.text.trim();
        (!text.is_empty()).then(|| Comment {
            file: self.file.clone(),
            written_on: self.written_on.clone(),
            anchor: self.anchor.clone(),
            text: text.to_string(),
        })
    }
}

/// What stands under a line of the diff.
#[derive(Debug, Clone)]
pub enum Remark {
    Comment(Comment),
    Draft(Box<Draft>),
}

impl Remark {
    pub fn anchor(&self) -> &Anchor {
        match self {
            Remark::Comment(comment) => &comment.anchor,
            Remark::Draft(draft) => &draft.anchor,
        }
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

/// The screen row of a draft's box that holds its caret.
pub fn caret_row(draft: &Draft, columns: usize) -> usize {
    let rows = wrap_words(&draft.input.text, text_width(columns));
    // The top border comes first.
    1 + caret_in(&rows, draft.input.caret)
}

/// The screen rows of a remark: its text in a box.
pub fn box_lines(placed: &PlacedRemark, state: RowState, columns: usize) -> Vec<Line<'static>> {
    let t = theme::current();
    let label = |text, color: Color| Span::styled(text, Style::default().fg(color));

    let mut title = vec![label("comment", t.accent)];
    if placed.placement.fit == Fit::Changed {
        title.push(label(" · line changed since", t.modified));
    }
    let (text, caret, border_color, footer) = match &placed.remark {
        Remark::Draft(draft) => (
            &draft.input.text,
            Some(draft.input.caret),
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
            let footer = match state {
                RowState::UnderCursor => hint_spans(&[
                    Hint {
                        key: "c",
                        action: "edit",
                    },
                    Hint {
                        key: "d",
                        action: "delete",
                    },
                ]),
                RowState::Plain => Vec::new(),
            };
            (&comment.text, None, t.dim, footer)
        }
    };

    let inner = inner_width(columns);
    let rows = wrap_words(text, text_width(columns));
    let caret_row = caret.map(|caret| caret_in(&rows, caret));

    let mut lines = vec![border(&TOP, title, LabelSide::Left, inner)];
    for (i, row) in rows.into_iter().enumerate() {
        let caret = caret.filter(|_| caret_row == Some(i));
        let spans = text_spans(text, row, caret);
        let used: usize = spans.iter().map(|s| prose_width(&s.content)).sum();
        let mut line = vec![Span::raw(format!("│{}", " ".repeat(PADDING)))];
        line.extend(spans);
        // The space a row breaks after may take the padding's column.
        let padding = " ".repeat((inner - PADDING).saturating_sub(used));
        line.push(Span::raw(format!("{padding}│")));
        lines.push(line);
    }
    lines.push(border(&BOTTOM, footer, LabelSide::Right, inner));

    lines
        .into_iter()
        .map(|mut spans| {
            spans.insert(0, Span::raw(" ".repeat(INDENT)));
            Line::from(spans).style(Style::default().fg(border_color))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Storage
// ---------------------------------------------------------------------------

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

    /// Puts `new` in the place of `old`: adds a comment if there is no `old`,
    /// removes one if there is no `new`. Returns all comments there are then.
    pub fn replace(&self, old: Option<&Comment>, new: Option<Comment>) -> io::Result<Vec<Comment>> {
        let mut comments = self.load()?;
        match old.and_then(|old| comments.iter().position(|c| c.is(old))) {
            Some(i) => {
                comments.splice(i..=i, new);
            }
            None => comments.extend(new),
        }
        self.save(&comments)?;
        Ok(comments)
    }

    /// Writes a new file and moves it in place, so a crash can't leave half of one.
    pub fn save(&self, comments: &[Comment]) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let new = self.dir.join("comments.json.new");
        fs::write(&new, serde_json::to_vec_pretty(comments)?)?;
        fs::rename(&new, self.path())
    }

    pub fn clear(&self) -> io::Result<()> {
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

/// The entry of a comment's file in the list, if it has one. A file that is no
/// longer where it was moved to, as when a rename was undone, may be back where
/// the comment was `written_on`.
pub fn entry_of<'a>(
    file: &FileId,
    written_on: &FileId,
    state: &'a GitState,
) -> Option<&'a ChangedFile> {
    state
        .shown_file(file)
        .or_else(|| state.shown_file(written_on))
}

/// The entry `comment` belongs to now.
fn current_entry<'a>(comment: &Comment, state: &'a GitState) -> Option<&'a ChangedFile> {
    let file = entry_of(&comment.file, &comment.written_on, state)?;
    // Only the part of a file that removes a line has that line.
    if let LineAt::Removed { .. } = comment.anchor.at
        && let Some(other) = state.other_part(file)
        && !diff::has_line(file, &comment.anchor)
        && diff::has_line(other, &comment.anchor)
    {
        return Some(other);
    }
    Some(file)
}

/// Moves comments along with files that got another entry in the list: when they
/// are staged, unstaged or renamed. Those on files that left it stay as they are.
///
/// A comment stays with the part of a file it is about: once it is on the staged
/// part, new unstaged changes don't take it along.
pub fn follow_files(comments: &mut [Comment], state: &GitState) -> Followed {
    let mut followed = Followed::Unchanged;
    for comment in comments {
        if let Some(file) = current_entry(comment, state).map(ChangedFile::id)
            && file != comment.file
        {
            comment.file = file;
            followed = Followed::Moved;
        }
    }
    followed
}

/// The comments on one entry of the list.
pub fn on_file<'a>(comments: &'a [Comment], file: &FileId) -> impl Iterator<Item = &'a Comment> {
    comments.iter().filter(move |c| c.file == *file)
}

// ---------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------

/// `1 comment`, `2 comments`.
pub fn count_label(n: usize) -> String {
    format!("{n} comment{}", if n == 1 { "" } else { "s" })
}

/// All comments as markdown, in the order of the file list and the diff, each
/// with the place its line is at now. Last come those on files that are no
/// longer in the list, with the place they were at. The comments must be up to
/// date with `state`, see [`follow_files`].
pub fn to_markdown(comments: &[Comment], state: &GitState) -> String {
    let mut entries = Vec::new();
    for file in &state.files {
        let here: Vec<&Comment> = on_file(comments, &file.id()).collect();
        if here.is_empty() {
            continue;
        }
        let places = diff::place_all(file, here.iter().map(|c| &c.anchor));
        entries.extend(file_entries(here, places, file));
    }
    for comment in comments {
        if state.shown_file(&comment.file).is_none() {
            let gone = "no longer in the diff".to_string();
            entries.push(entry(comment, comment.anchor.at.new_line(), &[gone]));
        }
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
    let number = match place.at {
        LineAt::Removed { old, .. } if file.is_deleted() => {
            notes.push("the file is deleted".to_string());
            old
        }
        LineAt::Removed { old, above } => {
            notes.push(format!("removed from above this line, was line {old}"));
            above
        }
        LineAt::New(number) => number,
    };
    if place.fit == Fit::Changed {
        notes.push("line changed since the comment".to_string());
    }
    entry(comment, number, &notes)
}

fn entry(comment: &Comment, line: usize, notes: &[String]) -> String {
    let mut out = format!("## {}:{line}", comment.file.path);
    if !notes.is_empty() {
        let _ = write!(out, " ({})", notes.join(", "));
    }
    let code = comment.anchor.snippet.line();
    let fence = fence_for(code);
    let _ = write!(out, "\n\n{fence}\n{code}\n{fence}\n\n{}\n", comment.text);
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
            file: id("a.rs", Section::Unstaged),
            written_on: id("a.rs", Section::Unstaged),
            anchor: Anchor {
                at: LineAt::New(3),
                snippet: Snippet::of(1, &[code]),
            },
            text: text.into(),
        }
    }

    fn boxed(remark: Remark, columns: usize) -> Vec<String> {
        let placed = PlacedRemark {
            remark,
            placement: Placement {
                at: LineAt::New(3),
                fit: Fit::Same,
            },
        };
        box_lines(&placed, RowState::Plain, columns)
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
            let rows = boxed(Remark::Comment(comment(text)), columns);
            let widths: Vec<usize> = rows.iter().map(|r| Line::raw(r.as_str()).width()).collect();
            assert!(widths.iter().all(|w| *w == widths[0]), "{rows:#?}");
            assert!(widths[0] <= columns, "{rows:#?}");
        }
    }

    #[test]
    fn draft_box_has_a_row_for_the_caret() {
        let mut draft = Draft::edit(comment(""));
        assert_eq!(caret_row(&draft, 20), 1);
        draft.input.insert("one two three\n");
        // 12 columns of text: "one two " / "three" / "".
        assert_eq!(caret_row(&draft, 20), 3);
        assert_eq!(boxed(Remark::Draft(Box::new(draft)), 20).len(), 5);
    }

    #[test]
    fn draft_becomes_a_comment() {
        let old = comment("old");
        let staged = id("a.rs", Section::Staged);
        let mut draft = Draft::edit(old.clone());
        draft.input.insert(" and new \n");
        // Staged while it was open.
        draft.file = staged.clone();
        let new = draft.finish().unwrap();
        assert_eq!(new.text, "old and new");
        assert_eq!((new.file, new.written_on), (staged, old.file.clone()));

        let mut empty = Draft::new(old.file, old.anchor);
        empty.input.insert("  \n");
        assert_eq!(empty.finish(), None);
    }

    #[test]
    fn store_adds_replaces_and_removes() {
        let dir = TempDir::new("store");
        let store = Store::new(dir.path());
        assert_eq!(store.load().unwrap(), vec![]);
        let (a, b, c) = (comment("a"), comment("b"), comment("c"));
        store.replace(None, Some(a.clone())).unwrap();
        store.replace(None, Some(b.clone())).unwrap();
        // Another drift saw the file being staged before this one did.
        let mut moved = a;
        moved.file = id("a.rs", Section::Staged);
        store.replace(Some(&moved), Some(c.clone())).unwrap();
        assert_eq!(store.load().unwrap(), vec![c.clone(), b.clone()]);
        store.replace(Some(&c), None).unwrap();
        assert_eq!(store.load().unwrap(), vec![b]);

        // An unreadable file is reported and left alone, until cleared.
        fs::write(store.path(), "not json").unwrap();
        assert!(store.replace(None, Some(c)).is_err());
        assert_eq!(fs::read_to_string(store.path()).unwrap(), "not json");
        store.clear().unwrap();
        store.clear().unwrap();
        assert_eq!(store.load().unwrap(), vec![]);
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
            "## a.rs:7 (staged, removed from above this line, was line 9)\n\n\
             ````\n/// ```\n````\n\nwhy?\n"
        );
        // A deleted file has no line 7 to look at.
        let deleted = changed_file("a.rs", EditKind::Deleted, Change::Unstaged);
        let text = placed_entry(&c, removed, &deleted);
        assert!(text.starts_with("## a.rs:9 (the file is deleted)\n"));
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
        let renamed = || {
            let from = "a.rs".into();
            changed_file("b.rs", EditKind::Renamed { from }, Change::Staged)
        };
        let mut check = |files, followed, path, section| {
            assert_eq!(follow_files(&mut comments, &GitState { files }), followed);
            assert_eq!(comments[0].file, id(path, section));
        };
        // Partially staged: stays with the part it is about.
        check(vec![staged(), unstaged()], Unchanged, "a.rs", Unstaged);
        // Then all of it is staged, and edited again.
        check(vec![staged()], Moved, "a.rs", Staged);
        check(vec![staged(), unstaged()], Unchanged, "a.rs", Staged);
        // Gone, then back under another name, then that is undone.
        check(vec![], Unchanged, "a.rs", Staged);
        check(vec![renamed()], Moved, "b.rs", Staged);
        check(vec![], Unchanged, "b.rs", Staged);
        check(vec![unstaged()], Moved, "a.rs", Unstaged);
    }

    #[test]
    fn comments_on_files_that_left_the_list_are_exported() {
        let text = to_markdown(&[comment("still here")], &GitState::default());
        assert!(text.starts_with("## a.rs:3 (no longer in the diff)\n"));
        assert!(text.contains("still here"));
    }
}
