use std::path::PathBuf;

use super::*;

fn change(old: &str, new: &str) -> Change {
    Change {
        old: old.into(),
        new: new.into(),
        all: None,
    }
}

fn all(old: &str, new: &str) -> Change {
    Change {
        all: Some(true),
        ..change(old, new)
    }
}

/// `text` with the changes made, and the diff.
fn edited(text: &str, changes: &[Change]) -> Result<(String, String), String> {
    let flat = flat(text);
    let found = find(&flat, changes)?;
    Ok((made(text, &found), diff(&flat, &found)))
}

fn text(text: &str, changes: &[Change]) -> String {
    edited(text, changes).expect("it can be made").0
}

fn why(text: &str, changes: &[Change]) -> String {
    edited(text, changes).expect_err("it cannot be made")
}

/// A directory that is gone with the test.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("harness-edit-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a directory");
        Self(dir)
    }

    fn file(&self, name: &str, text: impl AsRef<[u8]>) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, text).expect("a file");
        path
    }

    /// Nothing but these is in it.
    fn has(&self, names: &[&str]) {
        let entries = std::fs::read_dir(&self.0).expect("a directory");
        let mut have: Vec<_> = entries.map(|e| e.expect("an entry").file_name()).collect();
        have.sort();
        assert_eq!(have, names);
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).expect("it is there")
}

#[test]
fn one_place_or_all() {
    assert_eq!(text("a b c", &[change("b", "x")]), "a x c");
    assert_eq!(text("a b a", &[all("a", "xy")]), "xy b xy");
    assert_eq!(text("aaaa", &[all("aa", "b")]), "bb");
    assert_eq!(
        text("a b c", &[change("a", "b"), change("b", "a")]),
        "b a c"
    );
    assert_eq!(text("ab", &[change("a", ""), change("b", "")]), "");
    assert_eq!(text("", &[change("", "x\r\ny")]), "x\r\ny");
}

#[test]
fn what_is_not_clear_is_told() {
    let same = why("a", &[change("a", "a")]);
    assert_eq!(same, "old and new are the same");
    let twice = why("a\nb a\n", &[change("a", "x")]);
    assert!(
        twice.starts_with("old is there more than once, in lines 1, 2: "),
        "{twice}"
    );
    // Also where the two overlap.
    let twice = why("\u{e9}\u{e9}\u{e9}", &[change("\u{e9}\u{e9}", "x")]);
    assert!(
        twice.starts_with("old is there more than once, in lines 1, 1: "),
        "{twice}"
    );
    let many = why(&"a\n".repeat(20), &[change("a", "x")]);
    assert!(
        many.contains("more than once, in lines 1, 2, 3, 4, 5, 6, 7, 8, 9: "),
        "{many}"
    );
    let both = why(
        "one\ntwo three",
        &[change("two th", "x"), change("three", "y")],
    );
    assert!(both.contains("the same text in line 2"), "{both}");
    let there = why("a", &[change("", "b")]);
    assert!(there.contains("there already"), "{there}");
    assert_eq!(why("a", &[]), "there are no edits");
    let second = why("a", &[change("a", "b"), change("c", "d")]);
    assert!(
        second.starts_with("edit 2, so none was made: old is not there"),
        "{second}"
    );
}

#[test]
fn what_comes_closest_is_shown() {
    let file = "fn a() {\n    one();\n    two();\n}\n\nfn b() {\n\tone();\n\ttwo(2);\n}\n";
    let why = |old: &str| why(file, &[change(old, "")]);
    // Other blanks; then the line that is not the same, from where it is not.
    assert_eq!(
        why("fn b() {\n    one();\n"),
        "old is not there. What comes closest, from line 7:\n\tone();\n\ttwo(2);"
    );
    assert_eq!(
        why("\ttwo(3);"),
        "old is not there. What comes closest, from line 8:\n\ttwo(2);"
    );
    assert!(why("something else altogether").ends_with("look at the file again"));
    assert!(
        why("fn a() {\n    one();\n    two();\n}\n\nfn b() {\n\tone();\n\ttwo(2);\n}\n\n")
            .contains("from line 9:\n}")
    );
    let empty = edited("", &[change("a", "")]).expect_err("nothing is there");
    assert!(empty.ends_with("look at the file again"));
}

