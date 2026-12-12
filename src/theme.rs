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
    /// Background of the row under the cursor, in the list and the diff.
    /// `None` shows that row in reverse video instead, which reads on any
    /// terminal palette.
    pub cursor_bg: Option<Color>,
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
    /// Backgrounds of added / removed lines (plain view and delta).
    pub add_bg: Option<Color>,
    pub del_bg: Option<Color>,
    /// The same backgrounds on the cursor row, so the cursor shows on changed
    /// lines without losing their color.
    pub add_cursor_bg: Option<Color>,
    pub del_cursor_bg: Option<Color>,
    /// Backgrounds of the changed words inside a changed line (delta only).
    pub add_emph_bg: Option<Color>,
    pub del_emph_bg: Option<Color>,
    /// syntect theme for syntax highlighting; `None` leaves code uncolored.
    pub syntax: Option<&'static str>,
    /// delta's closest syntax theme: delta takes its themes from bat, which
    /// lacks some of syntect's defaults (`delta --list-syntax-themes`).
    pub delta_syntax: &'static str,
    /// Passed to delta as `--light` / `--dark`.
    pub light: bool,
}

/// Built on the base16-ocean palette that colors the code, so the list, the
/// diff chrome and the syntax highlighting share one set of colors.
pub const DARK: Theme = Theme {
    name: "dark",
    text: Color::Rgb(192, 197, 206),
    title_bg: Color::Rgb(43, 48, 59),
    gap_bg: Color::Rgb(32, 36, 45),
    cursor_bg: Some(Color::Rgb(58, 66, 82)),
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
    add_bg: Some(Color::Rgb(36, 54, 38)),
    del_bg: Some(Color::Rgb(62, 36, 40)),
    add_cursor_bg: Some(Color::Rgb(54, 82, 58)),
    del_cursor_bg: Some(Color::Rgb(92, 52, 58)),
    add_emph_bg: Some(Color::Rgb(62, 94, 60)),
    del_emph_bg: Some(Color::Rgb(110, 56, 62)),
    syntax: Some("base16-ocean.dark"),
    delta_syntax: "Nord",
    light: false,
};

/// Built on the InspiredGitHub palette that colors the code.
pub const LIGHT: Theme = Theme {
    name: "light",
    text: Color::Rgb(50, 50, 50),
    title_bg: Color::Rgb(232, 234, 240),
    gap_bg: Color::Rgb(243, 245, 250),
    cursor_bg: Some(Color::Rgb(218, 226, 244)),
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
    add_bg: Some(Color::Rgb(226, 248, 230)),
    del_bg: Some(Color::Rgb(253, 234, 232)),
    add_cursor_bg: Some(Color::Rgb(196, 236, 204)),
    del_cursor_bg: Some(Color::Rgb(248, 208, 204)),
    add_emph_bg: Some(Color::Rgb(172, 238, 187)),
    del_emph_bg: Some(Color::Rgb(255, 193, 186)),
    syntax: Some("InspiredGitHub"),
    delta_syntax: "GitHub",
    light: true,
};

/// Uses only the terminal's 16 ANSI colors, so it follows the terminal's own
/// palette and works without truecolor support.
pub const ANSI: Theme = Theme {
    name: "ansi",
    text: Color::Reset,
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
    add_cursor_bg: None,
    del_cursor_bg: None,
    add_emph_bg: None,
    del_emph_bg: None,
    syntax: None,
    delta_syntax: "ansi",
    light: false,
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
        .map(|o| !String::from_utf8_lossy(&o.stdout).contains("Dark"))
        .unwrap_or(false)
}

impl Theme {
    /// The background a span takes on the cursor row: added and removed lines
    /// switch to their cursor variants, anything else is left as it is.
    pub fn cursor_variant(&self, bg: Option<Color>) -> Option<Color> {
        match bg {
            Some(_) if bg == self.add_bg => self.add_cursor_bg,
            Some(_) if bg == self.del_bg => self.del_cursor_bg,
            other => other,
        }
    }

