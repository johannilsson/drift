//! Soft-wrapping of styled lines to the screen width.
//!
//! Continuation rows start with an indent copied from the line's first
//! columns, blanked except for `│`, so wrapped code stays clear of the
//! line-number gutter and keeps its background.

use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

/// Columns `c` takes on screen. Control characters take none: ratatui drops
/// them when drawing.
fn char_width(c: char) -> usize {
    if c.is_control() {
        0
    } else {
        c.width().unwrap_or(0)
    }
}

fn line_width(line: &Line) -> usize {
    line.spans
        .iter()
        .flat_map(|s| s.content.chars())
        .map(char_width)
        .sum()
}

/// The first `indent` columns of `line`, blanked except for `│`.
fn continuation(line: &Line<'static>, indent: usize) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut used = 0;
    for span in &line.spans {
        if used >= indent {
            break;
        }
        let mut text = String::new();
        for c in span.content.chars() {
            let w = char_width(c);
            if used + w > indent {
                break;
            }
            used += w;
            text.push(if c == '│' { c } else { ' ' });
        }
        out.push(Span::styled(text, span.style));
    }
    out
}

/// Splits `line` into rows of at most `width` columns. Rows after the first
/// are indented by `indent` columns, or not at all when that would leave less
/// than half the row for text.
pub fn wrap(line: &Line<'static>, indent: usize, width: usize) -> Vec<Line<'static>> {
    if width == 0 || line_width(line) <= width {
        return vec![line.clone()];
    }
    let indent = if indent * 2 > width { 0 } else { indent };
    let lead = continuation(line, indent);

    let mut rows = Vec::new();
    let mut row: Vec<Span<'static>> = Vec::new();
    let mut row_start = 0;
    let mut used = 0;
    for span in &line.spans {
        let mut text = String::new();
        for c in span.content.chars() {
            let w = char_width(c);
            // A row always takes at least one character, however wide.
            if used + w > width && used > row_start {
                row.push(Span::styled(std::mem::take(&mut text), span.style));
                rows.push(Line::from(std::mem::replace(&mut row, lead.clone())).style(line.style));
                row_start = indent;
                used = indent;
            }
            text.push(c);
            used += w;
        }
        if !text.is_empty() {
            row.push(Span::styled(text, span.style));
        }
    }
    rows.push(Line::from(row).style(line.style));
    rows
}

/// Number of rows [`wrap`] splits `line` into.
pub fn height(line: &Line<'static>, indent: usize, width: usize) -> usize {
    if width == 0 || line_width(line) <= width {
        1
    } else {
        wrap(line, indent, width).len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::{Color, Style};

    fn texts(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn short_line_is_untouched() {
        let line = Line::from(" 8 │+short");
        assert_eq!(texts(&wrap(&line, 5, 20)), vec![" 8 │+short"]);
        assert_eq!(height(&line, 5, 20), 1);
    }

    #[test]
    fn continuation_rows_clear_the_gutter() {
        let line = Line::from(vec![
            Span::raw(" 8 │"),
            Span::raw("+"),
            Span::raw("abcdefghijklmnop"),
        ]);
        let rows = wrap(&line, 5, 12);
        assert_eq!(
            texts(&rows),
            vec![" 8 │+abcdefg", "   │ hijklmn", "   │ op"]
        );
        assert_eq!(height(&line, 5, 12), 3);
    }

    #[test]
    fn continuation_keeps_styles() {
        let bg = Style::default().bg(Color::Green);
        let line = Line::from(vec![
            Span::raw("1 │"),
            Span::styled("+", bg),
            Span::styled("abcdefgh", bg),
        ]);
        let rows = wrap(&line, 4, 8);
        assert_eq!(rows[1].spans[1].style, bg);
        assert!(rows[1].spans.iter().skip(1).all(|s| s.style == bg));
    }

    #[test]
    fn wide_characters_move_to_the_next_row() {
        let line = Line::from("ab日本");
        assert_eq!(texts(&wrap(&line, 0, 3)), vec!["ab", "日", "本"]);
    }

    #[test]
    fn narrow_screen_drops_the_indent() {
        let line = Line::from("123456abcdefgh");
        assert_eq!(texts(&wrap(&line, 6, 8)), vec!["123456ab", "cdefgh"]);
    }
}
