//! Diff model with expandable context.
//!
//! The raw `git diff` output is parsed into hunks. The unchanged regions between
//! hunks ("gaps") are filled from the new side of the diff (working tree for
//! unstaged changes, index for staged ones). The user can reveal lines in a gap;
//! revealed lines are tracked by their new-side line number so they survive a
//! refresh on a best-effort basis.
//!
//! Rendering splits the hunks plus revealed context into segments, runs of
//! lines shown together, with collapsed gaps between them.
//!
//! Comments attach to a line by its [`Anchor`]. Each render looks the line up
//! again, so a comment follows its line when the file changes.

use std::collections::BTreeSet;
use std::ops::Range;
use std::process::Command;
use std::sync::OnceLock;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde::{Deserialize, Serialize};
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, Theme, ThemeSet};
use syntect::parsing::{SyntaxReference, SyntaxSet};

use crate::comment::{Comment, Draft, Remark};
use crate::theme::{self, ChangeBackgrounds};
use crate::{ChangedFile, Section, run_git};

/// Number of lines revealed by one expand step.
pub const EXPAND_STEP: usize = 20;

/// Which way a gap bar expands. A large gap between two hunks gets two bars: a
/// `Down` bar under the hunk above and an `Up` bar over the hunk below.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Bar {
    Down,
    Up,
    /// Small gap: one bar that reveals everything.
    Single,
}

impl Bar {
    pub fn default_dir(self) -> ExpandDir {
        match self {
            Bar::Down => ExpandDir::Down,
            Bar::Up => ExpandDir::Up,
            Bar::Single => ExpandDir::All,
        }
    }
}

/// A collapsed run of unchanged lines.
#[derive(Debug, Clone, PartialEq)]
pub struct Gap {
    /// New-side line numbers (1-based).
    pub lines: Range<usize>,
    /// Function context git prints for the hunk below, if any.
    pub context: String,
}

/// Where a line of code is in the diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LineAt {
    /// An added or unchanged line, by its number in the new file.
    New(usize),
    /// A removed line: its number in the old file, and that of the line in the
    /// new file it stood above.
    Removed { old: usize, above: usize },
}

impl LineAt {
    /// Lines between two places in the same file; `None` if one is in the old
    /// file and the other in the new.
    fn distance(self, other: LineAt) -> Option<usize> {
        match (self, other) {
            (LineAt::New(a), LineAt::New(b))
            | (LineAt::Removed { old: a, .. }, LineAt::Removed { old: b, .. }) => {
                Some(a.abs_diff(b))
            }
            _ => None,
        }
    }

    /// The line in the new file to look at for this one.
    pub fn new_line(self) -> usize {
        match self {
            LineAt::New(line) | LineAt::Removed { above: line, .. } => line,
        }
    }
}

/// A line of code as it was when it was commented on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Anchor {
    pub at: LineAt,
    /// The code, without its diff prefix.
    pub text: String,
    /// `None` if no line above can serve as one.
    pub landmark: Option<Landmark>,
}

/// The nearest line above an anchor's that has words in it. It tells how far
/// the code has moved when the anchor's own line was edited.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Landmark {
    /// Its number in the new file.
    pub line: usize,
    pub text: String,
}

impl Landmark {
    /// The landmark for `line` of the new file, or a line removed from above it.
    fn above(line: usize, new_side: &[String]) -> Option<Self> {
        let above = &new_side[..(line - 1).min(new_side.len())];
        // Lines such as `}` are everywhere.
        let i = above
            .iter()
            .rposition(|text| text.contains(char::is_alphanumeric))?;
        Some(Landmark {
            line: i + 1,
            text: above[i].clone(),
        })
    }
}

/// Whether an anchor's line is still in the diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fit {
    Same,
    /// The line was edited or is gone, so its place is a guess by line number.
    Changed,
}

/// Where an anchor's line is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    pub at: LineAt,
    pub fit: Fit,
}

/// A remark, and where its line is now.
#[derive(Debug, Clone)]
pub struct PlacedRemark {
    pub remark: Remark,
    pub placement: Placement,
}

impl PlacedRemark {
    /// `None` for a draft.
    pub fn comment(&self) -> Option<&Comment> {
        match &self.remark {
            Remark::Comment(comment) => Some(comment),
            Remark::Draft(_) => None,
        }
    }

    /// `None` for a saved comment.
    pub fn draft(&self) -> Option<&Draft> {
        match &self.remark {
            Remark::Comment(_) => None,
            Remark::Draft(draft) => Some(draft),
        }
    }
}

#[derive(Debug, Clone)]
pub enum DiffRow {
    /// A line that is not code, such as a diff header. Its continuation rows,
    /// when wrapped, are indented by `indent` columns.
    Line { line: Line<'static>, indent: usize },
    /// A line of code. `indent` clears the line number gutter and `+`/`-` prefix.
    Code {
        line: Line<'static>,
        indent: usize,
        anchor: Anchor,
    },
    /// A bar that stands for a gap and expands it.
    Gap { gap: Gap, bar: Bar },
    /// A comment, under the line it is about.
    Remark(PlacedRemark),
}

impl DiffRow {
    /// The new-side lines a gap bar hides.
    pub fn hidden_lines(&self) -> Option<&Range<usize>> {
        match self {
            DiffRow::Gap { gap, .. } => Some(&gap.lines),
            DiffRow::Line { .. } | DiffRow::Code { .. } | DiffRow::Remark(_) => None,
        }
    }

