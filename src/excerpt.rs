//! Finding a line of code again after the file around it was edited.
//!
//! The same line, such as `return None;`, is often in a file many times, so a
//! line is remembered with an [`Excerpt`] of the code around it. To find it, the
//! excerpt is aligned with the file as it is now, as a diff would: matching
//! lines count for an alignment, and added, removed and edited ones against it.

use serde::{Deserialize, Serialize};

/// Lines kept above and below the line an excerpt is about.
const RADIUS: usize = 20;

/// Points for a pair of equal lines that have words in them.
const TELLING_MATCH: i32 = 30;
/// Points for a pair of equal lines such as `}`, which are everywhere.
const PLAIN_MATCH: i32 = 10;
/// Cost of a line that was edited, added or removed.
const EDIT: i32 = 10;
/// Most that a run of added lines costs, so that a long one does not hide that
/// the code above and below it belongs together.
const LONGEST_ADDITION: i32 = 40;
/// How much further away the code next to a line may be for it to still vouch
/// that this is the same line.
const SLACK: usize = 3;

/// Part of a file as it was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Excerpt {
    /// The number of its first line in the file.
    first: usize,
    lines: Vec<String>,
}

/// Whether a line is still there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fit {
    Same,
    /// The line was edited or is gone, or it can't be told from others like it.
    Changed,
}

/// Where a line is now, or, if it changed, where it would be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Found {
    /// Its number in the file, which has that line unless it has none at all.
    pub number: usize,
    pub fit: Fit,
}

/// What an alignment pairs up: lines, and the ends of the file, so that the
/// first and last lines have code on both sides too. Token `n` of a file is line
/// `n`.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Token<'a> {
    Start,
    Line(&'a str),
    End,
}

impl Token<'_> {
    /// Whether it says something about where in the file it is.
    fn is_telling(self) -> bool {
        match self {
            Token::Start | Token::End => true,
            Token::Line(text) => text.contains(char::is_alphanumeric),
        }
    }

    /// Extra cost of adding or removing lines right after this one. When a block
    /// goes in between similar ones, it can be cut out in several ways; this
    /// prefers whole blocks. Too small to matter otherwise.
    fn cut_after(self) -> i32 {
        match self {
            Token::Start | Token::End => 0,
            Token::Line(text) if text.trim().is_empty() => 0,
            Token::Line(_) if !self.is_telling() => 1,
            Token::Line(_) => 2,
        }
    }
}

/// Which equal lines of the file an alignment may take for the wanted one.
#[derive(Clone, Copy, PartialEq)]
enum Wanted {
    Any,
    /// Any but this token, to see if there is another way that is as good.
    AnyBut(usize),
    /// None: the line is taken to be gone.
    Gone,
}

impl Wanted {
    fn allows(self, now: usize) -> bool {
        match self {
            Wanted::Any => true,
            Wanted::AnyBut(token) => token != now,
            Wanted::Gone => false,
        }
    }
}

/// A way to lay an excerpt over a file.
struct Alignment {
    points: i32,
    /// For each token of the excerpt, the file's token at its place, if any.
    pairs: Vec<Option<usize>>,
}

impl Excerpt {
    /// The code around line `number`, which may be one past the last.
    pub fn around(number: usize, file: &[&str]) -> Self {
        let first = number.saturating_sub(RADIUS).max(1);
        let lines = file
            .iter()
            .skip(first - 1)
            .take(number + RADIUS + 1 - first);
        Excerpt {
            first,
            lines: lines.map(ToString::to_string).collect(),
        }
    }

    /// Whether the excerpt still stands where it was, which is the usual case
    /// and quick to see.
    fn is_untouched(&self, number: usize, file: &[&str]) -> bool {
        let below_first = number.checked_sub(self.first);
        below_first.is_some_and(|i| i < self.lines.len())
            && self.first > 0
            && file
                .get(self.first - 1..)
                .and_then(|rest| rest.get(..self.lines.len()))
                .is_some_and(|now| now == self.lines)
    }