    /// Arguments that make delta use this theme's colors, with line numbers
    /// laid out like the plain view's gutter: the new-side number,
    /// right-aligned to `number_width`, then ` │`, then a blank column where
    /// the plain view puts its `+`/`-` marker, so code starts in the same
    /// column in both views.
    pub fn delta_args(&self, number_width: usize) -> Vec<String> {
        let mut args = vec![if self.light { "--light" } else { "--dark" }.to_string()];
        args.push("--syntax-theme".into());
        args.push(self.delta_syntax.into());
        let mut style = |flag: &str, bg: Option<Color>, ansi: &str| {
            args.push(flag.into());
            args.push(match bg.and_then(delta_color) {
                Some(c) => format!("syntax {c}"),
                None => ansi.into(),
            });
        };
        style("--plus-style", self.add_bg, "green");
        style("--minus-style", self.del_bg, "red");
        style("--plus-emph-style", self.add_emph_bg, "bold green");
        style("--minus-emph-style", self.del_emph_bg, "bold red");
        let with = |base: &str, c: Color| match delta_color(c) {
            Some(c) => format!("{base} {c}"),
            None => base.to_string(),
        };
        args.push("--file-style".into());
        args.push(with("bold", self.text));
        args.push("--file-decoration-style".into());
        args.push(with("ul", self.dim));
        args.push("--line-numbers".into());
        args.push("--line-numbers-left-format".into());
        args.push(String::new());
        args.push("--line-numbers-right-format".into());
        args.push(format!("{{np:>{number_width}}} │ "));
        for flag in [
            "--line-numbers-zero-style",
            "--line-numbers-plus-style",
            "--line-numbers-minus-style",
            "--line-numbers-left-style",
            "--line-numbers-right-style",
        ] {
            args.push(flag.into());
            // One color word is the foreground; a second would be the background.
            args.push(delta_color(self.dim).unwrap_or_else(|| "normal".into()));
        }
        args
    }
}

/// A color as delta's styles spell it: `#rrggbb`, or an ANSI number so the
/// terminal's palette applies. `None` for the terminal default.
fn delta_color(c: Color) -> Option<String> {
    let n = match c {
        Color::Rgb(r, g, b) => return Some(format!("#{r:02x}{g:02x}{b:02x}")),
        Color::Indexed(n) => n,
        Color::Black => 0,
        Color::Red => 1,
        Color::Green => 2,
        Color::Yellow => 3,
        Color::Blue => 4,
        Color::Magenta => 5,
        Color::Cyan => 6,
        Color::Gray => 7,
        Color::DarkGray => 8,
        Color::LightRed => 9,
        Color::LightGreen => 10,
        Color::LightYellow => 11,
        Color::LightBlue => 12,
        Color::LightMagenta => 13,
        Color::LightCyan => 14,
        Color::White => 15,
        Color::Reset => return None,
    };
    Some(n.to_string())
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
    fn delta_args_use_theme_colors() {
        let args = DARK.delta_args(3).join(" ");
        assert!(args.contains("--plus-style syntax #243626"), "{args}");
        assert!(args.contains("--syntax-theme Nord"), "{args}");
        assert!(
            args.contains("--line-numbers-right-format {np:>3} │ "),
            "{args}"
        );
        let args = ANSI.delta_args(3).join(" ");
        assert!(args.contains("--minus-style red"), "{args}");
        assert!(args.contains("--file-decoration-style ul 8"), "{args}");
    }

    #[test]
    fn cursor_variants_differ() {
        for t in THEMES {
            assert_eq!(t.add_bg.is_some(), t.add_cursor_bg.is_some(), "{}", t.name);
            assert_eq!(t.del_bg.is_some(), t.del_cursor_bg.is_some(), "{}", t.name);
            if t.add_bg.is_some() {
                assert_ne!(t.add_bg, t.add_cursor_bg, "{}", t.name);
                assert_ne!(t.del_bg, t.del_cursor_bg, "{}", t.name);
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