    /// The comment on this row, saved or being written.
    pub fn remark(&self) -> Option<&PlacedRemark> {
        match self {
            DiffRow::Remark(placed) => Some(placed),
            DiffRow::Line { .. } | DiffRow::Code { .. } | DiffRow::Gap { .. } => None,
        }
    }

    pub fn is_remark(&self) -> bool {
        self.remark().is_some()
    }

    /// The comment being written on this row.
    pub fn draft(&self) -> Option<&Draft> {
        self.remark()?.draft()
    }
}

/// Bars for one gap in a file of `n` lines.
fn gap_rows(gap: Gap, n: usize) -> Vec<DiffRow> {
    let at_top = gap.lines.start == 1;
    let at_bottom = gap.lines.end == n + 1;
    if gap.lines.len() <= EXPAND_STEP || (at_top && at_bottom) {
        return vec![DiffRow::Gap {
            gap,
            bar: Bar::Single,
        }];
    }
    let mut rows = Vec::new();
    if !at_top {
        // Sits under the hunk above; the context belongs to the hunk below.
        let gap = Gap {
            lines: gap.lines.clone(),
            context: String::new(),
        };
        rows.push(DiffRow::Gap {
            gap,
            bar: Bar::Down,
        });
    }
    if !at_bottom {
        rows.push(DiffRow::Gap { gap, bar: Bar::Up });
    }
    rows
}

/// A line of a hunk, or a revealed one.
#[derive(Debug, Clone, PartialEq)]
struct DiffLine {
    /// With its ` `/`+`/`-`/`\` prefix.
    text: String,
    /// `None` for git's `\ No newline at end of file`.
    at: Option<LineAt>,
}

/// A line's ` `/`+`/`-`/`\` prefix, and what follows it.
struct Prefixed<'a> {
    prefix: &'a str,
    code: &'a str,
}

impl DiffLine {
    fn parts(&self) -> Prefixed<'_> {
        let len = self.text.chars().next().map_or(0, char::len_utf8);
        let (prefix, code) = self.text.split_at(len);
        Prefixed { prefix, code }
    }

    /// What a comment on this line of a file with `new_side` is anchored by.
    fn anchor(&self, new_side: &[String]) -> Option<Anchor> {
        let at = self.at?;
        Some(Anchor {
            at,
            text: self.parts().code.to_string(),
            landmark: Landmark::above(at.new_line(), new_side),
        })
    }
}

#[derive(Debug, Clone)]
struct Hunk {
    /// Old-side line numbers (1-based).
    old_lines: Range<usize>,
    /// New-side line numbers (1-based).
    new_lines: Range<usize>,
    /// Function context git prints after the second `@@`.
    context: String,
    lines: Vec<DiffLine>,
}

/// The lines a hunk header's `-12,5`, `+12` or `+0,0` stands for.
fn parse_range(s: &str) -> Option<Range<usize>> {
    let s = s.strip_prefix(['-', '+'])?;
    let (start, len): (usize, usize) = match s.split_once(',') {
        Some((start, len)) => (start.parse().ok()?, len.parse().ok()?),
        None => (s.parse().ok()?, 1),
    };
    // With len 0, git's start is the line *before* the (empty) range.
    let start = if len == 0 { start + 1 } else { start };
    Some(start..start + len)
}

fn parse_hunk_header(line: &str) -> Option<Hunk> {
    let rest = line.strip_prefix("@@ ")?;
    let (ranges, context) = rest.split_once(" @@")?;
    let mut parts = ranges.split_whitespace();
    Some(Hunk {
        old_lines: parse_range(parts.next()?)?,
        new_lines: parse_range(parts.next()?)?,
        context: context.trim().to_string(),
        lines: Vec::new(),
    })
}

/// A raw diff, taken apart.
struct FileDiff {
    /// The lines above the first hunk.
    header: Vec<String>,
    hunks: Vec<Hunk>,
}

fn parse_diff(raw: &str) -> FileDiff {
    let mut header = Vec::new();
    let mut hunks: Vec<Hunk> = Vec::new();
    // The numbers of the next line on each side.
    let mut old = 1;
    let mut new = 1;
    for line in raw.lines() {
        if line.starts_with("@@ ")
            && let Some(h) = parse_hunk_header(line)
        {
            old = h.old_lines.start;
            new = h.new_lines.start;
            hunks.push(h);
        } else if let Some(h) = hunks.last_mut() {
            let at = match line.chars().next() {
                Some('\\') => None,
                Some('-') => {
                    old += 1;
                    Some(LineAt::Removed {
                        old: old - 1,
                        above: new,
                    })
                }
                prefix => {
                    if prefix != Some('+') {
                        old += 1;
                    }
                    new += 1;
                    Some(LineAt::New(new - 1))
                }
            };
            h.lines.push(DiffLine {
                text: line.to_string(),
                at,
            });
        } else {
            header.push(line.to_string());
        }
    }
    FileDiff { header, hunks }
}

/// The lines of the file as the diff's new side has it; none if it is gone.
fn new_side_content(file: &ChangedFile) -> Vec<String> {
    let text = match file.section() {
        Section::Staged => run_git(&["show", &format!(":{}", file.path)]),
        Section::Unstaged | Section::Untracked => std::fs::read(&file.path)
            .ok()
            .map(|b| String::from_utf8_lossy(&b).into_owned()),
    };
    text.map_or_default(|t| t.lines().map(str::to_string).collect())
}

