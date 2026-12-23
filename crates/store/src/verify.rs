//! Properties. The bolero harnesses only choose inputs.

use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::Duration;

use bolero::TypeGenerator;

use crate::back::Back;
use crate::disk::{Access, Disk as _};
use crate::testing::{Memory, Op};
use crate::{Body, Id, Session, Store};

/// The lines from the back are the lines from the front, however they fall
/// into pieces.
fn prop_back(bytes: &[u8], piece: usize) {
    let disk = Memory::default();
    disk.put("f", "n", bytes.to_vec());
    let file = disk.open("f", "n", Access::Read).unwrap();
    let mut lines = Back::new(&*file, bytes.len() as u64, piece);
    let mut end = bytes.len();
    for want in bytes.rsplit(|&b| b == b'\n') {
        let start = end - want.len();
        assert_eq!(lines.next().unwrap(), Some((start as u64, want)));
        end = start.saturating_sub(1);
    }
    assert_eq!(lines.next().unwrap(), None);
}

/// What happens to a session.
#[derive(Clone, Debug, TypeGenerator)]
pub(crate) enum Act {
    Say(String),
    /// This many bytes, more than is read at once.
    Long(u16),
    SumUp(String),
    Title(String),
    Rewind(u8),
    StartOver,
    /// Go on in a new session, which comes from this one's entry.
    Branch(u8),
    Sync,
    Reopen,
    /// Entries fail after so many bytes, and cutting that off may too.
    Fail(u8, bool),
    /// So many unsynced bytes stay.
    Crash(u16),
}

/// What should be there: for each entry of each session, its parent and what
/// it says.
#[derive(Default)]
struct Model {
    /// (The parent as in the file; the text, of a message.)
    entries: BTreeMap<(Id, u64), (Option<u64>, Option<String>)>,
    from: BTreeMap<Id, (Id, u64)>,
    titles: BTreeMap<Id, String>,
}

impl Model {
    fn path(&self, mut id: Id, entry: u64) -> Vec<String> {
        let (mut said, mut entry) = (Vec::new(), Some(entry));
        while let Some(at) = entry {
            if at > 0 {
                let (parent, text) = &self.entries[&(id, at)];
                said.extend(text.clone());
                entry = *parent;
            } else if let Some(&(session, at)) = self.from.get(&id) {
                (id, entry) = (session, Some(at));
            } else {
                break;
            }
        }
        said
    }
}

fn read(store: &Store, id: Id, entry: Option<u64>) -> Vec<String> {
    let mut said = Vec::new();
    let mut last = None;
    let read = store.read(id, entry, &mut |_, entry| {
        last = Some(entry.id);
        if let Some(Body::Message(m) | Body::Summary(m)) = entry.body {
            said.push(m.decode().unwrap());
        }
        ControlFlow::Continue(())
    });
    read.unwrap();
    said
}

