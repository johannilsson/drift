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
use crate::excerpt::Fit;
use crate::wrap::{prose_width, wrap_words};
use crate::{ChangedFile, FileId, GitState, RowState, Section, theme};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comment {
    /// The file's entry in the list, kept up to date by [`follow_files`].
    pub file: FileId,
    pub anchor: Anchor,
    pub text: String,
}

/// A comment being written.
#[derive(Debug, Clone)]
pub struct Draft {
    pub file: FileId,
    pub anchor: Anchor,
    /// The comment being edited; `None` for a new one.
    pub replaces: Option<Comment>,
    pub input: Input,
}

impl Draft {
    pub fn new(file: FileId, anchor: Anchor) -> Self {
        Draft {
            file,
            anchor,
            replaces: None,
            input: Input::default(),
        }
    }

    pub fn edit(comment: Comment) -> Self {
        Draft {
            file: comment.file.clone(),
            anchor: comment.anchor.clone(),
            input: Input::new(comment.text.clone()),
            replaces: Some(comment),
        }
    }

    /// Goes along when the file it is on got another entry in the list.
    pub fn move_to(&mut self, file: &FileId) {
        self.file = file.clone();
        if let Some(comment) = &mut self.replaces {
            comment.file = file.clone();
        }
    }

    /// The comment this makes when saved, or `None` if nothing was written.
    pub fn finish(&self) -> Option<Comment> {
        let text = self.input.text.trim();
        (!text.is_empty()).then(|| Comment {
            file: self.file.clone(),
            anchor: self.anchor.clone(),
            text: text.to_string(),
        })
    }
}

