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

use crate::diff::{self, Anchor, Fit, LineAt, PlacedRemark, Placement};
use crate::wrap::{char_width, wrap_words};
use crate::{FileId, GitState, RowState, Section, theme};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comment {
    /// The file's entry in the list when the comment was written.
    pub file: FileId,
    pub anchor: Anchor,
    pub text: String,
}

/// A comment being written.
#[derive(Debug, Clone)]
pub struct Draft {
    pub anchor: Anchor,
    /// The comment being edited; `None` for a new one.
    pub replaces: Option<Comment>,
    pub input: Input,
}

impl Draft {
    pub fn new(anchor: Anchor) -> Self {
        Draft {
            anchor,
            replaces: None,
            input: Input::default(),
        }
    }

    pub fn edit(comment: Comment) -> Self {
        Draft {
            anchor: comment.anchor.clone(),
            input: Input::new(comment.text.clone()),
            replaces: Some(comment),
        }
    }

    /// The comment this makes when saved, or `None` if nothing was written. An
    /// edited comment stays with its file; a new one goes to `file`.
    pub fn finish(&self, file: FileId) -> Option<Comment> {
        let text = self.input.text.trim();
        (!text.is_empty()).then(|| Comment {
            file: self.replaces.as_ref().map_or(file, |c| c.file.clone()),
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
    /// Byte offset the next character goes to; always on a character boundary.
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
        let before = self.text[..self.caret].chars().next_back();
        self.caret -= before.map_or(0, char::len_utf8);
    }

    pub fn right(&mut self) {
        let after = self.text[self.caret..].chars().next();
        self.caret += after.map_or(0, char::len_utf8);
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
/// Columns a box takes besides its text: `│ ` and ` │`.
const FRAME: usize = 4;

/// Columns for the text of a box on a screen of `columns`.
fn text_width(columns: usize) -> usize {
    columns
        .saturating_sub(INDENT)
        .min(MAX_WIDTH)
        .saturating_sub(FRAME)
        .max(1)
}

/// Where a label stands in a box's border.
#[derive(Clone, Copy)]
enum Side {
    Left,
    Right,
}

/// A border `inner` columns wide between its `corners`, with a label if it fits.
fn border(
    corners: [char; 2],
    label: Vec<Span<'static>>,
    side: Side,
    inner: usize,
) -> Vec<Span<'static>> {
    let label_width: usize = label.iter().map(Span::width).sum();
    // One dash and one space on each side.
    let label = if label_width + 4 <= inner {
        label
    } else {
        Vec::new()
    };
    let [first, last] = corners;
    if label.is_empty() {
        return vec![Span::raw(format!("{first}{}{last}", "─".repeat(inner)))];
    }
    let rest = "─".repeat(inner - label_width - 3);
    let (before, after) = match side {
        Side::Left => (format!("{first}─ "), format!(" {rest}{last}")),
        Side::Right => (format!("{first}{rest} "), format!(" ─{last}")),
    };
    let mut spans = vec![Span::raw(before)];
    spans.extend(label);
    spans.push(Span::raw(after));
    spans
}

/// Keys and what they do, such as `d delete`, as shown in a box's border.
fn hints(pairs: &[[&'static str; 2]]) -> Vec<Span<'static>> {
    let t = theme::current();
    let mut spans = Vec::new();
    for [key, action] in pairs {
        if !spans.is_empty() {
            spans.push(Span::raw("  "));
        }
        let style = Style::default().fg(t.accent).add_modifier(Modifier::BOLD);
        spans.push(Span::styled(*key, style));
        spans.push(Span::styled(
            format!(" {action}"),
            Style::default().fg(t.dim),
        ));
    }
    spans
}

/// A row of a box's text, with the character at the caret, if it is in this
/// row, in reverse video.
fn text_spans(text: &str, row: Range<usize>, caret: Option<usize>) -> Vec<Span<'static>> {
    let style = Style::default().fg(theme::current().text);
    let Some(caret) = caret else {
        return vec![Span::styled(text[row].to_string(), style)];
    };
    let at_caret = text[caret..row.end].chars().next();
    let after = caret + at_caret.map_or(0, char::len_utf8);
    vec![
        Span::styled(text[row.start..caret].to_string(), style),
        Span::styled(
            at_caret.unwrap_or(' ').to_string(),
            style.add_modifier(Modifier::REVERSED),
        ),
        Span::styled(text[after..row.end].to_string(), style),
    ]
}

/// The row of `rows` the caret is in.
fn caret_in(rows: &[Range<usize>], caret: usize) -> usize {
    rows.partition_point(|row| row.start <= caret)
        .saturating_sub(1)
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
    let width = text_width(columns);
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
            hints(&[["⏎", "save"], ["esc", "cancel"]]),
        ),
        Remark::Comment(comment) => {
            let footer = match state {
                RowState::UnderCursor => hints(&[["c", "edit"], ["d", "delete"]]),
                RowState::Plain => Vec::new(),
            };
            (&comment.text, None, t.dim, footer)
        }
    };

    // Between the corners: the text, and a space on each side.
    let inner = width + FRAME - 2;
    let rows = wrap_words(text, width);
    let caret_row = caret.map(|caret| caret_in(&rows, caret));

    let mut lines = vec![border(['┌', '┐'], title, Side::Left, inner)];
    for (i, row) in rows.into_iter().enumerate() {
        let caret = caret.filter(|_| caret_row == Some(i));
        let spans = text_spans(text, row, caret);
        let used: usize = spans
            .iter()
            .flat_map(|s| s.content.chars())
            .map(char_width)
            .sum();
        let mut line = vec![Span::raw("│ ")];
        line.extend(spans);
        // The space a row breaks after may take the padding's column.
        let padding = " ".repeat((inner - 1).saturating_sub(used));
        line.push(Span::raw(format!("{padding}│")));
        lines.push(line);
    }
    lines.push(border(['└', '┘'], footer, Side::Right, inner));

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

/// The file comments are kept in.
#[derive(Debug)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn new(git_dir: &Path) -> Self {
        Store {
            path: git_dir.join("drift").join("comments.json"),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> io::Result<Vec<Comment>> {
        match fs::read(&self.path) {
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
    fn save(&self, comments: &[Comment]) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let new = self.path.with_extension("json.new");
        fs::write(&new, serde_json::to_vec_pretty(comments)?)?;
        fs::rename(&new, &self.path)
    }

    pub fn clear(&self) -> io::Result<()> {
        match fs::remove_file(&self.path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

// ---------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------

/// `1 comment`, `2 comments`.
pub fn count_label(n: usize) -> String {
    format!("{n} comment{}", if n == 1 { "" } else { "s" })
}

/// All comments as markdown, in the order of the file list and by line, each
/// with the place its line is at now. Last come those on files that are no
/// longer in the list, with the place they were at.
pub fn to_markdown(comments: &[Comment], state: &GitState) -> String {
    let mut entries = Vec::new();
    for file in &state.files {
        let on_file: Vec<&Comment> = state.comments_on(file, comments).collect();
        if on_file.is_empty() {
            continue;
        }
        let places = diff::place_all(file, on_file.iter().map(|c| &c.anchor));
        let mut by_line: Vec<_> = on_file.into_iter().zip(places).collect();
        by_line.sort_by_key(|(_, place)| place.at.new_line());
        for (comment, place) in by_line {
            entries.push(entry(comment, place, &notes(place, file.section())));
        }
    }
    for comment in comments {
        if state.shown_file(&comment.file).is_none() {
            let place = Placement {
                at: comment.anchor.at,
                fit: Fit::Same,
            };
            entries.push(entry(comment, place, &["no longer in the diff"]));
        }
    }
    entries.join("\n")
}

/// What a reader must know about a line besides its number.
fn notes(place: Placement, section: Section) -> Vec<&'static str> {
    let mut notes = Vec::new();
    if section == Section::Staged {
        notes.push("staged");
    }
    if let LineAt::Removed { .. } = place.at {
        notes.push("removed from above this line");
    }
    if place.fit == Fit::Changed {
        notes.push("line changed since the comment");
    }
    notes
}

fn entry(comment: &Comment, place: Placement, notes: &[&str]) -> String {
    let mut out = format!("## {}:{}", comment.file.path, place.at.new_line());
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

    fn comment(text: &str) -> Comment {
        Comment {
            file: FileId {
                path: "a.rs".into(),
                section: Section::Unstaged,
            },
            anchor: Anchor {
                at: LineAt::New(3),
                text: "let x = 1;".into(),
                landmark: None,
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
        let text = "a comment that is long enough to wrap, 你好\nand a second line";
        for columns in [20, 31, 60, 200] {
            let rows = boxed(Remark::Comment(comment(text)), columns);
            let widths: Vec<usize> = rows.iter().map(|r| Line::raw(r.as_str()).width()).collect();
            assert!(widths.iter().all(|w| *w == widths[0]), "{rows:#?}");
            assert!(widths[0] <= columns, "{rows:#?}");
        }
    }

    #[test]
    fn draft_box_has_a_row_for_the_caret() {
        let mut draft = Draft::new(comment("").anchor);
        assert_eq!(caret_row(&draft, 20), 1);
        draft.input.insert("one two three\n");
        // 12 columns of text: "one two " / "three" / "".
        assert_eq!(caret_row(&draft, 20), 3);
        assert_eq!(boxed(Remark::Draft(draft), 20).len(), 5);
    }

    #[test]
    fn draft_becomes_a_comment() {
        let old = comment("old");
        let other_file = FileId {
            path: "a.rs".into(),
            section: Section::Staged,
        };
        let mut draft = Draft::edit(old.clone());
        draft.input.insert(" and new \n");
        let saved = draft.finish(other_file.clone()).unwrap();
        assert_eq!(saved.text, "old and new");
        assert_eq!(saved.file, old.file);
        let mut empty = Draft::new(old.anchor);
        empty.input.insert("  \n");
        assert_eq!(empty.finish(other_file), None);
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
        fs::write(&store.path, "not json").unwrap();
        assert!(store.replace(None, Some(a)).is_err());
        assert_eq!(fs::read_to_string(&store.path).unwrap(), "not json");
        store.clear().unwrap();
        store.clear().unwrap();
        assert_eq!(store.load().unwrap(), vec![]);
        fs::remove_dir_all(&dir).unwrap();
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
            entry(&c, place, &notes(place, Section::Staged)),
            "## a.rs:7 (staged, removed from above this line)\n\n\
             ````\n/// ```\n````\n\nwhy?\n"
        );
    }

    #[test]
    fn comments_on_files_that_left_the_list_are_exported() {
        let text = to_markdown(&[comment("still here")], &GitState::default());
        assert!(text.starts_with("## a.rs:3 (no longer in the diff)\n"));
        assert!(text.contains("still here"));
    }
}
