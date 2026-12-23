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

use std::collections::BTreeSet;
use std::ops::Range;
use std::process::Command;
use std::sync::OnceLock;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, Theme, ThemeSet};
use syntect::parsing::{SyntaxReference, SyntaxSet};

use crate::theme;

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

#[derive(Debug, Clone)]
pub enum DiffRow {
    /// A rendered line. When wrapped, its continuation rows are indented by
    /// `indent` columns: past the line number gutter and `+`/`-` prefix.
    Line { line: Line<'static>, indent: usize },
    /// A collapsed run of unchanged lines, `[lo, hi)` in new-side line numbers (1-based).
    Gap {
        lo: usize,
        hi: usize,
        context: String,
        bar: Bar,
    },
}

impl DiffRow {
    pub fn gap(&self) -> Option<(usize, usize)> {
        match self {
            DiffRow::Gap { lo, hi, .. } => Some((*lo, *hi)),
            DiffRow::Line { .. } => None,
        }
    }

    pub fn bar(&self) -> Option<Bar> {
        match self {
            DiffRow::Gap { bar, .. } => Some(*bar),
            DiffRow::Line { .. } => None,
        }
    }
}

/// Bars for one hidden run `[lo, hi)` in a file of `n` lines.
fn gap_rows(lo: usize, hi: usize, context: String, n: usize) -> Vec<DiffRow> {
    let at_top = lo == 1;
    let at_bottom = hi == n + 1;
    let row = |bar: Bar, context: String| DiffRow::Gap {
        lo,
        hi,
        context,
        bar,
    };
    if hi - lo <= EXPAND_STEP || (at_top && at_bottom) {
        return vec![row(Bar::Single, context)];
    }
    let mut rows = Vec::new();
    if !at_top {
        // Sits under the hunk above; the context belongs to the hunk below.
        rows.push(row(Bar::Down, String::new()));
    }
    if !at_bottom {
        rows.push(row(Bar::Up, context));
    }
    rows
}

#[derive(Debug, Clone)]
struct Hunk {
    /// Half-open 1-based range of new-side lines.
    new_s: usize,
    new_e: usize,
    /// Function context git prints after the second `@@`.
    context: String,
    /// Body lines, including their ` `/`+`/`-`/`\` prefix.
    lines: Vec<String>,
}

fn parse_range(s: &str) -> Option<(usize, usize)> {
    // "-12,5" / "+12" / "+0,0"
    let s = &s[1..];
    let (start, len) = match s.split_once(',') {
        Some((a, b)) => (a.parse().ok()?, b.parse().ok()?),
        None => (s.parse().ok()?, 1),
    };
    // With len 0, git's start is the line *before* the (empty) range.
    let s = if len == 0 { start + 1 } else { start };
    Some((s, s + len))
}

fn parse_hunk_header(line: &str) -> Option<Hunk> {
    let rest = line.strip_prefix("@@ ")?;
    let (ranges, context) = rest.split_once(" @@")?;
    let mut parts = ranges.split_whitespace();
    parse_range(parts.next()?)?;
    let (new_s, new_e) = parse_range(parts.next()?)?;
    Some(Hunk {
        new_s,
        new_e,
        context: context.trim().to_string(),
        lines: Vec::new(),
    })
}

/// Splits a raw diff into its file header lines and hunks.
fn parse_diff(raw: &str) -> (Vec<String>, Vec<Hunk>) {
    let mut header = Vec::new();
    let mut hunks: Vec<Hunk> = Vec::new();
    for line in raw.lines() {
        if line.starts_with("@@ ")
            && let Some(h) = parse_hunk_header(line)
        {
            hunks.push(h);
        } else if let Some(h) = hunks.last_mut() {
            h.lines.push(line.to_string());
        } else {
            header.push(line.to_string());
        }
    }
    (header, hunks)
}

fn new_side_content(path: &str, staged: bool) -> Vec<String> {
    let text = if staged {
        Command::new("git")
            .args(["show", &format!(":{path}")])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    } else {
        std::fs::read(path)
            .ok()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    };
    text.map_or_default(|t| t.lines().map(str::to_string).collect())
}

enum Item<'a> {
    Hidden {
        lo: usize,
        hi: usize,
        context: String,
    },
    Ctx {
        new: usize,
        text: &'a str,
    },
    Hunk(&'a Hunk),
}

/// A contiguous run of displayed diff lines.
struct Segment {
    /// Lines with their ` `/`+`/`-`/`\` prefix.
    lines: Vec<String>,
    /// First new-side line number covered by this segment.
    new_s: usize,
}

fn build_segment(items: &[Item]) -> Segment {
    let new_s = match items[0] {
        Item::Ctx { new, .. } => new,
        Item::Hunk(h) => h.new_s,
        Item::Hidden { .. } => unreachable!(),
    };
    let mut lines = Vec::new();
    for item in items {
        match item {
            Item::Ctx { text, .. } => lines.push(format!(" {text}")),
            Item::Hunk(h) => lines.extend(h.lines.iter().cloned()),
            Item::Hidden { .. } => unreachable!(),
        }
    }
    Segment { lines, new_s }
}

/// Element of the final layout: either a segment or a gap.
enum Block {
    Segment(Segment),
    Gap {
        lo: usize,
        hi: usize,
        context: String,
    },
}

fn layout<'a>(hunks: &'a [Hunk], content: &'a [String], revealed: &BTreeSet<usize>) -> Vec<Block> {
    let n = content.len();
    let mut items: Vec<Item<'a>> = Vec::new();

