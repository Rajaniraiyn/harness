//! Examples, mostly on real files.

use std::fs;
use std::io::{BufRead as _, ErrorKind, Write as _};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use llm::{Message, Part};

use crate::testing::Memory;
use crate::{Body, Id, Origin, Os, Session, Store};

const NOW: Duration = Duration::from_millis(1_766_484_000_016);

/// A directory of its own, gone at the end.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("harness-store-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn store(&self) -> Store {
        Store::new(Arc::new(Os::new(&self.0)))
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Every file below `dir`.
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.append(&mut files(&path));
        } else {
            found.push(path);
        }
    }
    found
}

fn say(session: &mut Session, text: &str) -> u64 {
    let message = Message::user(text);
    session.append(NOW, &Body::Message(&message)).unwrap()
}

/// The conversation up to `entry`, as the model would get it.
fn conversation(store: &Store, id: Id, entry: Option<u64>) -> Vec<String> {
    let mut said = Vec::new();
    let read = store.read(id, entry, &mut |_, entry| {
        let (message, more) = match entry.body {
            Some(Body::Message(m)) => (m, ControlFlow::Continue(())),
            Some(Body::Summary(m)) => (m, ControlFlow::Break(())),
            _ => return ControlFlow::Continue(()),
        };
        let Ok(Message::User(parts)) = message.decode() else {
            panic!("somebody else spoke");
        };
        let [Part::Text(text)] = &parts[..] else {
            panic!("not one text");
        };
        said.push(text.clone());
        more
    });
    read.unwrap();
    said.reverse();
    said
}

/// What is on disk today has to be read by every later version.
#[test]
fn format() {
    let disk = Memory::default();
    let store = Store::new(Arc::new(disk.clone()));
    let mut session = store.create(NOW, 7, "/home/u/a-b", None).unwrap();
    let id = session.id();
    session.append(NOW, &Body::Title("a \"b\"".into())).unwrap();
    let model = Body::Model {
        model: "anthropic/claude-opus-5-6".into(),
        effort: Some("high".into()),
    };
    session.append(NOW, &model).unwrap();
    say(&mut session, "hi\nthere");
    let summary = Message::user("sum");
    session.append(NOW, &Body::Summary(&summary)).unwrap();
    session.rewind(NOW, Some(3)).unwrap();
    session.rewind(NOW, None).unwrap();
    let origin = Origin {
        session: id,
        entry: 3,
    };
    let branch = store.create(NOW, 8, "/home/u/a/b", Some(origin)).unwrap();
    assert_eq!(id.to_string(), "019b4aa6bd10-00000007");
    assert_eq!(id.to_string().parse(), Ok(id));
    let [one, two] = &disk.files()[..] else {
        panic!("two files");
    };
    assert_eq!(one.0, "home-u-a-b-9337cb475a93fe7e");
    assert_eq!(two.0, "home-u-a-b-933ed3475a9a2ac4");
    assert_eq!(one.1, "019b4aa6bd10-00000007.jsonl");
    let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).unwrap();
    assert_eq!(
        text(&one.2),
        r#"{"type":"session","version":1,"id":"019b4aa6bd10-00000007","cwd":"/home/u/a-b","at":1766484000016}
{"type":"title","id":1,"parent":0,"at":1766484000016,"title":"a \"b\""}
{"type":"model","id":2,"parent":1,"at":1766484000016,"model":"anthropic/claude-opus-5-6","effort":"high"}
{"type":"message","id":3,"parent":2,"at":1766484000016,"message":{"role":"user","content":[{"type":"text","text":"hi\nthere"}]}}
{"type":"summary","id":4,"parent":3,"at":1766484000016,"message":{"role":"user","content":[{"type":"text","text":"sum"}]}}
{"type":"head","id":5,"parent":3,"at":1766484000016}
{"type":"head","id":6,"at":1766484000016}
"#
    );
    assert_eq!(
        text(&two.2),
        r#"{"type":"session","version":1,"id":"019b4aa6bd10-00000008","cwd":"/home/u/a/b","at":1766484000016,"from":{"session":"019b4aa6bd10-00000007","entry":3}}
"#
    );
    assert_eq!(conversation(&store, id, None), [""; 0]);
    assert_eq!(conversation(&store, id, Some(5)), ["hi\nthere"]);
    assert_eq!(conversation(&store, id, Some(4)), ["sum"]);
    assert_eq!(conversation(&store, branch.id(), None), ["hi\nthere"]);
}

