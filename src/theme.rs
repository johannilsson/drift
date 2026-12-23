//! Color themes.
//!
//! Every color drift draws comes from the active [`Theme`]. The theme is chosen
//! once at startup (`--theme <name>`, else `$DRIFT_THEME`, else `auto`) and read
//! through [`current`].

use std::sync::OnceLock;

use ratatui::style::Color;

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub name: &'static str,
    /// Primary text: file paths, the title. Matches the syntax theme's
    /// foreground so the list and the diff read as one palette.
    pub text: Color,
    /// Background of the one-line title bar.
    pub title_bg: Color,
    /// Background of collapsed-context (expand) bars.
    pub gap_bg: Color,
    /// Cursor gutter mark and key hints.
    pub accent: Color,
    /// Branch name in the title bar.
    pub branch: Color,
    /// Secondary text: line numbers, counts, hints, diff headers.
    pub dim: Color,
    pub added: Color,
    pub removed: Color,
    pub modified: Color,
    pub renamed: Color,
    pub untracked: Color,
    pub error: Color,
    /// Hunk headers in the fallback (non-highlighted) view.
    pub hunk_header: Color,
    /// `None` for a theme that sets no backgrounds: the cursor row is then shown
    /// in reverse video, which reads on any terminal palette, and changed words
    /// are bold.
    pub backgrounds: Option<Backgrounds>,
    /// syntect theme for syntax highlighting; `None` leaves code uncolored.
    pub syntax: Option<&'static str>,
}

#[derive(Debug, Clone, Copy)]
pub struct Backgrounds {
    /// The row under the cursor, in the list and the diff.
    pub cursor: Color,
    pub added: ChangeBackgrounds,
    pub removed: ChangeBackgrounds,
}

/// The backgrounds of an added or a removed line.
#[derive(Debug, Clone, Copy)]
pub struct ChangeBackgrounds {
    pub line: Color,
    /// The same on the cursor row, so the cursor shows on changed lines without
    /// losing their color.
    pub cursor: Color,
    pub changed_words: Color,
}

/// Built on the base16-ocean palette that colors the code, so the list, the
/// diff chrome and the syntax highlighting share one set of colors.
pub const DARK: Theme = Theme {
    name: "dark",
    text: Color::Rgb(192, 197, 206),
    title_bg: Color::Rgb(43, 48, 59),
    gap_bg: Color::Rgb(32, 36, 45),
    accent: Color::Rgb(143, 161, 179),
    branch: Color::Rgb(150, 181, 180),
    dim: Color::Rgb(101, 115, 126),
    added: Color::Rgb(163, 190, 140),
    removed: Color::Rgb(191, 97, 106),
    modified: Color::Rgb(235, 203, 139),
    renamed: Color::Rgb(150, 181, 180),
    untracked: Color::Rgb(180, 142, 173),
    error: Color::Rgb(191, 97, 106),
    hunk_header: Color::Rgb(150, 181, 180),
    backgrounds: Some(Backgrounds {
        cursor: Color::Rgb(58, 66, 82),
        added: ChangeBackgrounds {
            line: Color::Rgb(36, 54, 38),
            cursor: Color::Rgb(54, 82, 58),
            changed_words: Color::Rgb(62, 94, 60),
        },
        removed: ChangeBackgrounds {
            line: Color::Rgb(62, 36, 40),
            cursor: Color::Rgb(92, 52, 58),
            changed_words: Color::Rgb(110, 56, 62),
        },
    }),
    syntax: Some("base16-ocean.dark"),
};