#[test]
fn line_endings_stay() {
    let windows = "a\r\nb\r\nc";
    assert_eq!(
        text(windows, &[change("a\nb", "x\ny\nz")]),
        "x\r\ny\r\nz\r\nc"
    );
    assert_eq!(text(windows, &[change("a\r\nb", "x\r\ny")]), "x\r\ny\r\nc");
    assert_eq!(text("a\nb\n", &[change("a\r\nb", "x\r\ny")]), "x\ny\n");
    // What was not to change is as it was, whatever that is.
    let mixed = "a\nb\r\nc\rd\r\ne\n";
    assert_eq!(text(mixed, &[change("d\ne", "d\nf")]), "a\nb\r\nc\rd\nf\n");
    assert_eq!(
        text(mixed, &[change("b", "x"), change("e", "y")]),
        "a\nx\r\nc\rd\r\ny\n"
    );
    assert_eq!(text("\u{feff}a\r\nb", &[change("a\n", "")]), "\u{feff}b");
}

#[test]
fn a_diff_is_short_and_right() {
    let file: String = (1..=20)
        .flat_map(|n| ["line ".into(), n.to_string(), "\n".into()])
        .collect();
    let changes = [
        change("line 5\nline 6\n", "line 5\nsix\nand more\n"),
        change("18", "eighteen"),
        change("line 19\n", ""),
        change("line 20\n", "line 20"),
    ];
    let (_, diff) = edited(&file, &changes).expect("it can be made");
    assert_eq!(
        diff,
        "@@ -3,7 +3,8 @@\n line 3\n line 4\n line 5\n-line 6\n+six\n+and more\n line 7\n line 8\n \
         line 9\n@@ -15,4 +16,4 @@\n line 15\n line 16\n line 17\n-line 18\n+line eighteen\n@@ \
         -19,2 +20,1 @@\n-line 19\n-line 20\n+line 20\n"
    );
    let (_, created) = edited("", &[change("", "a\nb")]).expect("it can be made");
    assert_eq!(created, "@@ -0,0 +1,2 @@\n+a\n+b\n");
    let (_, long) = edited("", &[change("", &"x".repeat(100_000))]).expect("it can be made");
    assert!(long.len() < 2 * LINE);
    let (_, long) = edited(&"a\n".repeat(100_000), &[all("a", "b")]).expect("it can be made");
    assert!(long.len() < SHOWN + 2 * LINE && long.ends_with("\u{2026}\n"));
}

#[test]
fn a_file_is_changed_or_made() {
    let dir = Dir::new("made");
    let path = dir.file("a.txt", "\u{feff}one\r\ntwo\r\n");
    let place = proto::Open {
        cwd: dir.0.to_str().expect("a name").into(),
        env: Vec::new(),
    };
    let tool = Edit(Some(Arc::new(place)));
    let run = |input: &str| crate::shell::testing::run_in(&tool, input);
    let input = r#"{"path":"a.txt","edits":[{"old":"two\n","new":"2\n3\n"}]}"#;
    assert_eq!(tool.title(input), "edit a.txt");
    let (shown, result) = run(input);
    assert_eq!(result, ToolResult::ok("done"));
    assert_eq!(shown, "@@ -1,2 +1,3 @@\n \u{feff}one\n-two\n+2\n+3\n");
    assert_eq!(read(&path), "\u{feff}one\r\n2\r\n3\r\n");
    // Once more: it is not there any more.
    let (_, result) = run(input);
    assert!(result.is_error);

    let make = r#"{"path":"b/c/d.txt","edits":[{"old":"","new":"x\n"}]}"#;
    assert_eq!(run(make).1, ToolResult::ok("created"));
    assert_eq!(read(&dir.0.join("b/c/d.txt")), "x\n");
    assert!(run(make).1.is_error, "nothing is written over");
    let nothing = r#"{"path":"b/empty","edits":[{"old":"","new":""}]}"#;
    assert_eq!(run(nothing), (String::new(), ToolResult::ok("created")));
    assert_eq!(read(&dir.0.join("b/empty")), "");
    let (_, none) = run(&make.replace("\"\"", "\"a\"").replace("d.txt", "e.txt"));
    assert!(none.is_error && !dir.0.join("b/c/e.txt").exists());
    // No directory called `~`.
    let home = r#"{"path":"~/x.txt","edits":[{"old":"","new":"x"}]}"#;
    assert!(run(home).1.is_error);
    dir.has(&["a.txt", "b"]);
    // Out of the directory, as in the shell.
    let up = r#"{"path":"../a.txt","edits":[{"old":"one","new":"1"}]}"#;
    let inner = Edit(Some(Arc::new(proto::Open {
        cwd: dir.0.join("b").to_str().expect("a name").into(),
        env: Vec::new(),
    })));
    let (_, result) = crate::shell::testing::run_in(&inner, up);
    assert_eq!(result, ToolResult::ok("done"));
    assert_eq!(read(&path), "\u{feff}1\r\n2\r\n3\r\n");
    dir.has(&["a.txt", "b"]);
}