/// The lines of the new file that read `text`.
fn lines_reading<'a>(text: &'a str, new_side: &'a [String]) -> impl Iterator<Item = usize> + 'a {
    new_side
        .iter()
        .zip(1..)
        .filter(move |(line, _)| *line == text)
        .map(|(_, number)| number)
}

/// Finds the line `anchor` is about: the one with the same code nearest to
/// where it was, or failing that the line that is now in its place.
fn place(anchor: &Anchor, hunks: &[Hunk], new_side: &[String]) -> Placement {
    let in_hunks = hunks
        .iter()
        .flat_map(|h| &h.lines)
        .filter(|line| line.parts().code == anchor.text)
        .filter_map(|line| line.at);
    let nearest = lines_reading(&anchor.text, new_side)
        .map(LineAt::New)
        .chain(in_hunks)
        .filter(|at| at.distance(anchor.at).is_some())
        .min_by_key(|at| at.distance(anchor.at));
    if let Some(at) = nearest {
        return Placement { at, fit: Fit::Same };
    }

    let was_at = anchor.at.new_line();
    let moved_to = anchor.landmark.as_ref().and_then(|landmark| {
        lines_reading(&landmark.text, new_side)
            .min_by_key(|now| now.abs_diff(landmark.line))
            .map(|now| now + was_at - landmark.line)
    });
    let line = moved_to.unwrap_or(was_at);
    Placement {
        at: LineAt::New(line.clamp(1, new_side.len().max(1))),
        fit: Fit::Changed,
    }
}

/// Where each anchor's line is in the file's diff now, in the order given.
pub fn place_all<'a>(
    file: &ChangedFile,
    anchors: impl Iterator<Item = &'a Anchor>,
) -> Vec<Placement> {
    let hunks = parse_diff(&git_diff(file)).hunks;
    let content = new_side_content(file);
    anchors.map(|a| place(a, &hunks, &content)).collect()
}

/// Puts each remark under its line, after those already there. One whose line
/// is not among `rows` goes last, so that none is ever hidden.
fn insert_remarks(rows: &mut Vec<DiffRow>, remarks: Vec<PlacedRemark>) {
    for placed in remarks {
        let line = rows.iter().position(
            |row| matches!(row, DiffRow::Code { anchor, .. } if anchor.at == placed.placement.at),
        );
        let row = line.map_or(rows.len(), |line| {
            let others = rows[line + 1..].iter().take_while(|row| row.is_remark());
            line + 1 + others.count()
        });
        rows.insert(row, DiffRow::Remark(placed));
    }
}

/// Something the diff shows as it is.
enum Shown<'a> {
    /// A revealed line, by its new-side number.
    Revealed {
        number: usize,
        text: &'a str,
    },
    Hunk(&'a Hunk),
}

enum Item<'a> {
    Shown(Shown<'a>),
    Hidden(Gap),
}

/// A contiguous run of displayed diff lines.
struct Segment {
    lines: Vec<DiffLine>,
    /// First new-side line number covered by this segment.
    first_line: usize,
}

impl Segment {
    /// `None` if there is nothing in `run`.
    fn from_run(run: &[Shown]) -> Option<Self> {
        let first_line = match run.first()? {
            Shown::Revealed { number, .. } => *number,
            Shown::Hunk(h) => h.new_lines.start,
        };
        let mut lines = Vec::new();
        for shown in run {
            match shown {
                Shown::Revealed { number, text } => lines.push(DiffLine {
                    text: format!(" {text}"),
                    at: Some(LineAt::New(*number)),
                }),
                Shown::Hunk(h) => lines.extend(h.lines.iter().cloned()),
            }
        }
        Some(Segment { lines, first_line })
    }
}

/// Element of the final layout: either a segment or a gap.
enum Block {
    Segment(Segment),
    Gap(Gap),
}

/// The unchanged `lines` between two hunks: the revealed ones, and gaps for the rest.
fn unchanged_items<'a>(
    lines: Range<usize>,
    new_side: &'a [String],
    revealed: &BTreeSet<usize>,
    context: &str,
) -> Vec<Item<'a>> {
    let mut items: Vec<Item<'a>> = Vec::new();
    for number in lines.start..lines.end.min(new_side.len() + 1) {
        if revealed.contains(&number) {
            items.push(Item::Shown(Shown::Revealed {
                number,
                text: &new_side[number - 1],
            }));
        } else if let Some(Item::Hidden(gap)) = items.last_mut() {
            gap.lines.end = number + 1;
        } else {
            items.push(Item::Hidden(Gap {
                lines: number..number + 1,
                context: context.to_string(),
            }));
        }
    }
    items
}

fn layout(hunks: &[Hunk], content: &[String], revealed: &BTreeSet<usize>) -> Vec<Block> {
    let mut items = Vec::new();
    // The first new-side line after the last hunk so far.
    let mut next = 1;
    for h in hunks {
        let between = next..h.new_lines.start;
        items.extend(unchanged_items(between, content, revealed, &h.context));
        items.push(Item::Shown(Shown::Hunk(h)));
        next = h.new_lines.end;
    }
    if !hunks.is_empty() {
        let rest = next..content.len() + 1;
        items.extend(unchanged_items(rest, content, revealed, ""));
    }

    let mut blocks = Vec::new();
    let mut run: Vec<Shown> = Vec::new();
    for item in items {
        match item {
            Item::Shown(shown) => run.push(shown),
            Item::Hidden(gap) => {
                blocks.extend(Segment::from_run(&run).map(Block::Segment));
                run.clear();
                blocks.push(Block::Gap(gap));
            }
        }
    }
    blocks.extend(Segment::from_run(&run).map(Block::Segment));
    blocks
}

