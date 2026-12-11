//! Color themes.
//!
//! Every color drift draws comes from the active [`Theme`]. The theme is chosen
//! once at startup (`--theme <name>`, else `$DRIFT_THEME`, else `dark`) and read
//! through [`current`].

use std::sync::OnceLock;

use ratatui::style::Color;

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub name: &'static str,
    /// Background of the one-line title bar.
    pub title_bg: Color,
    /// Background of collapsed-context (expand) bars.
    pub gap_bg: Color,
    /// Background of the row under the diff cursor. `None` shows that row in
    /// reverse video instead, which reads on any terminal palette.
    pub cursor_bg: Option<Color>,
    /// Cursor gutter mark and key hints.
    pub accent: Color,
    /// Branch name in the title bar.
    pub branch: Color,
    /// Secondary text: line numbers, counts, hints.
    pub dim: Color,
    pub added: Color,
    pub removed: Color,
    pub modified: Color,
    pub renamed: Color,
    pub untracked: Color,
    pub error: Color,
    /// Hunk headers in the fallback (non-highlighted) view.
    pub hunk_header: Color,
    /// Backgrounds of added / removed lines in the plain diff view.
    pub add_bg: Option<Color>,
    pub del_bg: Option<Color>,
    /// syntect theme for syntax highlighting; `None` leaves code uncolored.
    pub syntax: Option<&'static str>,
    /// Passed to delta as `--light` / `--dark`.
    pub light: bool,
}

pub const DARK: Theme = Theme {
    name: "dark",
    title_bg: Color::Rgb(32, 32, 44),
    gap_bg: Color::Rgb(24, 28, 40),
    cursor_bg: Some(Color::Rgb(44, 48, 66)),
    accent: Color::Rgb(122, 162, 247),
    branch: Color::Cyan,
    dim: Color::DarkGray,
    added: Color::Green,
    removed: Color::Red,
    modified: Color::Yellow,
    renamed: Color::Cyan,
    untracked: Color::Magenta,
    error: Color::Red,
    hunk_header: Color::Cyan,
    add_bg: Some(Color::Rgb(0, 40, 0)),
    del_bg: Some(Color::Rgb(63, 0, 1)),
    syntax: Some("base16-ocean.dark"),
    light: false,
};

pub const LIGHT: Theme = Theme {
    name: "light",
    title_bg: Color::Rgb(228, 230, 238),
    gap_bg: Color::Rgb(238, 241, 248),
    cursor_bg: Some(Color::Rgb(214, 222, 240)),
    accent: Color::Rgb(40, 90, 200),
    branch: Color::Rgb(0, 110, 140),
    dim: Color::Rgb(120, 120, 130),
    added: Color::Rgb(26, 127, 55),
    removed: Color::Rgb(207, 34, 46),
    modified: Color::Rgb(154, 103, 0),
    renamed: Color::Rgb(0, 110, 140),
    untracked: Color::Rgb(130, 80, 223),
    error: Color::Rgb(207, 34, 46),
    hunk_header: Color::Rgb(0, 110, 140),
    add_bg: Some(Color::Rgb(218, 251, 225)),
    del_bg: Some(Color::Rgb(255, 235, 233)),
    syntax: Some("InspiredGitHub"),
    light: true,
};

/// Uses only the terminal's 16 ANSI colors, so it follows the terminal's own
/// palette and works without truecolor support.
pub const ANSI: Theme = Theme {
    name: "ansi",
    title_bg: Color::Reset,
    gap_bg: Color::Reset,
    // Any ANSI background would hide some text color on some palette.
    cursor_bg: None,
    accent: Color::Blue,
    branch: Color::Cyan,
    dim: Color::DarkGray,
    added: Color::Green,
    removed: Color::Red,
    modified: Color::Yellow,
    renamed: Color::Cyan,
    untracked: Color::Magenta,
    error: Color::Red,
    hunk_header: Color::Cyan,
    add_bg: None,
    del_bg: None,
    syntax: None,
    light: false,
};

pub const THEMES: &[Theme] = &[DARK, LIGHT, ANSI];

pub fn by_name(name: &str) -> Option<Theme> {
    THEMES
        .iter()
        .find(|t| t.name.eq_ignore_ascii_case(name.trim()))
        .copied()
}

pub fn names() -> String {
    THEMES.iter().map(|t| t.name).collect::<Vec<_>>().join(", ")
}

static CURRENT: OnceLock<Theme> = OnceLock::new();

/// Sets the active theme. Only the first call has an effect.
pub fn init(theme: Theme) {
    let _ = CURRENT.set(theme);
}

/// The active theme (`dark` if [`init`] was never called).
pub fn current() -> &'static Theme {
    CURRENT.get_or_init(|| DARK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_is_case_insensitive() {
        assert_eq!(by_name(" Light ").map(|t| t.name), Some("light"));
        assert!(by_name("nope").is_none());
    }

    #[test]
    fn text_stays_visible_on_cursor_row() {
        for t in THEMES {
            let Some(cursor_bg) = t.cursor_bg else {
                continue;
            };
            for (what, fg) in [
                ("dim", t.dim),
                ("accent", t.accent),
                ("added", t.added),
                ("removed", t.removed),
            ] {
                assert_ne!(fg, cursor_bg, "{}: {what} matches cursor_bg", t.name);
            }
        }
    }

    #[test]
    fn syntax_themes_exist() {
        let set = syntect::highlighting::ThemeSet::load_defaults();
        for t in THEMES {
            if let Some(s) = t.syntax {
                assert!(set.themes.contains_key(s), "{}: missing {s}", t.name);
            }
        }
    }
}