    let push_gap = |items: &mut Vec<Item<'a>>, lo: usize, hi: usize, context: &str| {
        let hi = hi.min(n + 1);
        let mut run_start: Option<usize> = None;
        for line in lo..hi {
            if revealed.contains(&line) {
                if let Some(rs) = run_start.take() {
                    items.push(Item::Hidden {
                        lo: rs,
                        hi: line,
                        context: context.to_string(),
                    });
                }
                items.push(Item::Ctx {
                    new: line,
                    text: content[line - 1].as_str(),
                });
            } else if run_start.is_none() {
                run_start = Some(line);
            }
        }
        if let Some(rs) = run_start
            && rs < hi
        {
            items.push(Item::Hidden {
                lo: rs,
                hi,
                context: context.to_string(),
            });
        }
    };

    let mut prev: Option<&Hunk> = None;
    for h in hunks {
        let lo = prev.map_or(1, |p| p.new_e);
        push_gap(&mut items, lo, h.new_s, &h.context);
        items.push(Item::Hunk(h));
        prev = Some(h);
    }
    if let Some(p) = prev {
        push_gap(&mut items, p.new_e, n + 1, "");
    }

    let mut blocks = Vec::new();
    let mut run: Vec<Item> = Vec::new();
    for item in items {
        if let Item::Hidden { lo, hi, context } = item {
            if !run.is_empty() {
                blocks.push(Block::Segment(build_segment(&run)));
                run.clear();
            }
            blocks.push(Block::Gap { lo, hi, context });
        } else {
            run.push(item);
        }
    }
    if !run.is_empty() {
        blocks.push(Block::Segment(build_segment(&run)));
    }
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
            .unwrap_or_else(|| themes.into_values().next().unwrap_or_default())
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