fn colorize(line: &str) -> Line<'static> {
    let t = theme::current();
    let owned = line.to_string();
    if owned.starts_with('+') && !owned.starts_with("+++") {
        Line::from(Span::styled(owned, Style::default().fg(t.added)))
    } else if owned.starts_with('-') && !owned.starts_with("---") {
        Line::from(Span::styled(owned, Style::default().fg(t.removed)))
    } else if owned.starts_with("@@") {
        Line::from(Span::styled(owned, Style::default().fg(t.hunk_header)))
    } else if owned.starts_with(' ') || owned.is_empty() {
        Line::from(owned)
    } else {
        // File headers: `diff --git`, `index`, `---`, `+++`, mode lines.
        Line::from(Span::styled(owned, Style::default().fg(t.dim)))
    }
}

fn header_row(line: &str) -> DiffRow {
    DiffRow::Line {
        line: colorize(line),
        indent: 0,
    }
}

/// bat's syntaxes: many more languages than syntect's defaults (TOML,
/// TypeScript, Dockerfile, ...).
fn syntax_set() -> &'static SyntaxSet {
    static SET: OnceLock<SyntaxSet> = OnceLock::new();
    SET.get_or_init(two_face::syntax::extra_newlines)
}

/// The syntect theme named by the active drift theme. Themes without one still
/// get a syntect theme here (highlighter state needs one) but stay uncolored:
/// see [`highlight`].
fn syntax_theme() -> &'static Theme {
    static THEME: OnceLock<Theme> = OnceLock::new();
    THEME.get_or_init(|| {
        let mut themes = ThemeSet::load_defaults().themes;
        let name = theme::current().syntax.unwrap_or("base16-ocean.dark");
        themes
            .remove(name)
            .expect("a test checks that syntect has each theme named in `theme`")
    })
}

/// Picks a syntax by file extension (or full name, e.g. `Makefile`).
fn syntax_for(path: &str) -> &'static SyntaxReference {
    let ss = syntax_set();
    let p = std::path::Path::new(path);
    p.extension()
        .and_then(|e| ss.find_syntax_by_extension(&e.to_string_lossy()))
        .or_else(|| {
            p.file_name()
                .and_then(|n| ss.find_syntax_by_extension(&n.to_string_lossy()))
        })
        .unwrap_or_else(|| ss.find_syntax_plain_text())
}

/// Syntax-highlights one line of code into spans, with an optional background.
fn highlight(hl: &mut HighlightLines, code: &str, bg: Option<Color>) -> Vec<Span<'static>> {
    if theme::current().syntax.is_none() {
        let st = bg.map_or_else(Style::default, |bg| Style::default().bg(bg));
        return vec![Span::styled(code.to_string(), st)];
    }
    let with_nl = format!("{code}\n");
    let Ok(regions) = hl.highlight_line(&with_nl, syntax_set()) else {
        return vec![Span::raw(code.to_string())];
    };
    regions
        .into_iter()
        .filter_map(|(style, text)| {
            let text = text.trim_end_matches('\n');
            if text.is_empty() {
                return None;
            }
            let fg = style.foreground;
            let mut st = Style::default().fg(Color::Rgb(fg.r, fg.g, fg.b));
            if let Some(bg) = bg {
                st = st.bg(bg);
            }
            if style.font_style.contains(FontStyle::BOLD) {
                st = st.add_modifier(Modifier::BOLD);
            }
            if style.font_style.contains(FontStyle::ITALIC) {
                st = st.add_modifier(Modifier::ITALIC);
            }
            Some(Span::styled(text.to_string(), st))
        })
        .collect()
}

/// How alike a removed line and its paired added line must be, as a share of
/// matching tokens, before their changed words are emphasized. Below this the
/// whole line has changed and emphasis would only be noise.
const MIN_LINE_SIMILARITY: f32 = 0.5;

/// What a token is made of.
#[derive(Clone, Copy, PartialEq)]
enum CharClass {
    Word,
    Space,
    Punctuation,
}

impl CharClass {
    fn of(c: char) -> Self {
        if c.is_alphanumeric() || c == '_' {
            CharClass::Word
        } else if c.is_whitespace() {
            CharClass::Space
        } else {
            CharClass::Punctuation
        }
    }
}

