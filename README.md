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

## Keys

### List view

| Key | Action |
|-----|--------|
| `j` / `↓` | move down |
| `k` / `↑` | move up |
| `Enter` | open diff for selected file |
| `e` | open file in `$EDITOR` |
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

## Editor

Opens `$EDITOR`, falling back to `nvim` → `vim` → `vi`.