/// Whatever is done to sessions, and whenever writing fails or the power
/// goes: what was synced is there, what is there is the beginning of what was
/// written, and it says who followed whom.
#[expect(clippy::too_many_lines, reason = "one arm for each act")]
fn prop_sessions(acts: &[Act]) {
    let disk = Memory::default();
    let store = Store::new(Arc::new(disk.clone()));
    let mut model = Model::default();
    let mut clock = 0;
    let mut begin = |from| {
        clock += 1;
        let (now, random) = (Duration::from_millis(clock), 1);
        store.create(now, random, "/a/b", from).unwrap()
    };
    let mut session: Session = begin(None);
    session.sync()().unwrap();
    // The last entry that is safe.
    let mut safe = 0;
    // One more may turn up whole: writing failed behind it, and so did
    // cutting it off.
    let mut extra = 0;
    for act in acts {
        let (now, before) = (Duration::from_secs(7), session.last());
        let (done, parent, text) = match act {
            Act::Say(text) => {
                let done = session.append(now, &Body::Message(text));
                (done, Some(before), Some(text.clone()))
            }
            Act::Long(n) => {
                let text = "\"ab\n".repeat(usize::from(*n));
                let done = session.append(now, &Body::Message(&text));
                (done, Some(before), Some(text))
            }
            Act::SumUp(text) => {
                let done = session.append(now, &Body::Summary(text));
                (done, Some(before), Some(text.clone()))
            }
            Act::Title(title) => {
                let done = session.append(now, &Body::Title(title.into()));
                if done.is_ok() {
                    let title = title[..title.floor_char_boundary(512)].to_owned();
                    model.titles.insert(session.id(), title);
                }
                (done, Some(before), None)
            }
            Act::Rewind(to) => {
                let to = Some(u64::from(*to) % (before + 1));
                (session.rewind(now, to), to, None)
            }
            Act::StartOver => (session.rewind(now, None), None, None),
            Act::Branch(at) => {
                session.sync()().unwrap_or_default();
                let origin = crate::Origin {
                    session: session.id(),
                    entry: u64::from(*at) % (before + 1),
                };
                disk.set_faults(|_| None);
                session.sync()().unwrap();
                session = begin(Some(origin));
                extra = 0;
                session.sync()().unwrap();
                let from = (origin.session, origin.entry);
                model.from.insert(session.id(), from);
                safe = 0;
                continue;
            }
            Act::Sync => {
                if session.sync()().is_ok() {
                    safe = before;
                }
                continue;
            }
            Act::Fail(after, more) => {
                let (after, more) = (usize::from(*after), *more);
                disk.set_faults(move |op| match op {
                    Op::Append(_) => Some(after),
                    Op::Truncate if more => Some(0),
                    _ => None,
                });
                continue;
            }
            Act::Reopen | Act::Crash(_) => {
                let id = session.id();
                if let Act::Crash(n) = act {
                    disk.crash(|unsynced| usize::from(*n) % (unsynced + 1));
                } else {
                    let busy = store.open(id).map(|_| ()).map_err(|e| e.kind());
                    assert_eq!(busy, Err(std::io::ErrorKind::ResourceBusy));
                    disk.set_faults(|_| None);
                }
                drop(session);
                session = store.open(id).unwrap();
                let last = session.last();
                assert!(
                    (safe..=before + extra).contains(&last),
                    "{safe} {last} {before}"
                );
                assert!(matches!(act, Act::Crash(_)) || last >= before);
                extra = 0;
                model.entries.retain(|&(s, at), _| s != id || at <= last);
                // (Which title a crash took is not tracked.)
                match session.title() {
                    Some(t) => model.titles.insert(id, t.to_owned()),
                    None => model.titles.remove(&id),
                };
                assert_eq!(read(&store, id, None), model.path(id, last));
                continue;
            }
        };
        let id = session.id();
        let last = session.last();
        if let Ok(entry) = done {
            assert_eq!(entry, before + 1);
            model.entries.insert((id, entry), (parent, text));
            // A title said again.
            assert!(last == entry || last == entry + 1);
            if last > entry {
                let again = (Some(entry), None);
                model.entries.insert((id, last), again);
            }
            extra = 0;
        } else {
            assert_eq!(last, before);
            model.entries.insert((id, before + 1), (parent, text));
            extra = 1;
        }
        // It is what others see at any time, but for what just failed.
        let want = model.path(id, last);
        assert_eq!(read(&store, id, Some(last)), want);
        let title = model.titles.get(&id).map(String::as_str);
        assert_eq!(session.title(), title);
        if done.is_ok() {
            let newest = &store.recent(Some("/a/b"), 1).unwrap()[0];
            assert_eq!((newest.id, newest.title.as_deref()), (id, title));
        }
    }
}

/// Any bytes behind a first line: no panic, and it can be gone on with.
fn prop_total(bytes: &[u8], tokens: bool) {
    const T: [&str; 16] = [
        "{\"type\":\"message\",\"id\":1,\"parent\":0,\"message\":1}",
        "{\"type\":\"head\",\"id\":2}",
        "{\"type\":\"new\",\"id\":3,\"parent\":9}",
        "{\"id\":4,\"type\":\"title\",\"title\":\"\\u0041\"}",
        "{\"type\":\"model\",\"id\":5,\"model\":\"m\"}",
        "{\"type\":\"message\",\"id\":18446744073709551615}",
        "\n",
        "\n",
        "\n",
        "{",
        "}",
        "\"id\":",
        "7",
        ",",
        "\0",
        "\"",
    ];
    let disk = Memory::default();
    let store = Store::new(Arc::new(disk.clone()));
    let session = store.create(Duration::ZERO, 0, "", None).unwrap();
    let id = session.id();
    drop(session);
    let (folder, name, mut all) = disk.files().remove(0);
    if tokens {
        all.extend(bytes.iter().flat_map(|b| T[usize::from(b & 15)].bytes()));
    } else {
        all.extend(bytes);
    }
    disk.put(&folder, &name, all);
    let count = || {
        let mut n = 0;
        let mut each = |_: crate::Id, _: crate::Entry<'_>| {
            n += 1;
            ControlFlow::Continue(())
        };
        store.read(id, None, &mut each).unwrap();
        n
    };
    let before = count();
    assert_eq!(store.recent(None, 9).unwrap().len(), 1);
    let mut session = store.open(id).unwrap();
    match session.append(Duration::ZERO, &Body::Message(&"x")) {
        Ok(_) => assert!(count() > before),
        // The last number there is was used.
        Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::InvalidData),
    }
}

mod tests {
    #[test]
    fn back() {
        bolero::check!()
            .with_type::<(Vec<u8>, u8)>()
            .for_each(|(bytes, piece)| {
                // (Line ends are rare among random bytes.)
                let bytes: Vec<u8> = bytes.iter().map(|b| b % 24).collect();
                super::prop_back(&bytes, usize::from(piece % 32) + 1);
            });
    }

    #[test]
    fn sessions() {
        let check = bolero::check!();
        // (Each is read back after every step.)
        #[cfg(miri)]
        let check = check.with_max_len(64);
        check
            .with_type::<Vec<super::Act>>()
            .for_each(|acts| super::prop_sessions(acts));
    }

    #[test]
    fn total() {
        bolero::check!()
            .with_type::<(Vec<u8>, bool)>()
            .for_each(|(bytes, tokens)| super::prop_total(bytes, *tokens));
    }
}