#[test]
fn names() {
    for bad in [
        "",
        "-",
        "../../x",
        "019b4aa6bd10-0000000g",
        "19b4aa6bd10-00000007",
        "+19b4aa6bd10-00000007",
        "019B4AA6BD10-00000007",
        "019b4aa6bd10-00000007/",
    ] {
        assert!(bad.parse::<Id>().is_err(), "{bad}");
    }
    let folder = crate::line::folder;
    for (cwd, starts) in [
        ("/", ""),
        ("C:\\Users\\Jo\\p", "C-Users-Jo-p-"),
        ("/tmp/../.x/\u{e9}", "tmp-..-.x-"),
        ("../..", ""),
    ] {
        let name = folder(cwd);
        assert!(name.starts_with(starts), "{name}");
        assert!(!name.starts_with(['-', '.']), "{name}");
    }
    assert!(folder(&"/long".repeat(1000)).len() < 100);
    assert_ne!(folder("/a/b"), folder("/a-b"));
    assert_ne!(folder("/a/b"), folder("/A/b"));
}

/// Two ways on from the same entry, and the one last taken is the one.
#[test]
#[cfg_attr(miri, ignore = "calls Miri does not know")]
fn branches() {
    let dir = Dir::new("branches");
    let store = dir.store();
    let mut session = store.create(NOW, 1, "/p", None).unwrap();
    let id = session.id();
    let first = say(&mut session, "a");
    let other = say(&mut session, "b");
    session.rewind(NOW, Some(first)).unwrap();
    let newest = say(&mut session, "c");
    assert_eq!(conversation(&store, id, None), ["a", "c"]);
    assert_eq!(conversation(&store, id, Some(other)), ["a", "b"]);
    let wrong = session.rewind(NOW, Some(newest + 1)).unwrap_err();
    assert_eq!(wrong.kind(), ErrorKind::InvalidInput);

    // A session of its own from there, and from that one yet another.
    let from = |session: &Session, entry| Origin {
        session: session.id(),
        entry,
    };
    let origin = from(&session, other);
    let mut second = store.create(NOW, 2, "/q", Some(origin)).unwrap();
    let entry = say(&mut second, "d");
    let origin = from(&second, entry);
    let mut third = store.create(NOW, 3, "/p", Some(origin)).unwrap();
    say(&mut third, "e");
    say(&mut session, "f");
    assert_eq!(conversation(&store, third.id(), None), ["a", "b", "d", "e"]);
    third.rewind(NOW, Some(0)).unwrap();
    assert_eq!(conversation(&store, third.id(), None), ["a", "b", "d"]);
    third.rewind(NOW, None).unwrap();
    say(&mut third, "g");
    assert_eq!(conversation(&store, third.id(), None), ["g"]);

    // The first is gone: the rest is still told.
    fs::remove_file(
        files(&dir.0)
            .iter()
            .find(|f| f.ends_with(format!("{id}.jsonl")))
            .unwrap(),
    )
    .unwrap();
    let mut n = 0;
    let gone = store.read(second.id(), None, &mut |_, _| {
        n += 1;
        ControlFlow::Continue(())
    });
    assert_eq!((gone.unwrap_err().kind(), n), (ErrorKind::NotFound, 1));
}