/// What stands under a line of the diff.
#[derive(Debug, Clone)]
pub enum Remark {
    Comment(Comment),
    Draft(Draft),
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
        match old.and_then(|old| comments.iter().position(|c| c == old)) {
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

/// Moves comments along with files that got another entry in the list: when they
/// are staged, unstaged or renamed. Those on files that left it stay as they are.
///
/// A comment stays with the part of a file it is about: once it is on the staged
/// part, new unstaged changes don't take it along.
pub fn follow_files(comments: &mut [Comment], state: &GitState) -> Followed {
    let mut followed = Followed::Unchanged;
    for comment in comments {
        if let Some(file) = state.shown_file(&comment.file).map(ChangedFile::id)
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
        entries.extend(file_entries(here, places, file.section()));
    }
    for comment in comments {
        if state.shown_file(&comment.file).is_none() {
            let gone = "no longer in the diff".to_string();
            entries.push(entry(comment, comment.anchor.at, &[gone]));
        }
    }
    entries.join("\n")
}

/// The entries of one file's comments, in the order of its diff.
fn file_entries(comments: Vec<&Comment>, places: Vec<Placement>, section: Section) -> Vec<String> {
    let mut in_order: Vec<_> = comments.into_iter().zip(places).collect();
    in_order.sort_by(|(_, a), (_, b)| a.at.cmp_in_diff(b.at));
    in_order
        .into_iter()
        .map(|(comment, place)| entry(comment, place.at, &notes(place, section)))
        .collect()
}

/// What a reader must know about a line besides its number.
fn notes(place: Placement, section: Section) -> Vec<String> {
    let mut notes = Vec::new();
    if section == Section::Staged {
        notes.push("staged".to_string());
    }
    if let LineAt::Removed { old, .. } = place.at {
        notes.push(format!("removed from above this line, was line {old}"));
    }
    if place.fit == Fit::Changed {
        notes.push("line changed since the comment".to_string());
    }
    notes
}

fn entry(comment: &Comment, at: LineAt, notes: &[String]) -> String {
    let mut out = format!("## {}:{}", comment.file.path, at.new_line());
    if !notes.is_empty() {
        let _ = write!(out, " ({})", notes.join(", "));
    }
    let code = &comment.anchor.text;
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
    use crate::excerpt::Excerpt;
    use crate::{Change, Edit, EditKind, LineCounts};

    fn comment(text: &str) -> Comment {
        Comment {
            file: FileId {
                path: "a.rs".into(),
                section: Section::Unstaged,
            },
            anchor: Anchor {
                at: LineAt::New(3),
                text: "let x = 1;".into(),
                excerpt: Excerpt::around(1, &["let x = 1;"]),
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
        assert_eq!(boxed(Remark::Draft(draft), 20).len(), 5);
    }

    #[test]
    fn draft_becomes_a_comment() {
        let old = comment("old");
        let staged = FileId {
            path: "a.rs".into(),
            section: Section::Staged,
        };
        let mut draft = Draft::edit(old.clone());
        draft.input.insert(" and new \n");
        assert_eq!(draft.finish().unwrap().text, "old and new");
        assert_eq!(draft.finish().unwrap().file, old.file);
        // Staged while it was open: the comment it replaces moved along too.
        draft.move_to(&staged);
        assert_eq!(draft.finish().unwrap().file, staged);
        assert_eq!(draft.replaces.unwrap().file, staged);

        let mut empty = Draft::new(old.file, old.anchor);
        empty.input.insert("  \n");
        assert_eq!(empty.finish(), None);
    }

    #[test]
    fn store_adds_replaces_and_removes() {
        let dir = std::env::temp_dir().join(format!("drift-test-{}", std::process::id()));
        let store = Store::new(&dir);
        assert_eq!(store.load().unwrap(), vec![]);
        let (a, b, c) = (comment("a"), comment("b"), comment("c"));
        store.replace(None, Some(a.clone())).unwrap();
        store.replace(None, Some(b.clone())).unwrap();
        store.replace(Some(&a), Some(c.clone())).unwrap();
        assert_eq!(store.load().unwrap(), vec![c.clone(), b.clone()]);
        store.replace(Some(&c), None).unwrap();
        assert_eq!(store.load().unwrap(), vec![b]);

        // An unreadable file is reported and left alone, until cleared.
        fs::write(store.path(), "not json").unwrap();
        assert!(store.replace(None, Some(a)).is_err());
        assert_eq!(fs::read_to_string(store.path()).unwrap(), "not json");
        store.clear().unwrap();
        store.clear().unwrap();
        assert_eq!(store.load().unwrap(), vec![]);
        fs::remove_dir_all(&dir).unwrap();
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
        let mut c = comment("why?");
        c.anchor.text = "/// ```".into();
        let place = Placement {
            at: LineAt::Removed { old: 9, above: 7 },
            fit: Fit::Same,
        };
        assert_eq!(
            entry(&c, place.at, &notes(place, Section::Staged)),
            "## a.rs:7 (staged, removed from above this line, was line 9)\n\n\
             ````\n/// ```\n````\n\nwhy?\n"
        );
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
        let entries = file_entries(comments.iter().collect(), places, Section::Unstaged);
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
        let mut comments = [comment("c")];
        let mut follow = |files| {
            let followed = follow_files(&mut comments, &GitState { files });
            (followed, comments[0].file.clone())
        };
        let id = |path: &str, section| FileId {
            path: path.into(),
            section,
        };
        let unstaged = || changed_file("a.rs", Modified, Change::Unstaged);
        let staged = || changed_file("a.rs", Modified, Change::Staged);
        let renamed = |change| {
            let from = "a.rs".into();
            changed_file("b.rs", EditKind::Renamed { from }, change)
        };
        // Partially staged: stays with the part it is about.
        let here = id("a.rs", Section::Unstaged);
        assert_eq!(
            follow(vec![staged(), unstaged()]),
            (Followed::Unchanged, here)
        );
        // Then all of it is staged, and edited again.
        let here = id("a.rs", Section::Staged);
        assert_eq!(follow(vec![staged()]), (Followed::Moved, here.clone()));
        assert_eq!(
            follow(vec![staged(), unstaged()]),
            (Followed::Unchanged, here.clone())
        );
        // Gone, then back under another name.
        assert_eq!(follow(vec![]), (Followed::Unchanged, here));
        let here = id("b.rs", Section::Staged);
        assert_eq!(
            follow(vec![renamed(Change::Staged)]),
            (Followed::Moved, here)
        );
    }

    #[test]
    fn comments_on_files_that_left_the_list_are_exported() {
        let text = to_markdown(&[comment("still here")], &GitState::default());
        assert!(text.starts_with("## a.rs:3 (no longer in the diff)\n"));
        assert!(text.contains("still here"));
    }
}