    /// Finds the line that was number `number` in the excerpt's file.
    pub fn find(&self, number: usize, file: &[&str]) -> Found {
        let last = file.len().max(1);
        let changed_at = |number: usize| Found {
            number: number.clamp(1, last),
            fit: Fit::Changed,
        };
        if self.is_untouched(number, file) {
            return Found {
                number,
                fit: Fit::Same,
            };
        }
        let mut tokens: Vec<Token> = self.lines.iter().map(|l| Token::Line(l)).collect();
        // The number of the first token.
        let mut first = self.first;
        if first == 1 {
            tokens.insert(0, Token::Start);
            first = 0;
        }
        // Less was kept below the line than there would have been.
        if self.first.saturating_add(self.lines.len()) <= number.saturating_add(RADIUS) {
            tokens.push(Token::End);
        }
        // An excerpt read from disk may be about something else.
        let index = number.checked_sub(first);
        let is_line = |i: &usize| matches!(tokens.get(*i), Some(Token::Line(_)));
        let Some(wanted) = index.filter(is_line) else {
            return changed_at(number);
        };
        let mut file_tokens = vec![Token::Start];
        file_tokens.extend(file.iter().map(|l| Token::Line(l)));
        file_tokens.push(Token::End);

        let align = |mode| align(&tokens, &file_tokens, wanted, number, mode);
        let best = align(Wanted::Any);
        // If it could as well be another line, or be gone, don't say it is this
        // one: better to have the reader look than to point at the wrong line.
        if let Some(now) = best.pairs[wanted]
            && file_tokens[now] == tokens[wanted]
            && best.is_vouched_for(wanted, &tokens, &file_tokens)
            && best.points > align(Wanted::AnyBut(now)).points
        {
            return Found {
                number: now,
                fit: Fit::Same,
            };
        }
        let gone = align(Wanted::Gone);
        let has_telling_match = gone
            .equal_pairs(&tokens, &file_tokens)
            .any(|k| tokens[k].is_telling());
        changed_at(if has_telling_match {
            gone.place_of(wanted)
        } else {
            number
        })
    }
}

impl Alignment {
    /// The excerpt's tokens that are paired with an equal one.
    fn equal_pairs<'a>(
        &'a self,
        excerpt: &'a [Token],
        file: &'a [Token],
    ) -> impl Iterator<Item = usize> + 'a {
        (0..excerpt.len()).filter(|&k| self.pairs[k].is_some_and(|now| file[now] == excerpt[k]))
    }

    /// Whether other code is still about as far from the `wanted` token as it
    /// was. If nothing around the line is telling, its own text must do. The end
    /// of the file is no witness: it is as close to a copy added below the line.
    fn is_vouched_for(&self, wanted: usize, excerpt: &[Token], file: &[Token]) -> bool {
        let is_witness =
            |k: &usize| *k != wanted && excerpt[*k] != Token::End && excerpt[*k].is_telling();
        if !(0..excerpt.len()).any(|k| is_witness(&k)) {
            return true;
        }
        self.equal_pairs(excerpt, file).filter(is_witness).any(|k| {
            let distance = self.pairs[k].zip(self.pairs[wanted]);
            distance.is_some_and(|(a, b)| a.abs_diff(b).abs_diff(k.abs_diff(wanted)) <= SLACK)
        })
    }

    /// The token of the file at the place of the `wanted` one, which may be past
    /// the end: its pair, or what follows from the pairs around it.
    fn place_of(&self, wanted: usize) -> usize {
        if let Some(now) = self.pairs[wanted] {
            return now;
        }
        let paired = |k: usize| self.pairs[k].map(|now| Pair { was: k, now });
        let above = (0..wanted).rev().find_map(paired);
        let below = (wanted + 1..self.pairs.len()).find_map(paired);
        match (above, below) {
            (Some(above), Some(below)) => (above.now + wanted - above.was).min(below.now),
            (Some(above), None) => above.now + wanted - above.was,
            (None, Some(below)) => below.now.saturating_sub(below.was - wanted),
            (None, None) => wanted,
        }
    }
}

/// A token's index in the excerpt and in the file.
struct Pair {
    was: usize,
    now: usize,
}

/// A table of the best points an alignment that ends at a pair of tokens can
/// have. Row and column 0 stand before the first tokens.
struct Table {
    points: Vec<i32>,
    width: usize,
}

impl Table {
    fn at(&self, row: usize, column: usize) -> i32 {
        self.points[row * self.width + column]
    }
}