#[test]
fn some_files_are_left_alone() {
    let dir = Dir::new("alone");
    let fails = |path: &Path, about: &str| {
        let before = std::fs::read(path).ok();
        let why = edit(path, &[change("a", "b")]).expect_err("it cannot be changed");
        assert!(why.contains(about), "{why}");
        assert_eq!(std::fs::read(path).ok(), before);
    };
    fails(&dir.file("latin", b"a\xe9"), "not UTF-8");
    fails(&dir.file("wide", b"\xff\xfea\0"), "not UTF-8");
    fails(&dir.0, "no file");
    fails(&dir.0.join("none"), "no such file");
    let large = dir.file("large", "a");
    let file = File::options()
        .write(true)
        .open(&large)
        .expect("it is there");
    file.set_len(LARGE + 1).expect("a hole");
    drop(file);
    let why = edit(&large, &[change("a", "b")]).expect_err("too large");
    assert!(why.contains("too large"), "{why}");

    // (Root may write to it all the same.)
    let kept = dir.file("kept", "a");
    let mut rights = kept.metadata().expect("it is there").permissions();
    rights.set_readonly(true);
    std::fs::set_permissions(&kept, rights.clone()).expect("ours");
    if File::options().write(true).open(&kept).is_err() {
        fails(&kept, "could not open it to change it");
    }
    #[expect(clippy::permissions_set_readonly_false, reason = "it is to go")]
    rights.set_readonly(false);
    std::fs::set_permissions(&kept, rights).expect("ours");
    dir.has(&["kept", "large", "latin", "wide"]);
}

#[test]
#[cfg(unix)]
fn rights_and_links_stay() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = Dir::new("links");
    let path = dir.file("script", "echo a\n");
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o750)).expect("ours");
    symlink("script", dir.0.join("link")).expect("a link");
    symlink("nowhere", dir.0.join("dead")).expect("a link");
    edit(&dir.0.join("link"), &[change("a", "b")]).expect("it can be changed");
    assert_eq!(read(&path), "echo b\n");
    assert_eq!(
        path.metadata().expect("it is there").permissions().mode() & 0o777,
        0o750
    );
    let link = dir.0.join("link").symlink_metadata().expect("it is there");
    assert!(link.is_symlink());
    let why = edit(&dir.0.join("dead"), &[change("", "b")]).expect_err("it leads nowhere");
    assert!(why.contains("leads nowhere"), "{why}");
    dir.has(&["dead", "link", "script"]);
}

/// Attributes and when it was made; that it changed shows.
#[test]
#[cfg(windows)]
fn attributes_stay() {
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    const HIDDEN: u32 = 2;
    let dir = Dir::new("attributes");
    let path = dir.0.join("hidden");
    let mut file = File::options();
    let mut file = (file
        .write(true)
        .create_new(true)
        .attributes(HIDDEN)
        .open(&path))
    .expect("it");
    file.write_all(b"a").expect("written");
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_hours(400_000);
    file.set_modified(old).expect("ours");
    drop(file);
    // A second stream of it, as downloads have.
    std::fs::write(dir.0.join("hidden:zone"), "far").expect("NTFS");
    let before = path.metadata().expect("it is there");
    edit(&path, &[change("a", "b")]).expect("it can be changed");
    let after = path.metadata().expect("it is there");
    assert_eq!(read(&path), "b");
    assert_eq!(read(&dir.0.join("hidden:zone")), "far");
    assert_eq!(after.file_attributes() & HIDDEN, HIDDEN);
    assert_eq!(after.creation_time(), before.creation_time());
    assert!(after.modified().expect("a time") > old);
    dir.has(&["hidden"]);
}

/// Side by side, none is lost.
#[test]
fn many_at_once() {
    let dir = Dir::new("many");
    let names: Vec<String> = (10..42).map(|n| format!("<{n}>\n")).collect();
    let path = dir.file("a", names.concat());
    std::thread::scope(|s| {
        for name in &names {
            let new = name.replace('<', "[");
            let path = &path;
            s.spawn(move || edit(path, &[change(name, &new)]).expect("it can be changed"));
        }
    });
    assert_eq!(read(&path), names.concat().replace('<', "["));
    dir.has(&["a"]);
}

