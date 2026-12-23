use std::fmt;
use std::io::{self, ErrorKind};
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::Duration;

use json::Encode;

use crate::back::Back;
use crate::disk::{Access, Disk, File, read_exact};
use crate::line::{self, Body, Entry, Header, Id, Origin, VERSION};

/// Bytes read at once when more follow.
const PIECE: usize = 64 << 10;
/// The last title is never further than this from the end: a list of
/// sessions reads no more of each.
const TAIL: u64 = 16 << 10;
/// Bytes of a title.
const TITLE: usize = 512;
/// Bytes the first line may have: a path of 4 KB, all of it escaped.
const FIRST: u64 = 32 << 10;

/// All sessions. See the crate docs.
#[derive(Clone)]
pub struct Store(Arc<dyn Disk>);

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Store")
    }
}

/// A session on disk, as a list shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Saved {
    /// Its name.
    pub id: Id,
    /// Where it runs.
    pub cwd: String,
    /// What it is called.
    pub title: Option<String>,
    /// When it last changed, since the Unix epoch.
    pub changed: Duration,
}

fn bad(why: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, why)
}

fn name(id: Id) -> String {
    format!("{id}.jsonl")
}

/// The first line of `file`.
fn header(file: &dyn File, size: u64) -> io::Result<Header<'static>> {
    let mut first = Vec::new();
    let mut want = 1 << 10;
    let end = loop {
        let have = first.len();
        first.resize(size.min(want) as usize, 0);
        read_exact(file, &mut first[have..], have as u64)?;
        if let Some(end) = memchr::memchr(b'\n', &first) {
            break end;
        }
        if want >= size.min(FIRST) {
            return Err(bad("not a session"));
        }
        want *= 4;
    };
    let text = str::from_utf8(&first[..end]).ok();
    let header: Option<Header<'_>> = text.and_then(|t| json::decode(t).ok());
    let header = header.ok_or_else(|| bad("not a session"))?;
    if header.version > VERSION {
        let why = "the session is from a newer version";
        return Err(io::Error::new(ErrorKind::Unsupported, why));
    }
    Ok(Header {
        cwd: header.cwd.into_owned().into(),
        ..header
    })
}

/// The last title in `file`, and where its line starts.
fn title(file: &dyn File, size: u64) -> io::Result<Option<(u64, String)>> {
    let mut lines = Back::new(file, size, TAIL as usize);
    lines.next()?;
    while let Some((at, line)) = lines.next()? {
        if at + TAIL < size {
            break;
        }
        if let Some(title) = line::title(line) {
            return Ok(Some((at, title.into_owned())));
        }
    }
    Ok(None)
}

impl Store {
    /// The sessions on `disk`.
    pub fn new(disk: Arc<dyn Disk>) -> Self {
        Self(disk)
    }

    /// Open session `id`, in whichever folder it is.
    fn find(&self, id: Id, access: Access) -> io::Result<Box<dyn File>> {
        let name = name(id);
        for folder in self.0.folders()? {
            match self.0.open(&folder, &name, access) {
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                found => return found,
            }
        }
        let why = format!("there is no session {id}");
        Err(io::Error::new(ErrorKind::NotFound, why))
    }

    /// The session whose name ends in `-name`, or is that.
    ///
    /// # Errors
    /// The disk's; [`ErrorKind::NotFound`].
    pub fn named(&self, name: &str) -> io::Result<Id> {
        for folder in self.0.folders()? {
            for (file, _) in self.0.files(&folder)? {
                let id = file.strip_suffix(".jsonl").and_then(|id| id.parse().ok());
                if let Some(id) = id
                    && (Id::short(id) == name || id.to_string() == name)
                {
                    return Ok(id);
                }
            }
        }
        let why = format!("there is no session {name}");
        Err(io::Error::new(ErrorKind::NotFound, why))
    }

    /// Begin a session in `cwd`; `from`: as a branch of another one, which
    /// goes on where that was at the entry. `now` is since the Unix epoch,
    /// `random` any number. (Do it when there is something to keep: the file
    /// is there from now on.)
    ///
    /// # Errors
    /// The disk's.
    pub fn create(
        &self,
        now: Duration,
        random: u32,
        cwd: &str,
        from: Option<Origin>,
    ) -> io::Result<Session> {
        let id = Id::new(now, random);
        let header = Header {
            version: VERSION,
            id,
            cwd: cwd.into(),
            at: line::millis(now),
            from,
        };
        let mut first = json::encode(&header);
        first.push('\n');
        if first.len() as u64 > FIRST {
            return Err(ErrorKind::InvalidFilename.into());
        }
        let file = self.0.open(&line::folder(cwd), &name(id), Access::Create)?;
        file.append(first.as_bytes(), 0)?;
        Ok(Session {
            id,
            path: self.0.path(&line::folder(cwd), &name(id)),
            cwd: cwd.to_owned(),
            file: file.into(),
            size: first.len() as u64,
            torn: false,
            last: 0,
            title: None,
        })
    }

