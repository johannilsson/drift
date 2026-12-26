//! Finding a line of code again after the file around it was edited.
//!
//! The same line, such as `return None;`, is often in a file many times. So a
//! line is remembered with just as many of the lines around it as tell it from
//! its copies, on each side. It is found again only where those lines are,
//! unchanged, and in one place: a comment on the wrong line is worse than one
//! that says that its line changed.

use std::cmp::Reverse;

use serde::{Deserialize, Serialize};

/// Lines kept on each side at least, to tell where the line was if it changed.
const CONTEXT: usize = 3;
/// Lines kept on each side at most. A line in the middle of a longer repetition
/// can't be told from its copies.
const LONGEST: usize = 100;

/// The code on one side of a line, above or below it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Side {
    /// From the line outwards.
    lines: Vec<String>,
    /// How many of them tell the line from its copies. There are fewer if the
    /// file ends before that.
    telling: usize,
}

/// A line of code, with the code around it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snippet {
    line: String,
    above: Side,
    below: Side,
}

/// Whether a line is still there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fit {
    Same,
    /// The line or the code that tells it from its copies was edited or is gone,
    /// or there is more of it now.
    Changed,
}

/// Where a line is now, or, if it changed, where it seems to have been.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Found {
    /// Its number in the file, which has that line unless it has none at all.
    pub number: usize,
    pub fit: Fit,
}

/// The lines above line `number` of `file`, from it outwards.
fn above<'a>(number: usize, file: &'a [&str]) -> impl Iterator<Item = &'a str> {
    file[..number - 1].iter().rev().copied()
}

/// The lines below line `number` of `file`, from it outwards.
fn below<'a>(number: usize, file: &'a [&str]) -> impl Iterator<Item = &'a str> {
    file[number..].iter().copied()
}

impl Side {
    /// The side of line `number` that `outwards` gives the lines of.
    fn of<'a, Lines: Iterator<Item = &'a str>>(
        number: usize,
        file: &'a [&str],
        outwards: impl Fn(usize, &'a [&'a str]) -> Lines,
    ) -> Self {
        let copies = (1..=file.len()).filter(|n| *n != number && file[n - 1] == file[number - 1]);
        let shared_with = |copy| {
            let pairs = outwards(number, file).zip(outwards(copy, file));
            pairs.take(LONGEST - 1).take_while(|(a, b)| a == b).count()
        };
        let telling = copies.map(|copy| shared_with(copy) + 1).max().unwrap_or(0);
        let kept = outwards(number, file).take(telling.max(CONTEXT));
        Side {
            lines: kept.map(str::to_string).collect(),
            telling,
        }
    }

    /// Whether the lines that tell the line from its copies are all in `file`,
    /// the lines on this side of another line.
    fn is_in<'a>(&self, file: impl Iterator<Item = &'a str>) -> bool {
        let telling = &self.lines[..self.telling.min(self.lines.len())];
        file.take(telling.len()).eq(telling)
    }

    /// How many of the nearest lines are in the same place in `file`.
    fn likeness<'a>(&self, file: impl Iterator<Item = &'a str>) -> usize {
        let pairs = self.lines.iter().zip(file).take(CONTEXT);
        pairs.filter(|(ours, theirs)| ours == theirs).count()
    }
}

impl Snippet {
    /// Of line `number`, which is in `file`.
    pub fn of(number: usize, file: &[&str]) -> Self {
        Snippet {
            line: file[number - 1].to_string(),
            above: Side::of(number, file, above),
            below: Side::of(number, file, below),
        }
    }

    /// The line itself.
    pub fn line(&self) -> &str {
        &self.line
    }

