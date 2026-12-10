//! Reads the working tree's changed files from git.

use crate::{ChangedFile, FileStatus, GitState, run_git};

fn parse_status_char(c: char) -> FileStatus {
    match c {
        'M' => FileStatus::Modified,
        'A' => FileStatus::Added,
        'D' => FileStatus::Deleted,
        'R' => FileStatus::Renamed,
        _ => FileStatus::Modified,
    }
}

/// Parses `git diff --numstat -z` into path -> (added, removed).
///
/// Records are `added\tremoved\tpath\0`, or for a rename
/// `added\tremoved\t\0old\0new\0`. Binary files report `-` counts.
fn parse_numstat_z(output: &str) -> std::collections::HashMap<String, (i32, i32)> {
    let mut map = std::collections::HashMap::new();
    let mut fields = output.split('\0');
    while let Some(record) = fields.next() {
        if record.is_empty() {
            continue;
        }
        let mut parts = record.splitn(3, '\t');
        let added = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
        let removed = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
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
        map.insert(path, (added, removed));
    }
    map
}

/// Parses `git diff --name-status -z` into (status letter, path) pairs.
///
/// Records are `M\0path\0`, or for renames and copies `R100\0old\0new\0`;
/// the new path is the one kept.
fn parse_name_status_z(output: &str) -> Vec<(char, String)> {
    let mut entries = Vec::new();
    let mut fields = output.split('\0').filter(|f| !f.is_empty());
    while let Some(status) = fields.next() {
        let c = status.chars().next().unwrap_or(' ');
        let path = if matches!(c, 'R' | 'C') {
            fields.next();
            fields.next()
        } else {
            fields.next()
        };
        match path {
            Some(p) => entries.push((c, p.to_string())),
            None => break,
        }
    }
    entries
}

/// Changed files from `git diff`, staged (`--cached`) or unstaged.
///
/// Uses `-z` output so paths are never quoted or abbreviated and renames
/// resolve to the new path.
fn fetch_changes(staged: bool) -> Vec<ChangedFile> {
    let cached: &[&str] = if staged { &["--cached"] } else { &[] };
    let git_diff = |mode: &str| {
        let mut args = vec!["diff", mode, "-z"];
        args.extend_from_slice(cached);
        run_git(&args).unwrap_or_default()
    };
    let counts = parse_numstat_z(&git_diff("--numstat"));
    parse_name_status_z(&git_diff("--name-status"))
        .into_iter()
        .map(|(c, path)| {
            let (added, removed) = counts.get(&path).copied().unwrap_or((0, 0));
            ChangedFile {
                path,
                status: parse_status_char(c),
                staged,
                added,
                removed,
            }
        })
        .collect()
}

pub(crate) fn fetch_git_state() -> GitState {
    let untracked = run_git(&["ls-files", "--others", "--exclude-standard", "-z"])
        .unwrap_or_default()
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(|path| ChangedFile {
            path: path.to_string(),
            status: FileStatus::Untracked,
            staged: false,
            added: 0,
            removed: 0,
        })
        .collect();

    GitState {
        staged: fetch_changes(true),
        unstaged: fetch_changes(false),
        untracked,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numstat_keeps_full_paths_and_renames() {
        let out = "3\t1\tsome/really/deeply/nested/long_name.txt\0\
                   -\t-\timage.png\0\
                   2\t0\t\0old.txt\0new.txt\0";
        let map = parse_numstat_z(out);
        assert_eq!(map["some/really/deeply/nested/long_name.txt"], (3, 1));
        assert_eq!(map["image.png"], (0, 0));
        assert_eq!(map["new.txt"], (2, 0));
        assert!(!map.contains_key("old.txt"));
    }

    #[test]
    fn name_status_handles_renames_and_unquoted_paths() {
        let out = "M\0räksmörgås.txt\0R100\0old.txt\0new.txt\0A\0spaced name.txt\0";
        assert_eq!(
            parse_name_status_z(out),
            vec![
                ('M', "räksmörgås.txt".to_string()),
                ('R', "new.txt".to_string()),
                ('A', "spaced name.txt".to_string()),
            ]
        );
    }
}
