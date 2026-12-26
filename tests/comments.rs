//! `drift comments` on comments in real repositories.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};

struct Repo {
    dir: PathBuf,
}

impl Repo {
    /// An empty repository, with a name of its own in this run.
    fn new(name: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let repo = Repo { dir };
        repo.git(&["init", "-q"]);
        repo
    }

    fn run(&self, program: &str, args: &[&str]) -> Output {
        let mut command = Command::new(program);
        command.args(args).current_dir(&self.dir);
        // Not what the person running the tests has set up.
        command.env("GIT_CONFIG_GLOBAL", "/dev/null");
        command.env("GIT_CONFIG_SYSTEM", "/dev/null");
        command.output().unwrap()
    }

    fn git(&self, args: &[&str]) {
        let output = self.run("git", args);
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }

    fn drift(&self, args: &[&str]) -> Output {
        self.run(env!("CARGO_BIN_EXE_drift"), args)
    }

    fn write(&self, path: &str, text: &str) {
        fs::write(self.dir.join(path), text).unwrap();
    }

    fn commit(&self, path: &str, text: &str) {
        self.write(path, text);
        self.git(&["add", path]);
        let author = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        self.git(&[&author[..], &["commit", "-qm", "c"]].concat());
    }

    fn save(&self, comments: &[Value]) {
        let dir = self.dir.join(".git/drift");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("comments.json"), json!(comments).to_string()).unwrap();
    }

    /// The headings `drift comments` prints, one for each comment.
    fn headings(&self) -> Vec<String> {
        let output = self.drift(&["comments"]);
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        let headings = text.lines().filter_map(|l| l.strip_prefix("## "));
        headings.map(str::to_string).collect()
    }
}

/// A stored comment on unstaged changes. `telling` lines of the code on each side
/// of its line, given from the line outwards, tell it from its copies.
fn comment(path: &str, at: &Value, line: &str, above: &[&str], below: &[&str]) -> Value {
    let entry = json!({ "path": path, "section": "Unstaged" });
    let side = |lines: &[&str]| json!({ "lines": lines, "telling": lines.len() });
    let snippet = json!({ "line": line, "above": side(above), "below": side(below) });
    json!({
        "file": entry,
        "written_on": entry,
        "anchor": { "at": at, "snippet": snippet },
        "text": "why?",
    })
}

fn lines(count: usize) -> Vec<String> {
    (1..=count).map(|n| format!("line {n}")).collect()
}

fn text(lines: &[String]) -> String {
    lines.join("\n") + "\n"
}

#[test]
fn comment_on_a_removed_function_does_not_move_to_a_copy() {
    let repo = Repo::new("removed-function");
    let function =
        |n: &u32| format!("fn test_{n}() {{\n    let s = State::new({n});\n    run(s);\n}}\n");
    let functions = |wanted: &[u32]| wanted.iter().map(&function).collect::<String>();
    repo.commit("a.rs", "// old\n");
    repo.write("a.rs", &functions(&[1, 2, 3, 4]));
    let above = ["    let s = State::new(3);"];
    let below = ["}", "fn test_4() {"];
    let at = json!({ "New": 11 });
    repo.save(&[comment("a.rs", &at, "    run(s);", &above, &below)]);
    assert_eq!(repo.headings(), ["a.rs:11"]);

    repo.write("a.rs", &functions(&[0, 1, 2, 3, 4]));
    assert_eq!(repo.headings(), ["a.rs:15"]);

    repo.write("a.rs", &functions(&[1, 2, 4]));
    // Marked, and in the function above the removed one.
    let marked = "(line changed since the comment)";
    assert_eq!(repo.headings(), [format!("a.rs:7 {marked}")]);
}

#[test]
fn comment_on_a_removed_line_goes_along_when_only_that_is_staged() {
    let repo = Repo::new("staged-hunk");
    let old = lines(60);
    repo.commit("a.txt", &text(&old));
    let mut first = old.clone();
    first.remove(9);
    let mut both = first.clone();
    both.remove(48);
    let removed = |old: usize, above: usize| json!({ "Removed": { "old": old, "above": above } });
    repo.write("a.txt", &text(&both));
    repo.save(&[
        comment("a.txt", &removed(10, 10), "line 10", &[], &[]),
        comment("a.txt", &removed(50, 49), "line 50", &[], &[]),
    ]);
    let note = "removed from above this line, was line";
    let first_heading = format!("a.txt:10 ({note} 10)");
    let second_heading = format!("a.txt:49 ({note} 50)");
    assert_eq!(repo.headings(), [first_heading, second_heading]);

    repo.write("a.txt", &text(&first));
    repo.git(&["add", "a.txt"]);
    repo.write("a.txt", &text(&both));
    let first_heading = format!("a.txt:10 (staged, {note} 10)");
    // The staged removal is part of the old side of the rest.
    let second_heading = format!("a.txt:49 ({note} 49)");
    assert_eq!(repo.headings(), [first_heading, second_heading]);
}

#[test]
fn comment_comes_back_when_a_rename_is_undone() {
    let repo = Repo::new("rename");
    let mut file = lines(40);
    repo.commit("a.txt", &text(&file));
    file[29] = "changed".into();
    repo.write("a.txt", &text(&file));
    let mut moved = comment("a.txt", &json!({ "New": 30 }), "changed", &[], &[]);
    repo.save(std::slice::from_ref(&moved));
    repo.git(&["mv", "a.txt", "b.txt"]);
    assert_eq!(repo.headings(), ["b.txt:30"]);

    // As it is stored once drift saw the rename.
    moved["file"]["path"] = json!("b.txt");
    repo.save(&[moved]);
    repo.git(&["mv", "b.txt", "a.txt"]);
    assert_eq!(repo.headings(), ["a.txt:30"]);
}

#[test]
fn comments_in_a_deleted_file_have_its_line_numbers() {
    let repo = Repo::new("deleted");
    repo.commit("a.txt", &text(&lines(30)));
    fs::remove_file(repo.dir.join("a.txt")).unwrap();
    let on = |old: usize| {
        let at = json!({ "Removed": { "old": old, "above": 1 } });
        comment("a.txt", &at, &format!("line {old}"), &[], &[])
    };
    repo.save(&[on(20), on(3)]);
    let note = "(the file is deleted)";
    let expected = [format!("a.txt:3 {note}"), format!("a.txt:20 {note}")];
    assert_eq!(repo.headings(), expected);
}

#[test]
fn only_a_correct_clear_deletes_comments() {
    let repo = Repo::new("clear");
    repo.save(&[comment("a.txt", &json!({ "New": 1 }), "x", &[], &[])]);
    let output = repo.drift(&["comments", "--clear", "oops"]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(repo.headings(), ["a.txt:1 (no longer in the diff)"]);
    assert!(repo.drift(&["comments", "--clear"]).status.success());
    assert_eq!(repo.headings(), Vec::<String>::new());
}