    /// Finds the line, which was line `number`, in the file as it is now.
    pub fn find(&self, number: usize, file: &[&str]) -> Found {
        let is_here = |at: &usize| {
            file[at - 1] == self.line
                && self.above.is_in(above(*at, file))
                && self.below.is_in(below(*at, file))
        };
        let mut places = (1..=file.len()).filter(is_here);
        if let (Some(number), None) = (places.next(), places.next()) {
            return Found {
                number,
                fit: Fit::Same,
            };
        }
        // Where most of the code around it is; if in doubt, where it was.
        let likeness = |at: &usize| {
            let alike = usize::from(file[at - 1] == self.line)
                + self.above.likeness(above(*at, file))
                + self.below.likeness(below(*at, file));
            (alike, Reverse(at.abs_diff(number)))
        };
        Found {
            number: (1..=file.len()).max_by_key(likeness).unwrap_or(1),
            fit: Fit::Changed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `count` functions that differ in their name and first number only.
    fn functions(count: usize) -> Vec<String> {
        (1..=count).flat_map(|n| function(&n.to_string())).collect()
    }

    const FUNCTION_LINES: usize = 14;
    /// Where `&mut state,` is in a function, counted from 0.
    const STATE_LINE: usize = 4;

    /// The number of `&mut state,` in the `n`th of [`functions`].
    fn state_line(n: usize) -> usize {
        (n - 1) * FUNCTION_LINES + STATE_LINE + 1
    }

    fn function(name: &str) -> Vec<String> {
        let code = format!(
            "#[test]\nfn test_{name}() {{\n    let mut state = State::new({name});\n    render(\n        \
             &mut state,\n        Size::DEFAULT,\n    );\n    let shown = state.shown();\n    \
             let last = shown.last();\n    assert!(last.is_some());\n    assert!(state.is_ok());\n    \
             drop(state);\n}}\n"
        );
        let lines: Vec<String> = code.split('\n').map(str::to_string).collect();
        assert_eq!(lines.len(), FUNCTION_LINES);
        lines
    }

    fn refs(lines: &[String]) -> Vec<&str> {
        lines.iter().map(String::as_str).collect()
    }

    /// Finds line `number` of `old` in `new`.
    fn find(number: usize, old: &[String], new: &[String]) -> Found {
        Snippet::of(number, &refs(old)).find(number, &refs(new))
    }

    fn same(number: usize) -> Found {
        Found {
            number,
            fit: Fit::Same,
        }
    }

    fn changed(number: usize) -> Found {
        Found {
            number,
            fit: Fit::Changed,
        }
    }

    #[test]
    fn keeps_as_much_as_tells_the_line_from_its_copies() {
        let file = functions(6);
        let of = |number| Snippet::of(number, &refs(&file));
        // `State::new(3)` is there once.
        let unique = of(state_line(3) - 2);
        assert_eq!((unique.above.telling, unique.below.telling), (0, 0));
        assert_eq!(unique.above.lines.len(), CONTEXT);
        // `&mut state,` is two lines below that, and eleven above `fn test_4`.
        let copied = of(state_line(3));
        assert_eq!((copied.above.telling, copied.below.telling), (2, 11));
        assert_eq!(of(1).above.lines, Vec::<String>::new());
    }

    #[test]
    fn long_repetitions_are_cut() {
        let file = vec!["0,0"; 5 * LONGEST];
        let snippet = Snippet::of(2 * LONGEST, &file);
        assert_eq!(snippet.above.lines.len(), LONGEST);
        let here = changed(2 * LONGEST);
        assert_eq!(snippet.find(2 * LONGEST, &file), here);
    }

    #[test]
    fn untouched_lines_stay() {
        let all_alike = vec!["}".to_string(); 5];
        for file in [functions(6), all_alike, vec![String::new()]] {
            for number in 1..=file.len() {
                assert_eq!(find(number, &file, &file), same(number));
            }
        }
    }

    #[test]
    fn line_moves_with_the_code_around_it() {
        let old = functions(6);
        let mut new = function("new");
        new.extend(old.clone());
        for number in 1..=old.len() {
            let found = find(number, &old, &new);
            assert_eq!(found, same(number + FUNCTION_LINES));
        }
    }

    #[test]
    fn line_of_a_removed_function_is_not_taken_for_a_copy() {
        let old = functions(6);
        for n in 1..=6 {
            let function = (n - 1) * FUNCTION_LINES..n * FUNCTION_LINES;
            let mut new = old.clone();
            new.drain(function.clone());
            for number in function.start + 1..=function.end {
                let found = find(number, &old, &new);
                assert_eq!(found.fit, Fit::Changed, "line {number}: {found:?}");
            }
        }
    }

    #[test]
    fn edited_line_is_marked_in_place() {
        let old = functions(6);
        let mut new = old.clone();
        new[state_line(3) - 1] = "        &mut other,".into();
        assert_eq!(find(state_line(3), &old, &new), changed(state_line(3)));
        // Also when code was added above it at the same time.
        new.splice(0..0, ["use a;".into(), "use b;".into()]);
        assert_eq!(find(state_line(3), &old, &new), changed(state_line(3) + 2));
    }

    #[test]
    fn unique_line_stays_when_all_around_it_is_new() {
        let old = functions(6);
        let number = state_line(3) - 2;
        let mut new = vec!["// new".to_string(); 9];
        new[6].clone_from(&old[number - 1]);
        assert_eq!(find(number, &old, &new), same(7));
    }

    #[test]
    fn line_that_could_be_either_of_two_is_marked() {
        let old = functions(3);
        let mut new = old.clone();
        new.extend_from_slice(&old[FUNCTION_LINES..]);
        assert_eq!(find(state_line(2), &old, &new), changed(state_line(2)));
    }

    #[test]
    fn rewritten_file() {
        let old = functions(6);
        let new = vec!["// all new".to_string(); 10];
        assert_eq!(find(5, &old, &new), changed(5));
        assert_eq!(find(50, &old, &new), changed(10));
        assert_eq!(find(5, &old, &[]), changed(1));
    }

    #[test]
    fn numbers_from_a_damaged_file_are_handled() {
        let file = functions(2);
        let mut snippet = Snippet::of(state_line(2), &refs(&file));
        assert_eq!(snippet.find(0, &refs(&file)), same(state_line(2)));
        snippet.above.telling = usize::MAX;
        let found = snippet.find(usize::MAX, &refs(&file[..FUNCTION_LINES]));
        assert_eq!(found, changed(state_line(1)));
    }
}
