//! Filters file-system events down to the ones that can change git's view of
//! the working tree. Without this, build output such as `target/` makes drift
//! re-run git continuously while a build is running.

use std::path::{Path, PathBuf};
use std::sync::RwLock;

use crate::run_git;

/// Paths git ignores, kept up to date by `reload`.
pub struct IgnoreFilter {
    root: PathBuf,
    ignored: RwLock<Vec<PathBuf>>,
}

impl IgnoreFilter {
    pub fn new(root: &Path) -> Self {
        let filter = IgnoreFilter {
            root: root.to_path_buf(),
            ignored: RwLock::new(Vec::new()),
        };
        filter.reload();
        filter
    }

    /// Re-reads the ignored paths. `--directory` reports a wholly ignored
    /// directory such as `target/` as one entry instead of every file in it.
    pub fn reload(&self) {
        let output = run_git(&[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "-z",
        ])
        .unwrap_or_default();
        let prefixes = ignored_prefixes(&self.root, &output);
        if let Ok(mut ignored) = self.ignored.write() {
            *ignored = prefixes;
        }
    }

    /// True when an event can matter: it has no paths, or at least one of
    /// them is not ignored. `.git` is never in the ignored list, so commits,
    /// checkouts and staging still count.
    pub fn is_relevant(&self, paths: &[PathBuf]) -> bool {
        match self.ignored.read() {
            Ok(ignored) => !all_ignored(&ignored, paths),
            Err(_) => true,
        }
    }
}

fn ignored_prefixes(root: &Path, output: &str) -> Vec<PathBuf> {
    output
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(|p| root.join(p.trim_end_matches('/')))
        .collect()
}

fn all_ignored(ignored: &[PathBuf], paths: &[PathBuf]) -> bool {
    !paths.is_empty()
        && paths
            .iter()
            .all(|path| ignored.iter().any(|prefix| path.starts_with(prefix)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_events_inside_ignored_paths_only() {
        let root = Path::new("/repo");
        let ignored = ignored_prefixes(root, "target/\0notes.log\0");
        let p = |s: &str| root.join(s);

        assert!(all_ignored(&ignored, &[p("target/debug/drift")]));
        assert!(all_ignored(&ignored, &[p("notes.log")]));
        // A sibling that merely shares the prefix text is not ignored.
        assert!(!all_ignored(&ignored, &[p("target2/x")]));
        assert!(!all_ignored(&ignored, &[p("src/main.rs")]));
        assert!(!all_ignored(&ignored, &[p(".git/index")]));
        // Mixed events (e.g. a rename out of target/) still count.
        assert!(!all_ignored(&ignored, &[p("target/a"), p("src/a")]));
        assert!(!all_ignored(&ignored, &[]));
    }
}
