# Drift


A terminal TUI for monitoring git repository changes in real time. Designed to run alongside an editor or AI coding tool as a passive change monitor.

## Install

```sh
cargo install --path .
```

## Usage

Run from within any git repository:

```sh
drift
```

## Themes

Pick a color theme with `--theme <name>`, or set `DRIFT_THEME` in your shell profile (the flag wins). `drift --list-themes` lists them.

| Theme | Description |
|-------|-------------|
| `auto` | default; `light` or `dark`, whichever matches the terminal's background |
| `dark` | truecolor, for dark terminals |
| `light` | truecolor, for light terminals |
| `ansi` | only the terminal's 16 ANSI colors, no syntax highlighting; follows your terminal's palette and works without truecolor |

`auto` asks the terminal for its background color when drift starts, so it follows the system's light or dark appearance in terminals that switch with it. If the terminal doesn't answer, drift uses the macOS appearance setting, and `dark` elsewhere.

When delta renders the diff, drift passes it the theme's colors for added and removed lines and the closest syntax theme delta has, so both renderers match the list.

## Keys

### List view

| Key | Action |
|-----|--------|
| `j` / `↓` | move down |
| `k` / `↑` | move up |
| `Enter` | open diff for selected file |
| `e` | open file in `$EDITOR` |
| `a` | stage the selected file (`git add`) |
| `q` / `Ctrl+c` | quit |

### Diff view

| Key | Action |
|-----|--------|
| `j` / `↓` | cursor down |
| `k` / `↑` | cursor up |
| `]` / `[` | jump to next/previous expand bar |
| `Enter` / `Space` | on an expand bar: show 20 more lines in the bar's direction (↓ / ↑) |
| `a` | on an expand bar: show the whole hidden region |
| `J` / `K` | on an expand bar: show 20 more lines down / up |
| `x` | collapse everything back to the default context |
| `Ctrl+d` / `Ctrl+u` | half page down/up |
| `Ctrl+f` / `Ctrl+b` | full page down/up |
| `PageDown` / `PageUp` | full page down/up |
| `g` | top |
| `G` | bottom |
| `e` | open file in `$EDITOR` |
| `Esc` / `q` | back to list |

Unchanged regions between hunks show as expand bars: a `↓` bar under the hunk above and a `↑` bar over the hunk below (a single `⋯` bar when 20 lines or fewer are hidden). Expanded lines are remembered per file while drift runs, and are kept (best-effort, by line number) when the file changes on disk.

### Mouse

| Action | Effect |
|--------|--------|
| wheel | list: move selection · diff: scroll 3 lines |
| click (list) | select a file; click the selected file to open its diff |
| click (diff) | move the cursor; clicking an expand bar expands it |

drift captures the mouse, so to select text with it hold `Shift` while dragging (`Option` in iTerm2 and Terminal.app).

## Editor

Opens `$EDITOR`, falling back to `nvim` → `vim` → `vi`.