/// A file cut off anywhere: all whole lines are there, and it goes on.
#[test]
#[cfg_attr(miri, ignore = "calls Miri does not know")]
fn torn_anywhere() {
    let dir = Dir::new("torn");
    let store = dir.store();
    let mut session = store.create(NOW, 1, "/p", None).unwrap();
    let id = session.id();
    session.append(NOW, &Body::Title("t".into())).unwrap();
    for text in ["one", "two \u{e9}\n", "three"] {
        say(&mut session, text);
    }
    drop(session);
    let file = &files(&dir.0)[0];
    let whole = fs::read(file).unwrap();
    let first = whole.iter().position(|&b| b == b'\n').unwrap() + 1;
    for cut in 0..=whole.len() {
        fs::write(file, &whole[..cut]).unwrap();
        if cut < first {
            assert_eq!(store.open(id).unwrap_err().kind(), ErrorKind::InvalidData);
            assert_eq!(fs::read(file).unwrap(), whole[..cut], "left alone");
            assert_eq!(store.recent(None, 9).unwrap(), []);
            continue;
        }
        let lines = whole[..cut].split(|&b| b == b'\n').count() - 1;
        let said = ["one", "two \u{e9}\n", "three"];
        let there = &said[..lines.saturating_sub(2)];
        // (Also while it is not repaired.)
        assert_eq!(conversation(&store, id, None), there);
        let mut session = store.open(id).unwrap();
        assert_eq!(session.last(), lines as u64 - 1);
        assert_eq!(session.title(), (lines > 1).then_some("t"));
        say(&mut session, "more");
        assert_eq!(conversation(&store, id, None), [there, &["more"]].concat());
        assert!(
            fs::read(file)
                .unwrap()
                .starts_with(&whole[..cut - cut_off(&whole[..cut])])
        );
    }
}

/// Bytes after the last line end.
fn cut_off(bytes: &[u8]) -> usize {
    bytes.iter().rev().take_while(|&&b| b != b'\n').count()
}

/// What is not understood is passed over, wherever it is.
#[test]
#[cfg_attr(miri, ignore = "calls Miri does not know")]
fn unknown_and_damaged() {
    let dir = Dir::new("unknown");
    let store = dir.store();
    let mut session = store.create(NOW, 1, "/p", None).unwrap();
    let id = session.id();
    say(&mut session, "a");
    drop(session);
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(&files(&dir.0)[0])
        .unwrap();
    for line in [
        &b"{\"type\":\"dream\",\"id\":2,\"parent\":1,\"at\":5,\"of\":[\"sheep\"]}\n"[..],
        b"{\"type\":\"message\",\"id\":3,\"parent\":2,\"message\":{\"role\":\"user\",\"mood\":1,\"content\":[{\"type\":\"text\",\"text\":\"b\"}]},\"new\":{}}\n",
        // Whoever followed this follows the line before.
        b"{\"type\":\"message\",\"id\":4,\"parent\":3,\"message\":\"\xff\xfe\"}\n",
        b"{\"type\":\"message\",\"id\":5,\"parent\":4,\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"c\"}]}}\n",
        b"\n",
        b"\0\0\0\0\0\0\0\n",
        b"\0\0\0",
    ] {
        file.write_all(line).unwrap();
    }
    assert_eq!(conversation(&store, id, None), ["a", "b", "c"]);
    let mut session = store.open(id).unwrap();
    assert_eq!(say(&mut session, "d"), 6);
    assert_eq!(conversation(&store, id, None), ["a", "b", "c", "d"]);
    let mut kinds = Vec::new();
    let all = store.read(id, None, &mut |_, e| {
        kinds.push((e.id, e.body.is_some()));
        ControlFlow::Continue(())
    });
    all.unwrap();
    assert_eq!(
        kinds,
        [(6, true), (5, true), (3, true), (2, false), (1, true)]
    );
}

#[test]
fn newer_version() {
    let disk = Memory::default();
    let store = Store::new(Arc::new(disk.clone()));
    let id = store.create(NOW, 1, "/p", None).unwrap().id();
    let (folder, name, bytes) = disk.files().remove(0);
    let text = String::from_utf8(bytes).unwrap();
    let newer = text.replace("\"version\":1", "\"version\":2,\"with\":[]");
    disk.put(&folder, &name, newer.into());
    let error = store.open(id).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unsupported);
    assert_eq!(store.recent(None, 9).unwrap(), []);
}