/// The alignment with the most points (Smith and Waterman's), and of equally
/// good ones the one that moves the `wanted` token least from `number`.
fn align(
    excerpt: &[Token],
    file: &[Token],
    wanted: usize,
    number: usize,
    mode: Wanted,
) -> Alignment {
    let pair_points = |k: usize, now: usize| {
        if excerpt[k] != file[now] || (k == wanted && !mode.allows(now)) {
            -EDIT
        } else if excerpt[k].is_telling() {
            TELLING_MATCH
        } else {
            PLAIN_MATCH
        }
    };
    // Points left after a line that is only in the excerpt, before `row` and
    // `column`, or only in the file, or after a run of any length of those.
    let removed = |table: &Table, row: usize, column: usize| {
        table.at(row - 1, column) - EDIT - file[column - 1].cut_after()
    };
    let added = |table: &Table, row: usize, column: usize| {
        table.at(row, column - 1) - EDIT - excerpt[row - 1].cut_after()
    };
    let added_run =
        |points: i32, row: usize| points - LONGEST_ADDITION - excerpt[row - 1].cut_after();

    let width = file.len() + 1;
    let mut table = Table {
        points: vec![0; (excerpt.len() + 1) * width],
        width,
    };
    let mut end = Pair { was: 0, now: 0 };
    let moved = |pair: &Pair| (pair.now + wanted).abs_diff(number.saturating_add(pair.was));
    for row in 1..=excerpt.len() {
        let mut best_in_row = 0;
        for column in 1..width {
            let points = (table.at(row - 1, column - 1) + pair_points(row - 1, column - 1))
                .max(removed(&table, row, column))
                .max(added(&table, row, column))
                .max(added_run(best_in_row, row))
                .max(0);
            table.points[row * width + column] = points;
            best_in_row = best_in_row.max(points);

            let here = Pair {
                was: row,
                now: column,
            };
            let best = table.at(end.was, end.now);
            if points > best || (points == best && moved(&here) < moved(&end)) {
                end = here;
            }
        }
    }

    // Walk back from the end to see which tokens were paired.
    let points = table.at(end.was, end.now);
    let mut pairs = vec![None; excerpt.len()];
    let Pair {
        was: mut row,
        now: mut column,
    } = end;
    while table.at(row, column) > 0 {
        let here = table.at(row, column);
        if here == table.at(row - 1, column - 1) + pair_points(row - 1, column - 1) {
            (row, column) = (row - 1, column - 1);
            pairs[row] = Some(column);
        } else if here == removed(&table, row, column) {
            row -= 1;
        } else if here == added(&table, row, column) {
            column -= 1;
        } else {
            column = (0..column)
                .rev()
                .find(|&c| here == added_run(table.at(row, c), row))
                .expect("no other step leads to these points");
        }
    }
    Alignment { points, pairs }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Eight functions of five lines that differ only in their number. Line
    /// `5 * n - 2` is the `return None;` of `fn f{n}`.
    fn functions() -> Vec<String> {
        (1..=8).flat_map(|n| function(&format!("f{n}"))).collect()
    }

    fn function(name: &str) -> Vec<String> {
        [
            format!("fn {name}() -> Option<u32> {{"),
            format!("    let {name}_value = 1;"),
            "    return None;".into(),
            "}".into(),
            String::new(),
        ]
        .into()
    }

    fn refs(lines: &[String]) -> Vec<&str> {
        lines.iter().map(String::as_str).collect()
    }

    /// Finds line `number` of `old` in `new`.
    fn find(number: usize, old: &[String], new: &[String]) -> Found {
        Excerpt::around(number, &refs(old)).find(number, &refs(new))
    }

    fn same(number: usize) -> Found {
        let fit = Fit::Same;
        Found { number, fit }
    }

    fn changed(number: usize) -> Found {
        let fit = Fit::Changed;
        Found { number, fit }
    }

    #[test]
    fn untouched_lines_stay() {
        let old = functions();
        for number in 1..=old.len() {
            assert_eq!(find(number, &old, &old), same(number));
        }
        for old in [vec!["}".to_string()], vec!["a".into()], vec![String::new()]] {
            assert_eq!(find(1, &old, &old), same(1), "{old:?}");
        }
    }

    #[test]
    fn edited_line_is_not_taken_for_its_copy() {
        let old = functions();
        for number in 1..=old.len() {
            let mut new = old.clone();
            new[number - 1] = "edited!".into();
            assert_eq!(find(number, &old, &new), changed(number));
        }
    }

    #[test]
    fn code_inserted_above_moves_the_line() {
        let old = functions();
        for before in 0..=7 {
            for added in [
                function("g"),
                vec!["x".into()],
                vec!["long".to_string(); 90],
            ] {
                let mut new = old.clone();
                let at = before * 5;
                new.splice(at..at, added.iter().cloned());
                for number in at + 1..=old.len() {
                    let moved = same(number + added.len());
                    assert_eq!(find(number, &old, &new), moved, "{number} after {at}");
                }
                for number in 1..=at {
                    assert_eq!(find(number, &old, &new), same(number), "{number} to {at}");
                }
            }
        }
    }

    #[test]
    fn edited_and_moved_line_is_marked_in_place() {
        let old = functions();
        let mut new = old.clone();
        // `return None;` of f5.
        new[22] = "    Some(f5_value)".into();
        new.splice(20..20, function("g"));
        assert_eq!(find(23, &old, &new), changed(28));
        // The code around it is still found.
        assert_eq!(find(22, &old, &new), same(27));
        assert_eq!(find(18, &old, &new), same(18));
    }

    #[test]
    fn lines_added_on_both_sides() {
        let old = functions();
        let mut new = old.clone();
        new.splice(23..23, ["// after".to_string()]);
        new.splice(22..22, ["// before".to_string()]);
        assert_eq!(find(23, &old, &new), same(24));
    }

    #[test]
    fn removed_code_is_not_taken_for_its_copy() {
        let old = functions();
        let mut new = old.clone();
        new.drain(20..25);
        for number in 21..=25 {
            assert_eq!(find(number, &old, &new).fit, Fit::Changed, "{number}");
        }
        assert_eq!(find(26, &old, &new), same(21));
    }

    #[test]
    fn similar_blocks_without_blank_lines() {
        let block = |name: &str| {
            [
                "{".into(),
                format!("name: {name}"),
                "size: 1".into(),
                "},".into(),
            ]
        };
        let old = ["a", "b", "c"].map(block).concat();
        // `size: 1` of b, with a block added below or above it.
        let below = ["a", "b", "new", "c"].map(block).concat();
        assert_eq!(find(7, &old, &below), same(7));
        let above = ["a", "new", "b", "c"].map(block).concat();
        assert_eq!(find(7, &old, &above), same(11));
        let without = ["a", "c"].map(block).concat();
        assert_eq!(find(7, &old, &without).fit, Fit::Changed);
    }

    #[test]
    fn copy_added_at_an_end_of_the_file() {
        let old = functions();
        // The last function is edited, and a similar one is added below it.
        let mut new = old.clone();
        new[37] = "    Some(f8_value)".into();
        new.extend(function("g"));
        assert_eq!(find(38, &old, &new), changed(38));
        // The same with the first, and above it.
        let mut new = old.clone();
        new[2] = "    Some(f1_value)".into();
        new.splice(0..0, function("g"));
        assert_eq!(find(3, &old, &new), changed(8));
    }

    #[test]
    fn line_that_could_be_either_of_two_is_marked() {
        let old = ["top", "same", "end"].map(String::from);
        let new = ["top", "same", "same", "end"].map(String::from);
        assert_eq!(find(2, &old, &new).fit, Fit::Changed);
    }

    #[test]
    fn rewritten_file() {
        let old = functions();
        // Only the text of the line itself is left, which proves nothing.
        let new = vec!["other".to_string(), "    return None;".into()];
        assert_eq!(find(23, &old, &new).fit, Fit::Changed);
        assert_eq!(find(23, &old, &[]), changed(1));
    }

    #[test]
    fn unsound_excerpts_from_disk_are_handled() {
        let file = functions();
        for first in [0, 1, 99, usize::MAX] {
            for number in [0, 1, 99, usize::MAX] {
                for lines in [vec![], vec!["}".to_string()]] {
                    let found = Excerpt { first, lines }.find(number, &refs(&file));
                    assert!((1..=file.len()).contains(&found.number));
                }
            }
        }
    }
}
