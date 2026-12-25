//! Reads the working tree's changed files from git.

use std::collections::HashMap;

use crate::{Change, ChangedFile, Edit, EditKind, GitState, LineCounts, run_git};

/// The kind for a status letter that comes with one path.
fn parse_status_char(c: char) -> EditKind {
    match c {
        'M' => EditKind::Modified,
        'A' => EditKind::Added,
        'D' => EditKind::Deleted,
        _ => EditKind::Modified,
    }
}

/// Parses `git diff --numstat -z` into line counts by path.
///
/// Records are `added\tremoved\tpath\0`, or for a rename
/// `added\tremoved\t\0old\0new\0`. Binary files report `-` counts.
fn parse_numstat_z(output: &str) -> HashMap<String, LineCounts> {
    let mut map = HashMap::new();
    let mut fields = output.split('\0');
    while let Some(record) = fields.next() {
        if record.is_empty() {
            continue;
        }
        let mut parts = record.splitn(3, '\t');
        let mut count = || parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
        let lines = LineCounts {
            added: count(),
            removed: count(),
        };
        let path = match parts.next() {
            Some(p) if !p.is_empty() => p.to_string(),
            // Rename: old and new path follow as separate fields.
            _ => {
                let _old = fields.next();
                match fields.next() {
                    Some(new) => new.to_string(),
                    None => break,
                }
            }
        };
        map.insert(path, lines);
    }
    map
}

/// One record of `git diff --name-status`.
#[derive(Debug, PartialEq)]
struct NameStatus {
    kind: EditKind,
    path: String,
}

/// Parses `git diff --name-status -z`.
///
/// Records are `M\0path\0`, or for renames and copies `R100\0old\0new\0`.
fn parse_name_status_z(output: &str) -> Vec<NameStatus> {
    let mut entries = Vec::new();
    let mut fields = output.split('\0').filter(|f| !f.is_empty());
    while let Some(status) = fields.next() {
        let letter = status.chars().next().expect("empty fields are left out");
        let mut path = || fields.next().map(ToString::to_string);
        let record = match letter {
            'R' => path().zip(path()).map(|(from, path)| NameStatus {
                kind: EditKind::Renamed { from },
                path,
            }),
            'C' => path().and_then(|_from| path()).map(|path| NameStatus {
                kind: parse_status_char(letter),
                path,
            }),
            _ => path().map(|path| NameStatus {
                kind: parse_status_char(letter),
                path,
            }),
        };
        let Some(record) = record else { break };
        entries.push(record);
    }
    entries
}

/// Changed files from `git diff`, or with `--cached` in `options` the staged
/// ones; `change` says which.
///
/// Uses `-z` output so paths are never quoted or abbreviated and renames
/// resolve to the new path.
fn fetch_edits(options: &[&str], change: fn(Edit) -> Change) -> Vec<ChangedFile> {
    let git_diff = |mode: &str| {
        let args = [&["diff", mode, "-z"], options].concat();
        run_git(&args).unwrap_or_default()
    };
    let counts = parse_numstat_z(&git_diff("--numstat"));
    parse_name_status_z(&git_diff("--name-status"))
        .into_iter()
        .map(|NameStatus { kind, path }| {
            let lines = counts.get(&path).copied().unwrap_or_default();
            ChangedFile {
                path,
                change: change(Edit { kind, lines }),
            }
        })
        .collect()
}

pub(crate) fn fetch_git_state() -> GitState {
    let mut files = fetch_edits(&["--cached"], Change::Staged);
    files.extend(fetch_edits(&[], Change::Unstaged));
    let untracked =
        run_git(&["ls-files", "--others", "--exclude-standard", "-z"]).unwrap_or_default();
    files.extend(
        untracked
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(|path| ChangedFile {
                path: path.to_string(),
                change: Change::Untracked,
            }),
    );
    GitState { files }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(added: u32, removed: u32) -> LineCounts {
        LineCounts { added, removed }
    }

    #[test]
    fn numstat_keeps_full_paths_and_renames() {
        let out = "3\t1\tsome/really/deeply/nested/long_name.txt\0\
                   -\t-\timage.png\0\
                   2\t0\t\0old.txt\0new.txt\0";
        let map = parse_numstat_z(out);
        assert_eq!(map["some/really/deeply/nested/long_name.txt"], lines(3, 1));
        assert_eq!(map["image.png"], lines(0, 0));
        assert_eq!(map["new.txt"], lines(2, 0));
        assert!(!map.contains_key("old.txt"));
    }

    #[test]
    fn name_status_handles_renames_and_unquoted_paths() {
        let out = "M\0räksmörgås.txt\0R100\0old.txt\0new.txt\0A\0spaced name.txt\0";
        let entry = |kind, path: &str| NameStatus {
            kind,
            path: path.to_string(),
        };
        assert_eq!(
            parse_name_status_z(out),
            vec![
                entry(EditKind::Modified, "räksmörgås.txt"),
                entry(
                    EditKind::Renamed {
                        from: "old.txt".into()
                    },
                    "new.txt"
                ),
                entry(EditKind::Added, "spaced name.txt"),
            ]
        );
    }
}