/// One reads and writes, others only read; also from another process, and
/// one that is killed leaves nothing locked.
#[test]
#[cfg_attr(miri, ignore = "calls Miri does not know")]
fn one_writer() {
    const HOLD: &str = "HARNESS_STORE_TEST_HOLD";
    if let Some(dir) = std::env::var_os(HOLD) {
        let store = Store::new(Arc::new(Os::new(Path::new(&dir))));
        let id = store.recent(None, 1).unwrap()[0].id;
        let mut session = store.open(id).unwrap();
        say(&mut session, "from there");
        println!("\nheld");
        // Until it is killed.
        std::thread::sleep(Duration::from_mins(1));
        return;
    }
    let dir = Dir::new("lock");
    let store = dir.store();
    let session = store.create(NOW, 1, "/p", None).unwrap();
    let id = session.id();
    let busy = |store: &Store| store.open(id).map(|_| ()).map_err(|e| e.kind());
    assert_eq!(busy(&store), Err(ErrorKind::ResourceBusy));
    drop(session);
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "tests::one_writer", "--nocapture"])
        .env(HOLD, &dir.0)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let out = std::io::BufReader::new(child.stdout.take().unwrap());
    let held = out.lines().any(|line| line.unwrap() == "held");
    let there = (busy(&store), conversation(&store, id, None));
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(held);
    assert_eq!(there.0, Err(ErrorKind::ResourceBusy));
    assert_eq!(there.1, ["from there"]);
    assert_eq!(busy(&store), Ok(()));
}

#[test]
#[cfg_attr(miri, ignore = "calls Miri does not know")]
fn lists() {
    let dir = Dir::new("lists");
    let store = dir.store();
    assert_eq!(store.recent(None, 9).unwrap(), []);
    let mut ids = Vec::new();
    for (n, cwd) in ["/p", "/q", "/p", "/p"].into_iter().enumerate() {
        let mut session = store.create(NOW, n as u32, cwd, None).unwrap();
        session
            .append(NOW, &Body::Title(format!("title {n}").into()))
            .unwrap();
        // Far more than a list reads.
        for _ in 0..3 * n {
            say(&mut session, &"x\n".repeat(9000));
        }
        session.sync()().unwrap();
        ids.push(session.id());
    }
    // Not sessions.
    let folder = files(&dir.0)[0].parent().unwrap().to_owned();
    fs::write(folder.join("notes.txt"), "x").unwrap();
    fs::write(folder.join("019b4aa6bd10-0000000f.jsonl"), "x").unwrap();
    // The newest first, by when they changed: here the other way round.
    for (n, id) in ids.iter().enumerate() {
        let all = files(&dir.0);
        let file = all.iter().find(|f| f.ends_with(format!("{id}.jsonl")));
        let file = fs::OpenOptions::new().append(true).open(file.unwrap());
        let time = std::time::UNIX_EPOCH + Duration::from_secs(100 - n as u64);
        file.unwrap().set_modified(time).unwrap();
    }
    let titles = |cwd, limit| -> Vec<String> {
        let list = store.recent(cwd, limit).unwrap();
        list.into_iter().map(|s| s.title.unwrap()).collect()
    };
    assert_eq!(titles(Some("/p"), 9), ["title 0", "title 2", "title 3"]);
    assert_eq!(titles(None, 2), ["title 0", "title 1"]);
    let first = &store.recent(None, 1).unwrap()[0];
    assert_eq!((first.id, &*first.cwd), (ids[0], "/p"));
    assert_eq!(first.changed, Duration::from_secs(100));
}

#[cfg(unix)]
#[test]
#[cfg_attr(miri, ignore = "calls Miri does not know")]
fn private() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let dir = Dir::new("private");
    let store = dir.store();
    let id = store.create(NOW, 1, "/p", None).unwrap().id();
    let file = files(&dir.0).remove(0);
    let folder = file.parent().unwrap();
    let sessions = folder.parent().unwrap();
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!([&file, folder, sessions].map(mode), [0o600, 0o700, 0o700]);

    // A link or a pipe in place of the file: neither followed nor waited for.
    let aside = dir.0.join("aside");
    fs::rename(&file, &aside).unwrap();
    symlink(&aside, &file).unwrap();
    assert!(store.open(id).is_err());
    assert_eq!(store.recent(None, 9).unwrap(), []);
    fs::remove_file(&file).unwrap();
    let fifo = rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR;
    #[cfg(target_os = "linux")]
    rustix::fs::mkfifoat(rustix::fs::CWD, &file, fifo).unwrap();
    #[cfg(not(target_os = "linux"))]
    let _ = fifo;
    assert!(
        store
            .read(id, None, &mut |_, _| ControlFlow::Continue(()))
            .is_err()
    );

    // Others could have put anything there.
    fs::set_permissions(sessions, fs::Permissions::from_mode(0o777)).unwrap();
    let open = store.open(id).unwrap_err();
    assert_eq!(open.kind(), ErrorKind::PermissionDenied);
}