    /// Go on with a session. What a crash left unfinished at its end is cut
    /// off.
    ///
    /// # Errors
    /// [`ErrorKind::ResourceBusy`]: somebody, maybe in another process, has it
    /// open; [`ErrorKind::NotFound`]; [`ErrorKind::InvalidData`]: that is no
    /// session; [`ErrorKind::Unsupported`]: it is from a newer version; or
    /// the disk's.
    pub fn open(&self, id: Id) -> io::Result<Session> {
        let file = self.find(id, Access::Write)?;
        let mut size = file.size()?;
        let cwd = header(&*file, size)?.cwd.into_owned();
        let mut lines = Back::new(&*file, size, TAIL as usize);
        let torn = lines.next()?.map_or(0, |(_, line)| line.len() as u64);
        let mut last = 0;
        while let Some((at, line)) = lines.next()? {
            if at == 0 {
                break;
            }
            if let Some(entry) = line::read(line) {
                last = entry.id;
                break;
            }
        }
        if torn > 0 {
            size -= torn;
            file.truncate(size)?;
        }
        let title = title(&*file, size)?;
        Ok(Session {
            id,
            path: self.0.path(&line::folder(&cwd), &name(id)),
            cwd,
            file: file.into(),
            size,
            torn: false,
            last,
            title,
        })
    }

    /// Give `each` the entries of session `id` that lead to `entry` (`None`:
    /// to its last one), the newest first, until it breaks or there are no
    /// more. Those of the session it is a branch of come after its own.
    /// (Each comes with the session it is in.) It may be open, here or
    /// elsewhere.
    ///
    /// An entry that is damaged is passed over: what followed it follows the
    /// line before.
    ///
    /// # Errors
    /// Those of [`open`](Self::open) but the first. [`ErrorKind::NotFound`]
    /// also if the other session is gone: `each` had all there is then.
    pub fn read(
        &self,
        id: Id,
        entry: Option<u64>,
        each: &mut dyn FnMut(Id, Entry<'_>) -> ControlFlow<()>,
    ) -> io::Result<()> {
        let (mut id, mut entry) = (id, entry);
        let mut seen = Vec::new();
        loop {
            seen.push(id);
            let file = self.find(id, Access::Read)?;
            let size = file.size()?;
            let header = header(&*file, size)?;
            if path(&*file, size, entry, &mut |e| each(id, e))?.is_break() {
                return Ok(());
            }
            let Some(from) = header.from else {
                return Ok(());
            };
            if seen.contains(&from.session) {
                return Err(bad("sessions that come from each other"));
            }
            (id, entry) = (from.session, Some(from.entry));
        }
    }

    /// The sessions that changed last, at most `limit`, the newest first:
    /// those in `cwd`, or all. Of each only the beginning and the end are
    /// read. What is no session is left out.
    ///
    /// # Errors
    /// The disk's.
    pub fn recent(&self, cwd: Option<&str>, limit: usize) -> io::Result<Vec<Saved>> {
        let folders = match cwd {
            Some(cwd) => vec![line::folder(cwd)],
            None => self.0.folders()?,
        };
        let mut files = Vec::new();
        for folder in &folders {
            for (name, changed) in self.0.files(folder)? {
                let id = name.strip_suffix(".jsonl").and_then(|id| id.parse().ok());
                if let Some(id) = id {
                    files.push((changed, id, folder));
                }
            }
        }
        files.sort_unstable_by(|a, b| b.cmp(a));
        let saved = |(changed, id, folder): (u64, Id, &String)| {
            let file = self.0.open(folder, &name(id), Access::Read).ok()?;
            let size = file.size().ok()?;
            let header = header(&*file, size).ok()?;
            Some(Saved {
                id,
                cwd: header.cwd.into_owned(),
                title: title(&*file, size).ok()?.map(|(_, title)| title),
                changed: Duration::from_nanos(changed),
            })
        };
        let saved = files.into_iter().filter_map(saved);
        let here = saved.filter(|s| cwd.is_none_or(|cwd| s.cwd == cwd));
        Ok(here.take(limit).collect())
    }
}

/// The entries of one file that lead to `entry`. Breaks if `each` does, or
/// if one of them follows nothing.
fn path(
    file: &dyn File,
    size: u64,
    entry: Option<u64>,
    each: &mut dyn FnMut(Entry<'_>) -> ControlFlow<()>,
) -> io::Result<ControlFlow<()>> {
    let mut lines = Back::new(file, size, PIECE);
    // Not finished, or not yet.
    lines.next()?;
    let mut want = entry.unwrap_or(u64::MAX);
    while want > 0
        && let Some((at, line)) = lines.next()?
        && at > 0
    {
        // (Numbers only grow. Is the one wanted damaged, the next is it.)
        if line::number(line).is_none_or(|id| id > want) {
            continue;
        }
        let Some(entry) = line::read(line) else {
            continue;
        };
        let parent = entry.parent;
        if each(entry).is_break() {
            return Ok(ControlFlow::Break(()));
        }
        match parent {
            Some(parent) => want = parent,
            None => return Ok(ControlFlow::Break(())),
        }
    }
    Ok(ControlFlow::Continue(()))
}

/// A session to add to. Nobody else can while it is there.
pub struct Session {
    id: Id,
    cwd: String,
    path: String,
    file: Arc<dyn File>,
    /// Of what is written whole.
    size: u64,
    /// There may be more in the file, of an entry that failed.
    torn: bool,
    /// The last entry's number (0: there is none).
    last: u64,
    /// And where its line starts.
    title: Option<(u64, String)>,
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Session {}", self.id)
    }
}

impl Session {
    /// Its name.
    pub fn id(&self) -> Id {
        self.id
    }

