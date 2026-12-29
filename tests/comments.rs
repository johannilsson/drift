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
    let anchor = json!({ "at": at, "snippet": snippet });
    let subject = json!({ "file": entry, "committed_as": path, "anchor": anchor });
    json!({ "id": 1, "subject": subject, "text": "why?" })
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
fn comment_on_a_staged_line_goes_along_when_only_that_is_unstaged() {
    let repo = Repo::new("unstaged-hunk");
    let old = lines(60);
    repo.commit("a.txt", &text(&old));
    let mut last = old.clone();
    last[49] = "fifty".into();
    let mut both = last.clone();
    both[9] = "ten".into();
    let mut staged = comment("a.txt", &json!({ "New": 10 }), "ten", &[], &[]);
    staged["subject"]["file"]["section"] = json!("Staged");
    repo.save(&[staged]);
    repo.write("a.txt", &text(&both));
    repo.git(&["add", "a.txt"]);
    assert_eq!(repo.headings(), ["a.txt:10 (staged)"]);

    repo.write("a.txt", &text(&last));
    repo.git(&["add", "a.txt"]);
    repo.write("a.txt", &text(&both));
    assert_eq!(repo.headings(), ["a.txt:10"]);
}

/// A repository with a changed `a.txt` that was renamed to `b.txt`, and a comment
/// on its line 30 as drift stores it then.
fn renamed(name: &str) -> Repo {
    let repo = Repo::new(name);
    let mut file = lines(40);
    repo.commit("a.txt", &text(&file));
    file[29] = "changed".into();
    repo.write("a.txt", &text(&file));
    let mut comment = comment("a.txt", &json!({ "New": 30 }), "changed", &[], &[]);
    repo.save(std::slice::from_ref(&comment));
    repo.git(&["mv", "a.txt", "b.txt"]);
    assert_eq!(repo.headings(), ["b.txt:30"]);
    comment["subject"]["file"]["path"] = json!("b.txt");
    repo.save(&[comment]);
    repo
}

#[test]
fn comment_follows_a_file_that_is_renamed_again() {
    let repo = renamed("renamed-again");
    repo.git(&["mv", "b.txt", "c.txt"]);
    assert_eq!(repo.headings(), ["c.txt:30"]);
    repo.git(&["mv", "c.txt", "a.txt"]);
    assert_eq!(repo.headings(), ["a.txt:30"]);
}

#[test]
fn comment_does_not_move_to_a_new_file_with_the_old_name() {
    let repo = renamed("old-name");
    repo.git(&["add", "b.txt"]);
    repo.commit("c.txt", "");
    let gone = "b.txt:30 (no longer in the diff)";
    assert_eq!(repo.headings(), [gone]);
    repo.write("a.txt", "changed\n");
    assert_eq!(repo.headings(), [gone]);

    // Nor when the file it was on is gone too.
    repo.git(&["rm", "-q", "b.txt"]);
    repo.commit("c.txt", "more\n");
    assert_eq!(repo.headings(), [gone]);
    repo.git(&["add", "a.txt"]);
    repo.write("a.txt", "changed\nagain\n");
    assert_eq!(repo.headings(), [gone]);
}

#[test]
fn comment_stays_with_its_part_if_that_still_has_the_line_or_edited_it() {
    let repo = Repo::new("both-parts");
    let mut file = lines(60);
    repo.commit("a.txt", &text(&file));
    file[9] = "ten".into();
    repo.write("a.txt", &text(&file));
    repo.git(&["add", "a.txt"]);
    // Both parts have this line.
    let mut staged = comment("a.txt", &json!({ "New": 11 }), "line 11", &[], &[]);
    staged["subject"]["file"]["section"] = json!("Staged");
    // This line was edited after it was staged.
    let edited = comment("a.txt", &json!({ "New": 10 }), "ten", &[], &[]);
    file[9] = "ten!".into();
    repo.write("a.txt", &text(&file));
    repo.save(&[staged, edited]);
    let marked = "a.txt:10 (line changed since the comment)";
    assert_eq!(repo.headings(), ["a.txt:11 (staged)", marked]);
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
    // This one was on a line that was added before the file was deleted.
    let added = comment("a.txt", &json!({ "New": 31 }), "line 31", &[], &[]);
    repo.save(&[on(20), on(3), added]);
    let note = "(the file is deleted)";
    let mut headings = repo.headings();
    headings.sort();
    let expected = [20, 3, 31].map(|line| format!("a.txt:{line} {note}"));
    assert_eq!(headings, expected);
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

#[test]
fn comment_is_answered_and_resolved_by_its_id() {
    let repo = Repo::new("answer");
    // Stored without replies or a status, as before there were any.
    repo.save(&[comment("a.txt", &json!({ "New": 1 }), "x", &[], &[])]);
    let print = |args: &[&str]| {
        let output = repo.drift(args);
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let id = "00000001";
    assert!(print(&["comments"]).contains(&format!("id: {id}\n")));

    print(&["comments", "reply", id, "## not a heading\nsecond"]);
    let text = print(&["comments"]);
    assert!(
        text.contains("Reply from the agent:\n\n> ## not a heading\n> second\n"),
        "{text}"
    );

    print(&["comments", "resolve", "--author", "Claude", id, "done"]);
    assert_eq!(print(&["comments"]), "");
    let text = print(&["comments", "--all"]);
    assert!(text.contains("(resolved, no longer in the diff)"), "{text}");
    assert!(text.contains("Reply from Claude:\n\n> done\n"), "{text}");

    print(&["comments", "reopen", id]);
    assert_eq!(repo.headings(), ["a.txt:1 (no longer in the diff)"]);

    let code = |args: &[&str]| repo.drift(args).status.code();
    assert_eq!(code(&["comments", "resolve", "ffffffff"]), Some(1));
    assert_eq!(code(&["comments", "reply", id, "  "]), Some(2));
}