/// Splits a line into words, runs of whitespace and single punctuation
/// characters, so `foo(bar)` -> `foo(baz)` marks only `baz`.
fn tokens(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut prev = None;
    for (i, c) in s.char_indices() {
        let class = CharClass::of(c);
        if i > start && (class == CharClass::Punctuation || prev != Some(class)) {
            out.push(&s[start..i]);
            start = i;
        }
        prev = Some(class);
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

type Ranges = Vec<Range<usize>>;

/// What differs between a removed line and the added line that replaced it.
#[derive(Debug, Default, PartialEq)]
struct ChangedWords {
    /// Byte ranges in the removed line.
    old: Ranges,
    /// Byte ranges in the added line.
    new: Ranges,
}

/// `None` when the lines are too different to compare.
fn changed_words(old: &str, new: &str) -> Option<ChangedWords> {
    let (a, b) = (tokens(old), tokens(new));
    let ops = similar::capture_diff_slices(similar::Algorithm::Myers, &a, &b);
    if similar::diff_ratio(&ops, a.len(), b.len()) < MIN_LINE_SIMILARITY {
        return None;
    }
    let offsets = |toks: &[&str]| {
        let mut v = vec![0];
        v.extend(toks.iter().scan(0, |pos, t| {
            *pos += t.len();
            Some(*pos)
        }));
        v
    };
    let (oa, ob) = (offsets(&a), offsets(&b));
    let push = |ranges: &mut Ranges, r: Range<usize>| match ranges.last_mut() {
        _ if r.is_empty() => {}
        Some(last) if last.end == r.start => last.end = r.end,
        _ => ranges.push(r),
    };
    let mut changed = ChangedWords::default();
    for op in &ops {
        if op.tag() == similar::DiffTag::Equal {
            continue;
        }
        let (o, n) = (op.old_range(), op.new_range());
        push(&mut changed.old, oa[o.start]..oa[o.end]);
        push(&mut changed.new, ob[n.start]..ob[n.end]);
    }
    Some(changed)
}

/// Changed-word ranges for each line of a segment (by index, prefix
/// excluded). Each run of removed lines directly followed by added lines is
/// paired up line by line; unpaired lines get none.
fn word_changes(lines: &[&str]) -> Vec<Ranges> {
    let mut out = vec![Vec::new(); lines.len()];
    let run_end = |from: usize, prefix: char| {
        (from..lines.len())
            .find(|&i| !lines[i].starts_with(prefix))
            .unwrap_or(lines.len())
    };
    let mut i = 0;
    while i < lines.len() {
        if !lines[i].starts_with('-') {
            i += 1;
            continue;
        }
        let adds = run_end(i, '-');
        let end = run_end(adds, '+');
        for k in 0..(adds - i).min(end - adds) {
            let (old, new) = (i + k, adds + k);
            if let Some(changed) = changed_words(&lines[old][1..], &lines[new][1..]) {
                out[old] = changed.old;
                out[new] = changed.new;
            }
        }
        i = end;
    }
    out
}

/// Restyles the parts of `spans` inside `ranges` (sorted byte offsets into the
/// spans' joined text), splitting spans where a range starts or ends.
fn emphasize(
    spans: Vec<Span<'static>>,
    ranges: &[Range<usize>],
    emph: impl Fn(Style) -> Style,
) -> Vec<Span<'static>> {
    if ranges.is_empty() {
        return spans;
    }
    let mut out = Vec::new();
    let mut pos = 0;
    for span in spans {
        let text = span.content.as_ref();
        let end = pos + text.len();
        let mut cuts = vec![pos, end];
        cuts.extend(
            ranges
                .iter()
                .flat_map(|r| [r.start, r.end])
                .filter(|&c| c > pos && c < end),
        );
        cuts.sort_unstable();
        for w in cuts.windows(2) {
            let inside = ranges.iter().any(|r| r.contains(&w[0]));
            let style = if inside { emph(span.style) } else { span.style };
            out.push(Span::styled(
                text[w[0] - pos..w[1] - pos].to_string(),
                style,
            ));
        }
        pos = end;
    }
    out
}

/// How added or removed lines are drawn.
struct ChangeStyle {
    fg: Color,
    /// `None` in themes without backgrounds, where changed words are bold instead.
    bg: Option<ChangeBackgrounds>,
}

impl ChangeStyle {
    fn line_bg(&self) -> Option<Color> {
        self.bg.map(|bg| bg.line)
    }

    /// The `+` or `-`.
    fn prefix(&self) -> Style {
        let st = Style::default().fg(self.fg);
        self.line_bg().map_or(st, |bg| st.bg(bg))
    }

    /// Highlighted code, with its changed `words` emphasized.
    fn code(&self, hl: &mut HighlightLines, code: &str, words: &Ranges) -> Vec<Span<'static>> {
        emphasize(
            highlight(hl, code, self.line_bg()),
            words,
            |st| match self.bg {
                Some(bg) => st.bg(bg.changed_words),
                None => st.fg(self.fg).add_modifier(Modifier::BOLD),
            },
        )
    }
}

/// Renders a segment: a gutter holding the line number in the new file (blank
/// for removed lines), then syntax-highlighted code, with the changed words of
/// a modified line emphasized. Old and new sides keep separate highlighter
/// state so multi-line constructs stay correct on both.
fn number_segment(seg: &Segment, width: usize, syntax: &SyntaxReference) -> Vec<Line<'static>> {
    let t = theme::current();
    let gutter_style = Style::default().fg(t.dim);
    let added = ChangeStyle {
        fg: t.added,
        bg: t.backgrounds.map(|b| b.added),
    };
    let removed = ChangeStyle {
        fg: t.removed,
        bg: t.backgrounds.map(|b| b.removed),
    };
    let texts: Vec<&str> = seg.lines.iter().map(|l| l.text.as_str()).collect();
    let changes = word_changes(&texts);
    let mut old_hl = HighlightLines::new(syntax, syntax_theme());
    let mut new_hl = HighlightLines::new(syntax, syntax_theme());
    let mut out = Vec::with_capacity(seg.lines.len());
    for (line, words) in seg.lines.iter().zip(&changes) {
        let Prefixed { prefix, code } = line.parts();
        let (prefix_style, body) = match prefix {
            "+" => (added.prefix(), added.code(&mut new_hl, code, words)),
            "-" => (removed.prefix(), removed.code(&mut old_hl, code, words)),
            "\\" => (
                gutter_style,
                vec![Span::styled(code.to_string(), gutter_style)],
            ),
            _ => {
                // Context: advance both sides, show the new side's colors.
                highlight(&mut old_hl, code, None);
                (Style::default(), highlight(&mut new_hl, code, None))
            }
        };
        let number = match line.at {
            Some(LineAt::New(number)) => format!("{number:>width$}"),
            Some(LineAt::Removed { .. }) | None => " ".repeat(width),
        };
        let mut spans = vec![
            Span::styled(format!("{number} │"), gutter_style),
            Span::styled(prefix.to_string(), prefix_style),
        ];
        spans.extend(body);
        out.push(Line::from(spans));
    }
    out
}