    /// Where it was started.
    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    /// Where it is, for people.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// What it is called.
    pub fn title(&self) -> Option<&str> {
        self.title.as_ref().map(|(_, title)| &**title)
    }

    /// The last entry, which the next one follows.
    pub fn last(&self) -> u64 {
        self.last
    }

    /// Add an entry; its number. It survives this process from here on, and
    /// a power cut after the next [`sync`](Self::sync). (A title is cut to
    /// 512 bytes.)
    ///
    /// # Errors
    /// The disk's: nothing was added, and it can be tried again. (If what
    /// was half done cannot be taken back either, and the process ends there,
    /// the entry may turn up after all.)
    pub fn append(&mut self, now: Duration, body: &Body<'_, &dyn Encode>) -> io::Result<u64> {
        self.write(now, Some(self.last), body)
    }

    /// Go on from an earlier entry (0: from the beginning, `None`: from
    /// nothing at all, as if the session were new). What came after it stays
    /// in the file.
    ///
    /// # Errors
    /// The disk's, or there is no such entry.
    pub fn rewind(&mut self, now: Duration, to: Option<u64>) -> io::Result<u64> {
        if to > Some(self.last) {
            return Err(ErrorKind::InvalidInput.into());
        }
        self.write(now, to, &Body::Head)
    }

    fn write(
        &mut self,
        now: Duration,
        parent: Option<u64>,
        body: &Body<'_, &dyn Encode>,
    ) -> io::Result<u64> {
        // (No room for this one and a title: somebody wrote that number.)
        let id = match self.last.checked_add(2) {
            Some(next) => next - 1,
            None => return Err(bad("the session has no numbers left")),
        };
        let mut last = id;
        let mut title = None;
        let mut text = if let Body::Title(new) = body {
            let new = &new[..new.floor_char_boundary(TITLE)];
            title = Some((self.size, new.to_owned()));
            line::write(id, parent, now, &Body::Title(new.into()))
        } else {
            line::write(id, parent, now, body)
        };
        // Said again before it is too far back for a list to find.
        let end = self.size + text.len() as u64;
        if let (None, Some((at, old))) = (&title, &self.title)
            && at + TAIL < end
        {
            last += 1;
            text += &line::write(last, Some(id), now, &Body::Title((&**old).into()));
            title = Some((end, old.clone()));
        }
        if self.torn {
            self.file.truncate(self.size)?;
            self.torn = false;
        }
        if let Err(e) = self.file.append(text.as_bytes(), self.size) {
            // (If this fails too, it is tried again before the next.)
            self.torn = self.file.truncate(self.size).is_err();
            return Err(e);
        }
        self.size += text.len() as u64;
        self.last = last;
        self.title = title.or(self.title.take());
        Ok(id)
    }

    /// What has everything written so far survive a power cut: call it on a
    /// thread that can wait (`rt::spawn_blocking(session.sync())`), when a
    /// turn ends. Until it is done, the session stays open.
    ///
    /// # Errors
    /// (Its:) the disk's; what was written since the last time may be lost.
    #[must_use = "it is what it returns that does it"]
    pub fn sync(&self) -> impl FnOnce() -> io::Result<()> + Send + 'static + use<> {
        let file = Arc::clone(&self.file);
        move || file.sync()
    }
}