/// What `diff` says, done to `text` (without its last line's ending: a diff
/// does not say whether there is one).
fn patched(text: &str, diff: &str) -> String {
    let mut out = Vec::new();
    let mut old = text.lines().enumerate();
    for line in diff.lines() {
        if let Some(head) = line.strip_prefix("@@ -") {
            let (at, rest) = head.split_once(',').expect("a line");
            let at: usize = at.parse().expect("a number");
            let count = rest.split(' ').next().expect("a count");
            let first = at - usize::from(count != "0");
            while old.clone().next().is_some_and(|(n, _)| n < first) {
                out.extend(old.next().map(|(_, line)| line));
            }
            continue;
        }
        let (mark, line) = line.split_at(1);
        if mark != "+" {
            assert_eq!(old.next().map(|(_, line)| line), Some(line), "{diff}");
        }
        if mark != "-" {
            out.push(line);
        }
    }
    out.extend(old.map(|(_, line)| line));
    out.join("\n")
}

/// For any text, and any pieces of it that do not meet: they are changed
/// and nothing else, and the diff says how.
#[test]
fn prop_only_that_changes() {
    const WORDS: [&str; 6] = ["a", "\n", "\r\n", "b\n", "\u{4e16}", "\n\n"];
    type Input = (Vec<u8>, Vec<(u8, u8, Vec<u8>)>);
    let words = |of: &[u8]| -> String {
        let word = |b: &u8| WORDS[usize::from(*b) % WORDS.len()];
        of.iter().map(word).collect()
    };
    bolero::check!()
        .with_type::<Input>()
        .for_each(|(file, pieces)| {
            // Each has a name of its own, so that it is there once.
            let mut parts = Vec::new();
            let mut changes = Vec::new();
            let mut rest = &file[..file.len().min(80)];
            for (n, (skip, take, new)) in pieces.iter().take(6).enumerate() {
                let (between, more) = rest.split_at(usize::from(*skip % 16).min(rest.len()));
                let (old, more) = more.split_at(usize::from(*take % 8).min(more.len()));
                rest = more;
                let old = format!("{n}{}", words(old));
                // Cut between `\r` and `\n` it would be another ending.
                parts.push((words(between), Some((old.clone(), words(new)))));
                changes.push(change(&old, &words(new)));
            }
            parts.push((words(rest), None));
            let mut before = String::new();
            for (between, piece) in &parts {
                before.push_str(between);
                before.push_str(piece.as_ref().map_or("", |(old, _)| old));
            }
            let first = before.find('\n');
            let mut after = String::new();
            for (between, piece) in &parts {
                after.push_str(between);
                let Some((_, new)) = piece else { continue };
                after.push_str(&match first {
                    None => new.clone(),
                    Some(at) if before[..at].ends_with('\r') => flat(new).replace('\n', "\r\n"),
                    Some(_) => flat(new).into_owned(),
                });
            }
            changes.reverse();
            if changes.is_empty() {
                return;
            }
            let (made, diff) = edited(&before, &changes).expect("each is there once");
            assert_eq!(made, after);
            let want: Vec<_> = after.lines().collect();
            assert_eq!(patched(&before, &diff), want.join("\n"), "{diff}");
        });
}

/// No text or change makes it panic, and what fails says why.
#[test]
fn prop_anything_is_answered() {
    type Input = (String, Vec<(String, String, bool)>);
    bolero::check!()
        .with_type::<Input>()
        .for_each(|(file, changes)| {
            let make = |(old, new, every): &(String, String, bool)| Change {
                all: Some(*every),
                ..change(old, new)
            };
            let mut changes: Vec<_> = changes.iter().map(make).collect();
            // (One that may be there.)
            let end = file.floor_char_boundary(file.len() / 2);
            changes.extend(
                file[..end]
                    .chars()
                    .last()
                    .map(|c| all(&c.to_string(), "\n")),
            );
            for change in changes.chunks(1).chain([&*changes]) {
                match edited(file, change) {
                    Ok((_, diff)) => assert!(diff.is_empty() || diff.starts_with("@@ -")),
                    Err(why) => assert_ne!(why, ""),
                }
            }
        });
}