/// Splits a line into words, runs of whitespace and single punctuation
/// characters, so `foo(bar)` -> `foo(baz)` marks only `baz`.
fn tokens(s: &str) -> Vec<&str> {
    let class = |c: char| {
        if c.is_alphanumeric() || c == '_' {
            0
        } else if c.is_whitespace() {
            1
        } else {
            2
        }
    };
    let mut out = Vec::new();
    let mut start = 0;
    let mut prev = None;
    for (i, c) in s.char_indices() {
        let k = class(c);
        if i > start && (k == 2 || prev != Some(k)) {
            out.push(&s[start..i]);
            start = i;
        }
        prev = Some(k);
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

type Ranges = Vec<Range<usize>>;

/// Byte ranges of what differs between a removed line and the added line it
/// was replaced by, on the old and the new side. `None` when the lines are too
/// different to compare.
fn changed_words(old: &str, new: &str) -> Option<(Ranges, Ranges)> {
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
    let (mut old_ranges, mut new_ranges) = (Vec::new(), Vec::new());
    for op in &ops {
        if op.tag() == similar::DiffTag::Equal {
            continue;
        }
        let (o, n) = (op.old_range(), op.new_range());
        push(&mut old_ranges, oa[o.start]..oa[o.end]);
        push(&mut new_ranges, ob[n.start]..ob[n.end]);
    }
    Some((old_ranges, new_ranges))
}

/// Changed-word ranges for each line of a segment (by index, prefix
/// excluded). Each run of removed lines directly followed by added lines is
/// paired up line by line; unpaired lines get none.
fn word_changes(lines: &[String]) -> Vec<Ranges> {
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
            if let Some((o, n)) = changed_words(&lines[old][1..], &lines[new][1..]) {
                out[old] = o;
                out[new] = n;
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

/// Renders a segment: a gutter holding the line number in the new file (blank
/// for removed lines), then syntax-highlighted code, with the changed words of
/// a modified line emphasized. Old and new sides keep separate highlighter
/// state so multi-line constructs stay correct on both.
fn number_segment(seg: &Segment, width: usize, syntax: &SyntaxReference) -> Vec<Line<'static>> {
    let t = theme::current();
    let gutter_style = Style::default().fg(t.dim);
    let line_style = |fg: Color, bg: Option<Color>| {
        let st = Style::default().fg(fg);
        bg.map_or(st, |bg| st.bg(bg))
    };
    // Themes without emphasis backgrounds make changed words bold instead.
    let emph = |fg: Color, bg: Option<Color>| {
        move |st: Style| match bg {
            Some(bg) => st.bg(bg),
            None => st.fg(fg).add_modifier(Modifier::BOLD),
        }
    };
    let changes = word_changes(&seg.lines);
    let mut old_hl = HighlightLines::new(syntax, syntax_theme());
    let mut new_hl = HighlightLines::new(syntax, syntax_theme());
    let mut new = seg.new_s;
    seg.lines
        .iter()
        .zip(&changes)
        .map(|(l, changed)| {
            let (prefix, code) = l.split_at(l.chars().next().map_or(0, char::len_utf8));
            let (number, prefix_style, body) = match prefix {
                "+" => (
                    Some(new),
                    line_style(t.added, t.add_bg),
                    emphasize(
                        highlight(&mut new_hl, code, t.add_bg),
                        changed,
                        emph(t.added, t.add_emph_bg),
                    ),
                ),
                "-" => (
                    None,
                    line_style(t.removed, t.del_bg),
                    emphasize(
                        highlight(&mut old_hl, code, t.del_bg),
                        changed,
                        emph(t.removed, t.del_emph_bg),
                    ),
                ),
                "\\" => (
                    None,
                    gutter_style,
                    vec![Span::styled(code.to_string(), gutter_style)],
                ),
                _ => {
                    // Context: advance both sides, show the new side's colors.
                    highlight(&mut old_hl, code, None);
                    (
                        Some(new),
                        Style::default(),
                        highlight(&mut new_hl, code, None),
                    )
                }
            };
            let number = match number {
                Some(n) => {
                    new += 1;
                    format!("{n:>width$}")
                }
                None => " ".repeat(width),
            };
            let mut spans = vec![
                Span::styled(format!("{number} │"), gutter_style),
                Span::styled(prefix.to_string(), prefix_style),
            ];
            spans.extend(body);
            Line::from(spans)
        })
        .collect()
}

/// Gutter width that fits every line number in `blocks`.
fn number_width(blocks: &[Block]) -> usize {
    let max = blocks
        .iter()
        .filter_map(|b| match b {
            Block::Segment(s) => Some(s.new_s + s.lines.len()),
            Block::Gap { .. } => None,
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
fn git_diff(path: &str, staged: bool, untracked: bool) -> String {
    let mut cmd = Command::new("git");
    cmd.args(["diff", "--no-color", "--no-ext-diff"]);
    if untracked {
        cmd.args(["--no-index", "--", "/dev/null", path]);
    } else {
        if staged {
            cmd.arg("--cached");
        }
        cmd.args(["--", path]);
    }
    // `--no-index` exits with 1 when the files differ, so use stdout regardless.
    cmd.output()
        .map_or_default(|o| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// Renders a file's diff with the given new-side lines revealed.
pub fn render(
    path: &str,
    staged: bool,
    untracked: bool,
    revealed: &BTreeSet<usize>,
) -> Vec<DiffRow> {
    let raw = git_diff(path, staged, untracked);
    let (header, hunks) = parse_diff(&raw);

    // Nothing to expand (binary, mode change, empty): show it as-is.
    if hunks.is_empty() {
        return raw.lines().map(header_row).collect();
    }

    let content = new_side_content(path, staged);
    let blocks = layout(&hunks, &content, revealed);
    let width = number_width(&blocks);
    let syntax = syntax_for(path);

    let mut rows: Vec<DiffRow> = header.iter().map(|l| header_row(l)).collect();
    // Gutter: number, " │", then the one-column prefix.
    let indent = width + 3;
    for block in blocks {
        match block {
            Block::Segment(seg) => rows.extend(
                number_segment(&seg, width, syntax)
                    .into_iter()
                    .map(|line| DiffRow::Line { line, indent }),
            ),
            Block::Gap { lo, hi, context } => rows.extend(gap_rows(lo, hi, context, content.len())),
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

pub fn expand(revealed: &mut BTreeSet<usize>, lo: usize, hi: usize, dir: ExpandDir) {
    let range = match dir {
        ExpandDir::Down => lo..(lo + EXPAND_STEP).min(hi),
        ExpandDir::Up => hi.saturating_sub(EXPAND_STEP).max(lo)..hi,
        ExpandDir::All => lo..hi,
    };
    revealed.extend(range);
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
                Block::Gap { .. } => None,
            })
            .collect()
    }

    /// First new-side line and number of lines.
    fn span(s: &Segment) -> (usize, usize) {
        (s.new_s, s.lines.len())
    }

    fn gaps(blocks: &[Block]) -> Vec<(usize, usize)> {
        blocks
            .iter()
            .filter_map(|b| match b {
                Block::Gap { lo, hi, .. } => Some((*lo, *hi)),
                Block::Segment(_) => None,
            })
            .collect()
    }

    #[test]
    fn collapsed_gaps() {
        let (_, hunks) = parse_diff(RAW);
        let blocks = layout(&hunks, &content(100), &BTreeSet::new());
        let segs = segments(&blocks);
        assert_eq!(segs.len(), 2);
        assert_eq!(gaps(&blocks), vec![(1, 7), (14, 57), (64, 101)]);
        assert_eq!(span(segs[0]), (7, 8));
    }

    #[test]
    fn expand_down_extends_segment() {
        let (_, hunks) = parse_diff(RAW);
        let mut rev = BTreeSet::new();
        expand(&mut rev, 14, 57, ExpandDir::Down);
        let blocks = layout(&hunks, &content(100), &rev);
        let segs = segments(&blocks);
        assert_eq!(gaps(&blocks), vec![(1, 7), (34, 57), (64, 101)]);
        assert_eq!(span(segs[0]), (7, 28));
        assert_eq!(segs[0].lines.last().unwrap(), " line 33");
    }

    #[test]
    fn expand_up_and_all_merge() {
        let (_, hunks) = parse_diff(RAW);
        let mut rev = BTreeSet::new();
        expand(&mut rev, 14, 57, ExpandDir::Up);
        let blocks = layout(&hunks, &content(100), &rev);
        assert_eq!(gaps(&blocks), vec![(1, 7), (14, 37), (64, 101)]);
        assert_eq!(span(segments(&blocks)[1]), (37, 28));

        expand(&mut rev, 14, 37, ExpandDir::All);
        let blocks = layout(&hunks, &content(100), &rev);
        let segs = segments(&blocks);
        assert_eq!(segs.len(), 1);
        assert_eq!(gaps(&blocks), vec![(1, 7), (64, 101)]);
        assert_eq!(span(segs[0]), (7, 59));
    }

    #[test]
    fn reveal_after_insertions() {
        // Two lines inserted after line 10; revealed lines come from the new side.
        let raw = "@@ -8,6 +8,8 @@\n line 8\n line 9\n line 10\n+new a\n+new b\n line 11\n line 12\n line 13\n";
        let mut c = content(10);
        c.extend(["new a".into(), "new b".into()]);
        c.extend((11..=30).map(|i| format!("line {i}")));
        let (_, hunks) = parse_diff(raw);
        let mut rev = BTreeSet::new();
        expand(&mut rev, 16, 33, ExpandDir::Down);
        let blocks = layout(&hunks, &c, &rev);
        let segs = segments(&blocks);
        assert_eq!(span(segs[0]), (8, 25));
        assert_eq!(segs[0].lines.last().unwrap(), " line 30");
    }

    #[test]
    fn plain_view_line_numbers() {
        let raw = "@@ -8,6 +8,7 @@\n line 8\n-line 9\n+nine\n+nine b\n line 10\n";
        let (_, hunks) = parse_diff(raw);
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
        let bars = |lo, hi, n| -> Vec<Bar> {
            gap_rows(lo, hi, String::new(), n)
                .iter()
                .filter_map(DiffRow::bar)
                .collect()
        };
        // Between hunks: two bars when large, one when small.
        assert_eq!(bars(14, 57, 100), vec![Bar::Down, Bar::Up]);
        assert_eq!(bars(14, 30, 100), vec![Bar::Single]);
        // File edges only expand towards the hunk.
        assert_eq!(bars(1, 50, 100), vec![Bar::Up]);
        assert_eq!(bars(64, 101, 100), vec![Bar::Down]);
    }

    #[test]
    fn pure_deletion_header() {
        let raw = "@@ -5,1 +4,0 @@\n-gone\n";
        let (_, hunks) = parse_diff(raw);
        assert_eq!((hunks[0].new_s, hunks[0].new_e), (5, 5));
        let blocks = layout(&hunks, &content(9), &BTreeSet::new());
        assert_eq!(span(segments(&blocks)[0]), (5, 1));
        assert_eq!(gaps(&blocks), vec![(1, 5), (5, 10)]);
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
        let (old, new) = changed_words("let x = foo(bar);", "let x = foo(baz);").unwrap();
        assert_eq!(old, vec![12..15]);
        assert_eq!(new, vec![12..15]);
        // Adjacent changed tokens merge into one range.
        let (_, new) = changed_words("a b c d", "a b x y d").unwrap();
        assert_eq!(new, vec![4..7]);
        // Nothing in common: no emphasis.
        assert!(changed_words("fn main() {", "    let total = 0;").is_none());
    }

    #[test]
    fn word_changes_pair_removed_and_added_runs() {
        let lines: Vec<String> = [
            " ctx",
            "-one two",
            "-three four",
            "+one 2",
            "+three 4",
            "+extra",
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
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
}
