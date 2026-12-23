# drift

## Commands
- `cargo fmt` before committing any Rust changes; CI runs it with `--check`.
- `cargo test` — everything. `cargo clippy --all-targets` — zero warnings; CI runs it with
  `-D warnings`.

## Rust style
`[lints]` in `Cargo.toml` checks the mechanical rules. These are the ones it cannot check.
Some older code predates them; new code, and code you change anyway, follows them:
- Types hold only what can be true. When some fields apply to only some kinds, use an enum
  with a variant per kind (`DiffRow`), not fields that other kinds leave empty or fill with
  a default.
- A flag with two meanings is a two-variant enum, not a `bool` argument. A state is an enum
  (`AppView::Diff`), not `0`/`1`/`2`.
- Name what a struct field, return value or type alias holds: use a small struct, not a
  positional tuple such as `(String, bool)` or `(usize, usize)`.
- Write each measurement or rule once. Arithmetic that appears twice, such as a gutter's
  width or how a line wraps, becomes a function both places call, tests included, so what is
  measured is what is drawn.
- Unwrap something the code guarantees with `expect("why it holds")`. Never use
  `unwrap_or_default()` or another fallback there, which would draw a wrong screen in
  silence. What git or the terminal answers is not guaranteed: handle its absence.
- No pointer arithmetic to find offsets: keep track of them while splitting.
- A closure passed to `map` computes a value and does not change outer variables; use a loop
  or a fold for that.
- Identical impls that differ only in their type come from a `macro_rules!` or default
  methods, not copies.
- To silence a lint on one item, use `#[expect(clippy::…, reason = "…")]`, not `#[allow]`.
  A lint allowed for the whole crate goes in `[lints]`, with a comment saying why.