/// Gutter width that fits every line number in `blocks`.
fn number_width(blocks: &[Block]) -> usize {
    let max = blocks
        .iter()
        .filter_map(|b| match b {
            Block::Segment(s) => Some(s.first_line + s.lines.len()),
            Block::Gap(_) => None,
        })
        .max()
        .unwrap_or(1);
    max.to_string().len()
}

#[cfg(test)]
fn line_text(line: &Line) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

/// Raw unified diff for one file. Untracked files are diffed against
/// `/dev/null` so their whole content shows as added.
///
/// `--no-color` and `--no-ext-diff` keep the output parseable whatever the
/// user's git config says (`color.ui = always`, `diff.external`).
fn git_diff(file: &ChangedFile) -> String {
    let mut cmd = Command::new("git");
    cmd.args(["diff", "--no-color", "--no-ext-diff"]);
    match file.section() {
        Section::Staged => cmd.args(["--cached", "--"]),
        Section::Unstaged => cmd.arg("--"),
        Section::Untracked => cmd.args(["--no-index", "--", "/dev/null"]),
    };
    cmd.arg(&file.path);
    // `--no-index` exits with 1 when the files differ, so use stdout regardless.
    cmd.output()
        .map_or_default(|o| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// Renders a file's diff with the given new-side lines revealed, and each
/// remark under its line, which is revealed too.
pub fn render(
    file: &ChangedFile,
    revealed: &BTreeSet<usize>,
    remarks: Vec<Remark>,
) -> Vec<DiffRow> {
    let raw = git_diff(file);
    let FileDiff { header, hunks } = parse_diff(&raw);
    let content = new_side_content(file);
    let remarks: Vec<PlacedRemark> = remarks
        .into_iter()
        .map(|remark| PlacedRemark {
            placement: place(remark.anchor(), &hunks, &content),
            remark,
        })
        .collect();

    let mut rows = if hunks.is_empty() {
        // Nothing to expand (binary, mode change, empty): show it as-is.
        raw.lines().map(header_row).collect()
    } else {
        let mut revealed = revealed.clone();
        revealed.extend(remarks.iter().filter_map(|r| match r.placement.at {
            LineAt::New(line) => Some(line),
            LineAt::Removed { .. } => None,
        }));
        let mut rows: Vec<DiffRow> = header.iter().map(|l| header_row(l)).collect();
        rows.extend(code_rows(file, &hunks, &content, &revealed));
        rows
    };
    insert_remarks(&mut rows, remarks);
    rows
}

/// The rows under the diff's header: code, and bars for what is hidden.
fn code_rows(
    file: &ChangedFile,
    hunks: &[Hunk],
    content: &[String],
    revealed: &BTreeSet<usize>,
) -> Vec<DiffRow> {
    let blocks = layout(hunks, content, revealed);
    let width = number_width(&blocks);
    let syntax = syntax_for(&file.path);
    // Gutter: number, " │", then the one-column prefix.
    let indent = width + 3;

    let mut rows = Vec::new();
    for block in blocks {
        match block {
            Block::Segment(seg) => rows.extend(
                number_segment(&seg, width, syntax)
                    .into_iter()
                    .zip(&seg.lines)
                    .map(|(line, source)| match source.anchor(content) {
                        Some(anchor) => DiffRow::Code {
                            line,
                            indent,
                            anchor,
                        },
                        None => DiffRow::Line { line, indent },
                    }),
            ),
            Block::Gap(gap) => rows.extend(gap_rows(gap, content.len())),
        }
    }
    rows
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpandDir {
    /// Reveal lines at the top of the gap (continuing the hunk above downwards).
    Down,
    /// Reveal lines at the bottom of the gap (continuing the hunk below upwards).
    Up,
    All,
}

/// Reveals lines of the gap that hides `hidden`.
pub fn expand(revealed: &mut BTreeSet<usize>, hidden: Range<usize>, dir: ExpandDir) {
    let Range { start, end } = hidden;
    revealed.extend(match dir {
        ExpandDir::Down => start..(start + EXPAND_STEP).min(end),
        ExpandDir::Up => end.saturating_sub(EXPAND_STEP).max(start)..end,
        ExpandDir::All => start..end,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn content(n: usize) -> Vec<String> {
        (1..=n).map(|i| format!("line {i}")).collect()
    }

    // Line 10 changed and line 60 changed in a 100-line file, default context.
    const RAW: &str = "diff --git a/f b/f\n--- a/f\n+++ b/f\n\
@@ -7,7 +7,7 @@ ctx1\n line 7\n line 8\n line 9\n-line 10\n+changed\n line 11\n line 12\n line 13\n\
@@ -57,7 +57,7 @@ ctx2\n line 57\n line 58\n line 59\n-line 60\n+changed\n line 61\n line 62\n line 63\n";

    fn segments(blocks: &[Block]) -> Vec<&Segment> {
        blocks
            .iter()
            .filter_map(|b| match b {
                Block::Segment(s) => Some(s),
                Block::Gap(_) => None,
            })
            .collect()
    }

    /// The diff's line numbers a segment covers, as if none were removed.
    fn span(s: &Segment) -> Range<usize> {
        s.first_line..s.first_line + s.lines.len()
    }

    fn gaps(blocks: &[Block]) -> Vec<Range<usize>> {
        blocks
            .iter()
            .filter_map(|b| match b {
                Block::Gap(gap) => Some(gap.lines.clone()),
                Block::Segment(_) => None,
            })
            .collect()
    }

    #[test]
    fn collapsed_gaps() {
        let hunks = parse_diff(RAW).hunks;
        let blocks = layout(&hunks, &content(100), &BTreeSet::new());
        let segs = segments(&blocks);
        assert_eq!(segs.len(), 2);
        assert_eq!(gaps(&blocks), vec![1..7, 14..57, 64..101]);
        assert_eq!(span(segs[0]), 7..15);
    }

    #[test]
    fn expand_down_extends_segment() {
        let hunks = parse_diff(RAW).hunks;
        let mut rev = BTreeSet::new();
        expand(&mut rev, 14..57, ExpandDir::Down);
        let blocks = layout(&hunks, &content(100), &rev);
        let segs = segments(&blocks);
        assert_eq!(gaps(&blocks), vec![1..7, 34..57, 64..101]);
        assert_eq!(span(segs[0]), 7..35);
        assert_eq!(segs[0].lines.last().unwrap().text, " line 33");
    }

    #[test]
    fn expand_up_and_all_merge() {
        let hunks = parse_diff(RAW).hunks;
        let mut rev = BTreeSet::new();
        expand(&mut rev, 14..57, ExpandDir::Up);
        let blocks = layout(&hunks, &content(100), &rev);
        assert_eq!(gaps(&blocks), vec![1..7, 14..37, 64..101]);
        assert_eq!(span(segments(&blocks)[1]), 37..65);

        expand(&mut rev, 14..37, ExpandDir::All);
        let blocks = layout(&hunks, &content(100), &rev);
        let segs = segments(&blocks);
        assert_eq!(segs.len(), 1);
        assert_eq!(gaps(&blocks), vec![1..7, 64..101]);
        assert_eq!(span(segs[0]), 7..66);
    }

    #[test]
    fn reveal_after_insertions() {
        // Two lines inserted after line 10; revealed lines come from the new side.
        let raw = "@@ -8,6 +8,8 @@\n line 8\n line 9\n line 10\n+new a\n+new b\n line 11\n line 12\n line 13\n";
        let mut c = content(10);
        c.extend(["new a".into(), "new b".into()]);
        c.extend((11..=30).map(|i| format!("line {i}")));
        let hunks = parse_diff(raw).hunks;
        let mut rev = BTreeSet::new();
        expand(&mut rev, 16..33, ExpandDir::Down);
        let blocks = layout(&hunks, &c, &rev);
        let segs = segments(&blocks);
        assert_eq!(span(segs[0]), 8..33);
        assert_eq!(segs[0].lines.last().unwrap().text, " line 30");
    }

    #[test]
    fn plain_view_line_numbers() {
        let raw = "@@ -8,6 +8,7 @@\n line 8\n-line 9\n+nine\n+nine b\n line 10\n";
        let hunks = parse_diff(raw).hunks;
        let blocks = layout(&hunks, &content(20), &BTreeSet::new());
        let width = number_width(&blocks);
        let texts: Vec<String> = number_segment(
            segments(&blocks)[0],
            width,
            syntax_set().find_syntax_plain_text(),
        )
        .iter()
        .map(line_text)
        .collect();
        assert_eq!(
            texts,
            vec![
                " 8 │ line 8",
                "   │-line 9",
                " 9 │+nine",
                "10 │+nine b",
                "11 │ line 10",
            ]
        );
    }

    #[test]
    fn plain_view_highlights_by_file_type() {
        let mut hl = HighlightLines::new(syntax_for("src/main.rs"), syntax_theme());
        let spans = highlight(&mut hl, "let x = \"hi\";", None);
        let colors: BTreeSet<String> = spans.iter().map(|s| format!("{:?}", s.style.fg)).collect();
        assert!(colors.len() > 1, "expected several colors, got {colors:?}");
        assert_eq!(
            spans.iter().map(|s| s.content.as_ref()).collect::<String>(),
            "let x = \"hi\";"
        );
    }

    #[test]
    fn bars_per_gap() {
        let bars = |lines, n| -> Vec<Bar> {
            let context = String::new();
            gap_rows(Gap { lines, context }, n)
                .iter()
                .filter_map(|row| match row {
                    DiffRow::Gap { bar, .. } => Some(*bar),
                    _ => None,
                })
                .collect()
        };
        // Between hunks: two bars when large, one when small.
        assert_eq!(bars(14..57, 100), vec![Bar::Down, Bar::Up]);
        assert_eq!(bars(14..30, 100), vec![Bar::Single]);
        // File edges only expand towards the hunk.
        assert_eq!(bars(1..50, 100), vec![Bar::Up]);
        assert_eq!(bars(64..101, 100), vec![Bar::Down]);
    }

    #[test]
    fn pure_deletion_header() {
        let raw = "@@ -5,1 +4,0 @@\n-gone\n";
        let hunks = parse_diff(raw).hunks;
        assert_eq!(hunks[0].new_lines, 5..5);
        let blocks = layout(&hunks, &content(9), &BTreeSet::new());
        assert_eq!(span(segments(&blocks)[0]), 5..6);
        assert_eq!(gaps(&blocks), vec![1..5, 5..10]);
    }

    #[test]
    fn highlights_more_languages() {
        for path in ["Cargo.toml", "app.ts", "Dockerfile"] {
            assert_ne!(syntax_for(path).name, "Plain Text", "{path}");
        }
    }

    #[test]
    fn tokens_split_words_and_punctuation() {
        assert_eq!(
            tokens("foo(bar_1, x)  y"),
            vec!["foo", "(", "bar_1", ",", " ", "x", ")", "  ", "y"]
        );
    }

    #[test]
    fn changed_words_marks_only_the_difference() {
        let changed = changed_words("let x = foo(bar);", "let x = foo(baz);").unwrap();
        assert_eq!(changed.old, vec![12..15]);
        assert_eq!(changed.new, vec![12..15]);
        // Adjacent changed tokens merge into one range.
        let changed = changed_words("a b c d", "a b x y d").unwrap();
        assert_eq!(changed.new, vec![4..7]);
        // Nothing in common: no emphasis.
        assert!(changed_words("fn main() {", "    let total = 0;").is_none());
    }

    #[test]
    fn word_changes_pair_removed_and_added_runs() {
        let lines = [
            " ctx",
            "-one two",
            "-three four",
            "+one 2",
            "+three 4",
            "+extra",
        ];
        let changes = word_changes(&lines);
        assert_eq!(changes[1], vec![4..7]);
        assert_eq!(changes[3], vec![4..5]);
        assert_eq!(changes[2], vec![6..10]);
        assert_eq!(changes[4], vec![6..7]);
        assert!(changes[0].is_empty() && changes[5].is_empty());
    }

    #[test]
    fn emphasize_splits_spans() {
        let spans = vec![Span::raw("let "), Span::raw("x = 1;")];
        let out = emphasize(spans, &[2..4, 4..6], |s| s.add_modifier(Modifier::BOLD));
        let parts: Vec<(&str, bool)> = out
            .iter()
            .map(|s| {
                (
                    s.content.as_ref(),
                    s.style.add_modifier.contains(Modifier::BOLD),
                )
            })
            .collect();
        assert_eq!(
            parts,
            vec![("le", false), ("t ", true), ("x ", true), ("= 1;", false)]
        );
    }

    /// The anchor of the diff's line with this text, prefix included.
    fn anchor_of(hunks: &[Hunk], text: &str) -> Anchor {
        let mut lines = hunks.iter().flat_map(|h| &h.lines);
        lines
            .find(|l| l.text == text)
            .unwrap()
            .anchor(&content(100))
            .unwrap()
    }

    #[test]
    fn lines_know_where_they_are() {
        let hunks = parse_diff(RAW).hunks;
        let removed = LineAt::Removed { old: 60, above: 60 };
        assert_eq!(anchor_of(&hunks, "-line 60").at, removed);
        assert_eq!(anchor_of(&hunks, "+changed").at, LineAt::New(10));
        assert_eq!(anchor_of(&hunks, " line 61").at, LineAt::New(61));
        let raw = "@@ -1 +1 @@\n-a\n\\ No newline at end of file\n+b\n";
        assert_eq!(parse_diff(raw).hunks[0].lines[1].anchor(&content(1)), None);
    }

    #[test]
    fn anchor_follows_its_line() {
        let anchor = Anchor {
            at: LineAt::New(10),
            text: "line 10".into(),
            landmark: None,
        };
        // Two lines added above, and a copy of the line further away.
        let mut c = vec!["new".to_string(), "new".to_string()];
        c.extend(content(30));
        c.push("line 10".into());
        let same = |line| Placement {
            at: LineAt::New(line),
            fit: Fit::Same,
        };
        assert_eq!(place(&anchor, &[], &c), same(12));

        // Edited: stays at its number, which the file may no longer have.
        let changed = |line| Placement {
            at: LineAt::New(line),
            fit: Fit::Changed,
        };
        c[11] = "edited".into();
        c.pop();
        assert_eq!(place(&anchor, &[], &c), changed(10));
        assert_eq!(place(&anchor, &[], &content(4)), changed(4));
        assert_eq!(place(&anchor, &[], &[]), changed(1));
    }

    #[test]
    fn edited_line_is_found_by_its_landmark() {
        let mut c = content(20);
        // Neither a brace nor a blank line can tell where the code went.
        c[7] = "}".into();
        c[8] = String::new();
        let line = DiffLine {
            text: "+line 10".into(),
            at: Some(LineAt::New(10)),
        };
        let anchor = line.anchor(&c).unwrap();
        let landmark = anchor.landmark.as_ref().unwrap();
        assert_eq!((landmark.line, landmark.text.as_str()), (7, "line 7"));

        // The line is edited, and three are added above.
        c[9] = "edited".into();
        c.splice(0..0, ["a", "b", "c"].map(String::from));
        let placement = place(&anchor, &[], &c);
        assert_eq!(placement.at, LineAt::New(13));
        assert_eq!(placement.fit, Fit::Changed);
        assert_eq!(Landmark::above(1, &c), None);
    }

    #[test]
    fn removed_anchor_only_matches_removed_lines() {
        let hunks = parse_diff(RAW).hunks;
        let anchor = anchor_of(&hunks, "-line 60");
        // The same code elsewhere in the new file is not the removed line.
        let mut c = content(100);
        c[79] = "line 60".into();
        assert_eq!(place(&anchor, &hunks, &c).at, anchor.at);
        assert_eq!(place(&anchor, &hunks[..1], &c).fit, Fit::Changed);
    }
}
