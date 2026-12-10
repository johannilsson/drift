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
| `]` / `[` | jump to next/previous collapsed region |
| `J` | on a collapsed region: show 20 more lines below the hunk above |
| `K` | on a collapsed region: show 20 more lines above the hunk below |
| `Enter` / `Space` | on a collapsed region: show all of it |
| `x` | collapse everything back to the default context |
| `Ctrl+d` / `Ctrl+u` | half page down/up |
| `Ctrl+f` / `Ctrl+b` | full page down/up |
| `PageDown` / `PageUp` | full page down/up |
| `g` | top |
| `G` | bottom |
| `e` | open file in `$EDITOR` |
| `Esc` / `q` | back to list |

Unchanged regions between hunks show as `⋯ N unchanged lines ⋯` rows. Expanded lines are remembered per file while drift runs, and are kept (best-effort, by line number) when the file changes on disk.

## Editor

Opens `$EDITOR`, falling back to `nvim` → `vim` → `vi`.
