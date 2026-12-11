//! Diff model with expandable context.
//!
//! The raw `git diff` output is parsed into hunks. The unchanged regions between
//! hunks ("gaps") are filled from the new side of the diff (working tree for
//! unstaged changes, index for staged ones). The user can reveal lines in a gap;
//! revealed lines are tracked by their new-side line number so they survive a
//! refresh on a best-effort basis.
//!
//! Rendering rebuilds a valid unified diff from the hunks plus revealed context,
//! with correct `@@` headers, so it can still be piped through `delta`.

use std::collections::BTreeSet;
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

/// Sentinel placed in synthetic hunk headers so the matching line can be found
/// in delta's output and replaced by a gap row (or dropped).
const SENTINEL: &str = "DRIFT-SEG-7f3a-";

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
    Line(Line<'static>),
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
            DiffRow::Line(_) => None,
        }
    }

    pub fn bar(&self) -> Option<Bar> {
        match self {
            DiffRow::Gap { bar, .. } => Some(*bar),
            DiffRow::Line(_) => None,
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
    /// Half-open 1-based ranges.
    old_s: usize,
    old_e: usize,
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
    let (old_s, old_e) = parse_range(parts.next()?)?;
    let (new_s, new_e) = parse_range(parts.next()?)?;
    Some(Hunk {
        old_s,
        old_e,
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
    text.map(|t| t.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

enum Item<'a> {
    Hidden {
        lo: usize,
        hi: usize,
        context: String,
    },
    Ctx {
        old: usize,
        new: usize,
        text: &'a str,
    },
    Hunk(&'a Hunk),
}

/// A contiguous run of displayed diff lines, rendered as one synthetic hunk.
struct Segment {
    header: String,
    lines: Vec<String>,
    /// First new-side line number covered by this segment.
    new_s: usize,
}

fn fmt_range(start: usize, len: usize) -> String {
    if len == 0 {
        format!("{},0", start.saturating_sub(1))
    } else {
        format!("{start},{len}")
    }
}

fn build_segment(items: &[Item], id: usize) -> Segment {
    let (old_s, new_s) = match items[0] {
        Item::Ctx { old, new, .. } => (old, new),
        Item::Hunk(h) => (h.old_s, h.new_s),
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
    let (mut old_len, mut new_len) = (0, 0);
    for l in &lines {
        match l.as_bytes().first() {
            Some(b'+') => new_len += 1,
            Some(b'-') => old_len += 1,
            Some(b'\\') => {}
            _ => {
                old_len += 1;
                new_len += 1;
            }
        }
    }
    Segment {
        header: format!(
            "@@ -{} +{} @@ {SENTINEL}{id}",
            fmt_range(old_s, old_len),
            fmt_range(new_s, new_len)
        ),
        lines,
        new_s,
    }
}

/// Element of the final layout: either a segment (by index) or a gap.
enum Block {
    Segment(usize),
    Gap {
        lo: usize,
        hi: usize,
        context: String,
    },
}

fn layout<'a>(
    hunks: &'a [Hunk],
    content: &'a [String],
    revealed: &BTreeSet<usize>,
) -> (Vec<Segment>, Vec<Block>) {
    let n = content.len();
    let mut items: Vec<Item<'a>> = Vec::new();

    let push_gap =
        |items: &mut Vec<Item<'a>>, lo: usize, hi: usize, offset: isize, context: &str| {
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
                        old: (line as isize + offset) as usize,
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
        let (lo, offset) = match prev {
            Some(p) => (p.new_e, p.old_e as isize - p.new_e as isize),
            None => (1, h.old_s as isize - h.new_s as isize),
        };
        push_gap(&mut items, lo, h.new_s, offset, &h.context);
        items.push(Item::Hunk(h));
        prev = Some(h);
    }
    if let Some(p) = prev {
        push_gap(
            &mut items,
            p.new_e,
            n + 1,
            p.old_e as isize - p.new_e as isize,
            "",
        );
    }

    let mut segments = Vec::new();
    let mut blocks = Vec::new();
    let mut run: Vec<Item> = Vec::new();
    for item in items {
        if let Item::Hidden { lo, hi, context } = item {
            if !run.is_empty() {
                segments.push(build_segment(&run, segments.len()));
                blocks.push(Block::Segment(segments.len() - 1));
                run.clear();
            }
            blocks.push(Block::Gap { lo, hi, context });
        } else {
            run.push(item);
        }
    }
    if !run.is_empty() {
        segments.push(build_segment(&run, segments.len()));
        blocks.push(Block::Segment(segments.len() - 1));
    }
    (segments, blocks)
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

fn syntax_set() -> &'static SyntaxSet {
    static SET: OnceLock<SyntaxSet> = OnceLock::new();
    SET.get_or_init(SyntaxSet::load_defaults_newlines)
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

/// Renders a segment for the plain (non-delta) view: a gutter holding the line
/// number in the new file (blank for removed lines), then syntax-highlighted
/// code. Like delta, old and new sides keep separate highlighter state so
/// multi-line constructs stay correct on both.
fn number_segment(seg: &Segment, width: usize, syntax: &SyntaxReference) -> Vec<Line<'static>> {
    let t = theme::current();
    let gutter_style = Style::default().fg(t.dim);
    let line_style = |fg: Color, bg: Option<Color>| {
        let st = Style::default().fg(fg);
        bg.map_or(st, |bg| st.bg(bg))
    };
    let mut old_hl = HighlightLines::new(syntax, syntax_theme());
    let mut new_hl = HighlightLines::new(syntax, syntax_theme());
    let mut new = seg.new_s;
    seg.lines
        .iter()
        .map(|l| {
            let (prefix, code) = l.split_at(l.chars().next().map_or(0, char::len_utf8));
            let (number, prefix_style, body) = match prefix {
                "+" => (
                    Some(new),
                    line_style(t.added, t.add_bg),
                    highlight(&mut new_hl, code, t.add_bg),
                ),
                "-" => (
                    None,
                    line_style(t.removed, t.del_bg),
                    highlight(&mut old_hl, code, t.del_bg),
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

/// Gutter width that fits every line number in `segments`.
fn number_width(segments: &[Segment]) -> usize {
    let max = segments
        .iter()
        .map(|s| s.new_s + s.lines.len())
        .max()
        .unwrap_or(1);
    max.to_string().len()
}

fn run_delta(input: &str, number_width: usize) -> Option<Vec<Line<'static>>> {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new("delta")
        .args([
            "--hunk-header-style",
            "raw",
            "--hunk-header-decoration-style",
            "none",
        ])
        .args(theme::current().delta_args(number_width))
        .env("COLORTERM", "truecolor")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }
    let out = child.wait_with_output().ok()?;
    ansi_to_tui::IntoText::into_text(&out.stdout)
        .ok()
        .map(|t| t.lines)
}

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
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

/// Renders a file's diff with the given new-side lines revealed.
pub fn render(
    path: &str,
    staged: bool,
    untracked: bool,
    use_delta: bool,
    revealed: &BTreeSet<usize>,
) -> Vec<DiffRow> {
    let raw = git_diff(path, staged, untracked);
    let (header, hunks) = parse_diff(&raw);

    // Nothing to expand (binary, mode change, empty): show it as-is.
    if hunks.is_empty() {
        let lines = if use_delta && !raw.is_empty() {
            run_delta(&raw, 4).unwrap_or_else(|| raw.lines().map(colorize).collect())
        } else {
            raw.lines().map(colorize).collect()
        };
        return lines.into_iter().map(DiffRow::Line).collect();
    }

    let content = new_side_content(path, staged);
    let (segments, blocks) = layout(&hunks, &content, revealed);

    // Styled lines per segment, keyed by segment index.
    let mut seg_lines: Vec<Vec<Line<'static>>> = vec![Vec::new(); segments.len()];
    let mut preamble: Vec<Line<'static>> = Vec::new();

    let mut patch = header.join("\n");
    for s in &segments {
        patch.push('\n');
        patch.push_str(&s.header);
        for l in &s.lines {
            patch.push('\n');
            patch.push_str(l);
        }
    }
    patch.push('\n');

    let width = number_width(&segments);
    let delta_out = if use_delta {
        run_delta(&patch, width)
    } else {
        None
    };
    match delta_out {
        Some(lines) => {
            let mut current: Option<usize> = None;
            for line in lines {
                let text = line_text(&line);
                if text.starts_with("@@")
                    && let Some(pos) = text.find(SENTINEL)
                    && let Ok(id) = text[pos + SENTINEL.len()..].trim().parse::<usize>()
                    && id < segments.len()
                {
                    current = Some(id);
                    continue;
                }
                match current {
                    Some(id) => seg_lines[id].push(line),
                    None => preamble.push(line),
                }
            }
        }
        None => {
            preamble = header.iter().map(|l| colorize(l)).collect();
            for (i, s) in segments.iter().enumerate() {
                seg_lines[i] = number_segment(s, width, syntax_for(path));
            }
        }
    }

    let mut rows: Vec<DiffRow> = preamble.into_iter().map(DiffRow::Line).collect();
    for block in blocks {
        match block {
            Block::Segment(i) => rows.extend(
                std::mem::take(&mut seg_lines[i])
                    .into_iter()
                    .map(DiffRow::Line),
            ),
            Block::Gap { lo, hi, context } => rows.extend(gap_rows(lo, hi, context, content.len())),
        }
    }
    rows
}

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

    fn gaps(blocks: &[Block]) -> Vec<(usize, usize)> {
        blocks
            .iter()
            .filter_map(|b| match b {
                Block::Gap { lo, hi, .. } => Some((*lo, *hi)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn collapsed_gaps() {
        let (_, hunks) = parse_diff(RAW);
        let (segs, blocks) = layout(&hunks, &content(100), &BTreeSet::new());
        assert_eq!(segs.len(), 2);
        assert_eq!(gaps(&blocks), vec![(1, 7), (14, 57), (64, 101)]);
        assert_eq!(segs[0].header, format!("@@ -7,7 +7,7 @@ {SENTINEL}0"));
    }

    #[test]
    fn expand_down_extends_segment() {
        let (_, hunks) = parse_diff(RAW);
        let mut rev = BTreeSet::new();
        expand(&mut rev, 14, 57, ExpandDir::Down);
        let (segs, blocks) = layout(&hunks, &content(100), &rev);
        assert_eq!(gaps(&blocks), vec![(1, 7), (34, 57), (64, 101)]);
        assert_eq!(segs[0].header, format!("@@ -7,27 +7,27 @@ {SENTINEL}0"));
        assert_eq!(segs[0].lines.last().unwrap(), " line 33");
    }

    #[test]
    fn expand_up_and_all_merge() {
        let (_, hunks) = parse_diff(RAW);
        let mut rev = BTreeSet::new();
        expand(&mut rev, 14, 57, ExpandDir::Up);
        let (segs, blocks) = layout(&hunks, &content(100), &rev);
        assert_eq!(gaps(&blocks), vec![(1, 7), (14, 37), (64, 101)]);
        assert_eq!(segs[1].header, format!("@@ -37,27 +37,27 @@ {SENTINEL}1"));

        expand(&mut rev, 14, 37, ExpandDir::All);
        let (segs, blocks) = layout(&hunks, &content(100), &rev);
        assert_eq!(segs.len(), 1);
        assert_eq!(gaps(&blocks), vec![(1, 7), (64, 101)]);
        assert_eq!(segs[0].header, format!("@@ -7,57 +7,57 @@ {SENTINEL}0"));
    }

    #[test]
    fn offsets_with_insertions() {
        // Two lines inserted after line 10; a gap after that has an old/new offset of -2.
        let raw = "@@ -8,6 +8,8 @@\n line 8\n line 9\n line 10\n+new a\n+new b\n line 11\n line 12\n line 13\n";
        let mut c = content(10);
        c.extend(["new a".into(), "new b".into()]);
        c.extend((11..=30).map(|i| format!("line {i}")));
        let (_, hunks) = parse_diff(raw);
        let mut rev = BTreeSet::new();
        expand(&mut rev, 16, 33, ExpandDir::Down);
        let (segs, _) = layout(&hunks, &c, &rev);
        assert_eq!(segs[0].header, format!("@@ -8,23 +8,25 @@ {SENTINEL}0"));
        assert_eq!(segs[0].lines.last().unwrap(), " line 30");
    }

    #[test]
    fn plain_view_line_numbers() {
        let raw = "@@ -8,6 +8,7 @@\n line 8\n-line 9\n+nine\n+nine b\n line 10\n";
        let (_, hunks) = parse_diff(raw);
        let (segs, _) = layout(&hunks, &content(20), &BTreeSet::new());
        let width = number_width(&segs);
        let texts: Vec<String> =
            number_segment(&segs[0], width, syntax_set().find_syntax_plain_text())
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
                .filter_map(|r| r.bar())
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
        let (segs, blocks) = layout(&hunks, &content(9), &BTreeSet::new());
        assert_eq!(segs[0].header, format!("@@ -5,1 +4,0 @@ {SENTINEL}0"));
        assert_eq!(gaps(&blocks), vec![(1, 5), (5, 10)]);
    }
}