/// Built on the `InspiredGitHub` palette that colors the code.
pub const LIGHT: Theme = Theme {
    name: "light",
    text: Color::Rgb(50, 50, 50),
    title_bg: Color::Rgb(232, 234, 240),
    gap_bg: Color::Rgb(243, 245, 250),
    accent: Color::Rgb(24, 54, 145),
    branch: Color::Rgb(0, 134, 179),
    dim: Color::Rgb(140, 143, 140),
    added: Color::Rgb(26, 127, 55),
    removed: Color::Rgb(189, 44, 0),
    modified: Color::Rgb(154, 103, 0),
    renamed: Color::Rgb(0, 134, 179),
    untracked: Color::Rgb(121, 93, 163),
    error: Color::Rgb(189, 44, 0),
    hunk_header: Color::Rgb(0, 134, 179),
    backgrounds: Some(Backgrounds {
        cursor: Color::Rgb(218, 226, 244),
        added: ChangeBackgrounds {
            line: Color::Rgb(226, 248, 230),
            cursor: Color::Rgb(196, 236, 204),
            changed_words: Color::Rgb(172, 238, 187),
        },
        removed: ChangeBackgrounds {
            line: Color::Rgb(253, 234, 232),
            cursor: Color::Rgb(248, 208, 204),
            changed_words: Color::Rgb(255, 193, 186),
        },
    }),
    syntax: Some("InspiredGitHub"),
};

/// Uses only the terminal's 16 ANSI colors, so it follows the terminal's own
/// palette and works without truecolor support.
pub const ANSI: Theme = Theme {
    name: "ansi",
    text: Color::Reset,
    title_bg: Color::Reset,
    gap_bg: Color::Reset,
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
    // Any ANSI background would hide some text color on some palette.
    backgrounds: None,
    syntax: None,
};

pub const THEMES: &[Theme] = &[DARK, LIGHT, ANSI];

/// Not a theme of its own: picks `light` or `dark` at startup to match the
/// terminal's background, see [`detect`].
pub const AUTO: &str = "auto";

/// The theme called `name`; `auto` resolves through [`detect`].
pub fn by_name(name: &str) -> Option<Theme> {
    if name.trim().eq_ignore_ascii_case(AUTO) {
        return Some(detect());
    }
    THEMES
        .iter()
        .find(|t| t.name.eq_ignore_ascii_case(name.trim()))
        .copied()
}

pub fn names() -> Vec<&'static str> {
    std::iter::once(AUTO)
        .chain(THEMES.iter().map(|t| t.name))
        .collect()
}

/// `light` or `dark`, whichever suits the background. Asks the terminal for
/// its background color (OSC 11), which follows the system appearance in
/// terminals that switch with it; terminals that don't answer fall back to
/// the system appearance itself.
pub fn detect() -> Theme {
    use terminal_colorsaurus::{QueryOptions, ThemeMode};
    let light = match terminal_colorsaurus::theme_mode(QueryOptions::default()) {
        Ok(mode) => mode == ThemeMode::Light,
        Err(_) => system_is_light(),
    };
    if light { LIGHT } else { DARK }
}

/// Whether the OS is in light mode. Only macOS is asked: `AppleInterfaceStyle`
/// is `Dark` in dark mode and unset in light mode. Elsewhere, assume dark.
fn system_is_light() -> bool {
    if !cfg!(target_os = "macos") {
        return false;
    }
    std::process::Command::new("defaults")
        .args(["read", "-g", "AppleInterfaceStyle"])
        .stderr(std::process::Stdio::null())
        .output()
        .is_ok_and(|o| !String::from_utf8_lossy(&o.stdout).contains("Dark"))
}

impl Backgrounds {
    /// The background a span takes on the cursor row: added and removed lines
    /// switch to their cursor variants, anything else is left as it is.
    pub fn on_cursor_row(&self, bg: Option<Color>) -> Option<Color> {
        match bg {
            Some(bg) if bg == self.added.line => Some(self.added.cursor),
            Some(bg) if bg == self.removed.line => Some(self.removed.cursor),
            other => other,
        }
    }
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
            let Some(cursor_bg) = t.backgrounds.map(|b| b.cursor) else {
                continue;
            };
            for (what, fg) in [
                ("dim", t.dim),
                ("accent", t.accent),
                ("added", t.added),
                ("removed", t.removed),
            ] {
                assert_ne!(
                    fg, cursor_bg,
                    "{}: {what} matches the cursor background",
                    t.name
                );
            }
        }
    }

    #[test]
    fn cursor_variants_differ() {
        for t in THEMES {
            if let Some(b) = t.backgrounds {
                assert_ne!(b.added.line, b.added.cursor, "{}", t.name);
                assert_ne!(b.removed.line, b.removed.cursor, "{}", t.name);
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
