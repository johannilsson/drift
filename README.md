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

## Review comments

Comment on lines of a diff before you push it, then hand the comments to an AI coding tool, or work through them yourself.

Press `c` on a line of code in the diff view to write a comment on it. `Enter` saves it, `Alt+Enter` or `Ctrl+j` starts a new line, and `Esc` or `Ctrl+c` cancels. The comment then shows under its line. Press `c` again to edit it, `R` to reply to it, `r` to resolve or reopen it, or `d` to delete it. Saving it without any text deletes it too.

To hand the comments over, press `y` to copy the open ones as markdown, or let the tool read them itself:

```sh
drift comments          # print the open comments, each with its id, file, line and code
drift comments --all    # also print the resolved ones
drift comments --clear  # delete all comments
```

The tool can answer them, using the id:

```sh
drift comments reply 1a2b3c4d "This is needed for empty files."
drift comments resolve --author Claude 1a2b3c4d "Renamed it."
drift comments resolve 1a2b3c4d  # without saying anything
drift comments reopen 1a2b3c4d
```

A text of `-` is read from standard input. The markdown ends with these instructions, so pasting it is enough for the tool to know how to answer. Replies show under their comment in the diff as they come in, under the name given with `--author`, or else `agent`. Press `R` on a comment to answer back; your replies are marked `you`, and the markdown says which are whose. A resolved comment stays in the diff, collapsed to one row, until you delete or clear it. Replying to it or editing its text reopens it.

Each comment and reply shows how long ago it was written, such as `5m` or `2d`, and a collapsed comment the age of its latest reply. On a narrow screen the age is left out of a box before anything else is.

Press `z` to collapse a comment and its replies, or to expand it again, and `Z` to do the same for all comments. A comment you collapsed or expanded goes back to how it is shown by default when it gets a reply or is otherwise changed, so that nothing new stays out of sight. What is collapsed is not kept when you quit drift.

A comment follows its line when the code around it moves, and its file when that is staged, unstaged or, if it is already committed, renamed with `git mv`. drift finds the line by its text and, if the file has more lines like it, by just as much of the code around it as tells them apart. If any of that was edited, or is no longer in one place only, the comment stays near its old place and is marked `line changed since`. It then may still be right, but check it before you act on it.

A comment on a staged change stays with the staged change, also when the file is edited again. Comments on files that no longer have changes, for example because they were committed, are not shown in a diff. The title bar of the list view still counts them, and `y` and `drift comments` include the open ones, until you clear them. If a file's changes go away while you are writing a comment on it, the comment stays open until you save or cancel it.

Comments are kept in `drift/comments.json` in the repository's git directory, so they are still there the next time you start drift and never end up in a commit. Copying uses `pbcopy` on macOS and the terminal's clipboard support (OSC 52) elsewhere; if your terminal doesn't have that, use `drift comments`.

## Themes

Pick a color theme with `--theme <name>`, or set `DRIFT_THEME` in your shell profile (the flag wins). `drift --list-themes` lists them.

| Theme | Description |
|-------|-------------|
| `auto` | default; `light` or `dark`, whichever matches the terminal's background |
| `dark` | truecolor, for dark terminals |
| `light` | truecolor, for light terminals |
| `ansi` | only the terminal's 16 ANSI colors, no syntax highlighting; follows your terminal's palette and works without truecolor |

`auto` asks the terminal for its background color when drift starts, so it follows the system's light or dark appearance in terminals that switch with it. If the terminal doesn't answer, drift uses the macOS appearance setting, and `dark` elsewhere.

## Keys

### List view

| Key | Action |
|-----|--------|
| `j` / `↓` | move down |
| `k` / `↑` | move up |
| `Enter` | open diff for selected file |
| `e` | open file in `$EDITOR` |
| `a` | stage the selected file (`git add`) |
| `y` | copy the open comments as markdown |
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
| `c` | comment on the line, or edit its comment |
| `R` | reply to the comment |
| `r` | resolve the comment, or reopen it |
| `z` / `Z` | collapse or expand the comment / all comments |
| `d` | delete the comment |
| `n` / `N` | jump to next/previous comment |
| `y` | copy the open comments as markdown |
| `w` | toggle wrapping of long lines (on by default) |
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
