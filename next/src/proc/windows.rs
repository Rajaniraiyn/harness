use std::{
    cmp::Ordering,
    env,
    ffi::{OsStr, OsString, c_void},
    io,
    mem::size_of,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::ExitStatusExt,
    },
    path::{Path, PathBuf},
    process::ExitStatus,
    ptr::{self, null, null_mut},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    task::{Context, Poll, Waker},
};

use bytes::{Buf, Bytes};
use rt::{Qos, iocp::Io};
use windows_sys::Win32::{
    Foundation::{
        ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA, HANDLE, HANDLE_FLAG_INHERIT,
        INVALID_HANDLE_VALUE, SetHandleInformation,
    },
    Globalization::{CSTR_EQUAL, CSTR_LESS_THAN, CompareStringOrdinal},
    Storage::FileSystem::{
        CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ,
        FILE_GENERIC_WRITE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, PIPE_ACCESS_INBOUND,
        PIPE_ACCESS_OUTBOUND, ReadFile, WriteFile,
    },
    System::{
        Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent},
        IO::CancelIoEx,
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject, TerminateJobObject,
        },
        Pipes::{CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS, PeekNamedPipe},
        SystemInformation::{GetSystemDirectoryW, GetWindowsDirectoryW},
        Threading::{
            CREATE_NEW_PROCESS_GROUP, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
            DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess,
            InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, ResumeThread,
            STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute,
        },
    },
};

use super::{CHUNK, Command, Exit, Stdin, lock};

#[derive(Debug)]
pub(super) struct Process {
    job: OwnedHandle,
    _leader: OwnedHandle,
    id: u32,
}

impl Process {
    pub(super) fn id(&self) -> u32 {
        self.id
    }

    pub(super) fn kill(&self) -> io::Result<()> {
        // SAFETY: job is a live handle with terminate rights.
        check(unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) })
    }

    pub(super) fn terminate(&self) -> io::Result<()> {
        // SAFETY: id is the group ID returned by CreateProcessW.
        check(unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, self.id) })
    }
}

pub(super) fn spawn(command: &Command, exit: &Arc<Exit>) -> io::Result<(Process, Reader, Reader)> {
    let mut line = command_line(&command.program, &command.args)?;
    let edits = EnvBlock::edits(command)?;
    let program = resolve(&command.program, &edits, env::var_os("PATH").as_deref())?;
    if program
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd"))
    {
        // CreateProcessW runs a batch file through cmd.exe, which re-parses the command line
        // by rules the CRT quoting above does not follow: an argument could inject commands.
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "batch files are not supported: cmd.exe would re-parse the arguments",
        ));
    }
    let application = wide(program.as_os_str())?;
    let env = EnvBlock::new(command, edits)?;
    let cwd = command
        .cwd
        .as_ref()
        .map(|dir| wide(dir.as_os_str()))
        .transpose()?;

    let (parent_stdout, child_stdout) = pipe(Direction::Read)?;
    let (parent_stderr, child_stderr) = pipe(Direction::Read)?;
    let stdout = Reader::new(parent_stdout)?;
    let stderr = Reader::new(parent_stderr)?;
    let (input, child_stdin) = match &command.stdin {
        Stdin::Bytes(bytes) if !bytes.is_empty() => {
            let (parent, child) = pipe(Direction::Write)?;
            (Some((parent, bytes.clone())), child)
        }
        _ => (None, open_file(&[78, 85, 76, 0], FILE_GENERIC_READ)?),
    };

    let job = job()?;
    let handles = [
        child_stdin.as_raw_handle(),
        child_stdout.as_raw_handle(),
        child_stderr.as_raw_handle(),
    ];
    // Only now, right before the spawn, do the child's ends become inheritable: a concurrent
    // `bInheritHandles` spawn elsewhere in the process must not capture them earlier.
    for handle in handles {
        // SAFETY: handle is one of the live handles owned above.
        check(unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) })?;
    }
    let mut attributes = HandleList::new(&handles)?;
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    [
        startup.StartupInfo.hStdInput,
        startup.StartupInfo.hStdOutput,
        startup.StartupInfo.hStdError,
    ] = handles;
    startup.lpAttributeList = attributes.as_mut_ptr();
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: the application and optional cwd are terminated. line is mutable and
    // terminated, env is a double-NUL-terminated Unicode block (or null), and startup
    // describes exactly the three live inheritable handles in attributes.
    check(unsafe {
        CreateProcessW(
            application.as_ptr(),
            line.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_NEW_PROCESS_GROUP
                | CREATE_SUSPENDED
                | CREATE_UNICODE_ENVIRONMENT
                | EXTENDED_STARTUPINFO_PRESENT,
            env.as_ptr(),
            cwd.as_ref().map_or(null(), Vec::as_ptr),
            &raw const startup.StartupInfo,
            &raw mut info,
        )
    })?;
    drop(attributes);
    drop((child_stdin, child_stdout, child_stderr));
    // SAFETY: CreateProcessW succeeded and transferred ownership of both handles.
    let process = unsafe { OwnedHandle::from_raw_handle(info.hProcess) };
    // SAFETY: this separate handle is the new process's primary thread.
    let thread = unsafe { OwnedHandle::from_raw_handle(info.hThread) };
    // SAFETY: job and process are live and process has the required access rights.
    let assigned =
        unsafe { AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) };
    if let Err(error) = check(assigned) {
        // SAFETY: the still-suspended process belongs to this invocation.
        unsafe { TerminateProcess(process.as_raw_handle(), 1) };
        return Err(error);
    }

    // Once assigned, closing the job also rolls back any failure below.

    let exit = Arc::clone(exit);
    super::watch_exit(process.try_clone()?, move |process| {
        let mut code = 0;
        // SAFETY: the callback owns a live process handle; code is writable.
        let status = check(unsafe { GetExitCodeProcess(process.as_raw_handle(), &raw mut code) })
            .map(|()| ExitStatus::from_raw(code));
        exit.finish(status);
    })?;
    // SAFETY: thread is the live handle of the suspended primary thread.
    let resumed = unsafe { ResumeThread(thread.as_raw_handle()) };
    if resumed == u32::MAX {
        return Err(io::Error::last_os_error());
    }
    if let Some((handle, bytes)) = input {
        write_input(handle, bytes)?;
    }
    Ok((
        Process {
            job,
            _leader: process,
            id: info.dwProcessId,
        },
        stdout,
        stderr,
    ))
}

fn check(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn job() -> io::Result<OwnedHandle> {
    // SAFETY: null arguments request an unnamed job with default security.
    let raw = unsafe { CreateJobObjectW(null(), null()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the new job handle is owned by the caller.
    let job = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: limits is the correctly sized structure for this information class.
    check(unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            ptr::from_ref(&limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    })?;
    Ok(job)
}

struct HandleList(Vec<usize>);

impl HandleList {
    fn new(handles: &[HANDLE; 3]) -> io::Result<Self> {
        let mut size = 0;
        // SAFETY: the null list asks Windows for the required allocation size.
        unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &raw mut size) };
        let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
        // SAFETY: the backing allocation is pointer-aligned and at least size bytes.
        check(unsafe {
            InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), 1, 0, &raw mut size)
        })?;
        let mut list = Self(storage);
        // SAFETY: list was initialized; handles remains live through CreateProcessW.
        check(unsafe {
            UpdateProcThreadAttribute(
                list.as_mut_ptr(),
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                size_of::<[HANDLE; 3]>(),
                null_mut(),
                null(),
            )
        })?;
        Ok(list)
    }

    fn as_mut_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.0.as_mut_ptr().cast()
    }
}

impl Drop for HandleList {
    fn drop(&mut self) {
        // SAFETY: the list is initialized and its backing allocation is still live.
        unsafe { DeleteProcThreadAttributeList(self.as_mut_ptr()) };
    }
}

fn open_file(path: &[u16], access: u32) -> io::Result<OwnedHandle> {
    // SAFETY: path is terminated; null attributes make a private, non-inheritable handle.
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    own_file(handle)
}

fn own_file(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: the successful CreateFileW or CreateNamedPipeW returned an owned handle.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}

#[derive(Clone, Copy)]
enum Direction {
    Read,
    Write,
}

fn pipe(direction: Direction) -> io::Result<(OwnedHandle, OwnedHandle)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name: Vec<u16> = format!(
        r"\\.\pipe\harness-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Relaxed)
    )
    .encode_utf16()
    .chain([0])
    .collect();
    let (server_access, client_access) = match direction {
        Direction::Read => (PIPE_ACCESS_INBOUND, FILE_GENERIC_WRITE),
        Direction::Write => (PIPE_ACCESS_OUTBOUND, FILE_GENERIC_READ),
    };
    // SAFETY: name is terminated. A null attributes pointer keeps the server handle
    // private. One first instance makes a racing client cause open failure.
    let server = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            server_access | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_REJECT_REMOTE_CLIENTS,
            1,
            CHUNK as u32,
            CHUNK as u32,
            0,
            null(),
        )
    };
    let server = own_file(server)?;
    let client = open_file(&name, client_access)?;
    Ok((server, client))
}

type ReadIo = Io<OwnedHandle, ReadOp>;
struct ReadOp {
    _io: Arc<ReadIo>,
    data: Vec<u8>,
}

#[derive(Debug, Default)]
struct ReadSlot {
    result: Option<io::Result<Option<Bytes>>>,
    waker: Option<Waker>,
}

#[derive(Debug)]
pub(super) struct Reader {
    io: Arc<ReadIo>,
    slot: Arc<Mutex<ReadSlot>>,
    reading: bool,
}

impl Reader {
    fn new(handle: OwnedHandle) -> io::Result<Self> {
        let slot = Arc::new(Mutex::new(ReadSlot::default()));
        let signal = Arc::clone(&slot);
        let io = Io::new(
            handle,
            Qos::Default,
            move |completion: rt::iocp::Completion<ReadOp>| {
                let result = match completion.result {
                    Ok(len) => {
                        let mut data = completion.state.data;
                        // SAFETY: ReadFile initialized the reported prefix.
                        unsafe { data.set_len(len) };
                        Ok(Some(data.into()))
                    }
                    Err(error) => eof(error),
                };
                let waker = {
                    let mut slot = lock(&signal);
                    slot.result = Some(result);
                    slot.waker.take()
                };
                if let Some(waker) = waker {
                    waker.wake();
                }
            },
        )?;
        Ok(Self {
            io: Arc::new(io),
            slot,
            reading: false,
        })
    }

    pub(super) fn poll_read(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Option<Bytes>>> {
        let waker = cx.waker().clone();
        loop {
            let mut slot = lock(&self.slot);
            if let Some(result) = slot.result.take() {
                self.reading = false;
                if result
                    .as_ref()
                    .is_ok_and(|item| item.as_ref().is_some_and(Bytes::is_empty))
                {
                    // A zero-length write can complete a Windows named-pipe read.
                    continue;
                }
                return Poll::Ready(result);
            }
            let old = slot.waker.replace(waker.clone());
            drop(slot);
            drop(old);
            if self.reading {
                return Poll::Pending;
            }
            let handle = self.io.get().as_raw_handle();
            let mut available = 0;
            // SAFETY: the handle has read access; only available is requested and writable.
            if let Err(error) = check(unsafe {
                PeekNamedPipe(
                    handle,
                    null_mut(),
                    0,
                    null_mut(),
                    &raw mut available,
                    null_mut(),
                )
            }) {
                return Poll::Ready(eof(error));
            }
            let len = if available == 0 {
                4096
            } else {
                (available as usize).min(CHUNK)
            };
            let op = ReadOp {
                _io: Arc::clone(&self.io),
                data: Vec::with_capacity(len),
            };
            // SAFETY: the overlapped read borrows the operation's stable allocation.
            let submitted = unsafe {
                self.io.submit(op, |overlapped, state| {
                    start_read(handle, len, overlapped, state)
                })
            };
            if let Err(error) = submitted {
                return Poll::Ready(eof(error));
            }
            self.reading = true;
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let waker = lock(&self.slot).waker.take();
        drop(waker);
        if self.reading {
            // SAFETY: this handle is live and owned exclusively by this reader and its
            // completion. The in-flight operation keeps the IO object alive to completion.
            unsafe { CancelIoEx(self.io.get().as_raw_handle(), null()) };
        }
    }
}

fn start_read(
    handle: HANDLE,
    len: usize,
    overlapped: *mut windows_sys::Win32::System::IO::OVERLAPPED,
    state: &mut ReadOp,
) -> io::Result<()> {
    // SAFETY: state owns at least len writable bytes until the one completion.
    pending(unsafe {
        ReadFile(
            handle,
            state.data.as_mut_ptr(),
            len as u32,
            null_mut(),
            overlapped,
        )
    })
}

type WriteIo = Io<OwnedHandle, WriteOp>;
struct WriteOp {
    io: Arc<WriteIo>,
    bytes: Bytes,
}

fn write_input(handle: OwnedHandle, bytes: Bytes) -> io::Result<()> {
    let io = Io::new(
        handle,
        Qos::Default,
        |completion: rt::iocp::Completion<WriteOp>| {
            if let Ok(written) = completion.result
                && written != 0
            {
                let mut op = completion.state;
                op.bytes.advance(written);
                if !op.bytes.is_empty() {
                    let _ = write_more(op);
                }
            }
        },
    )?;
    match write_more(WriteOp {
        io: Arc::new(io),
        bytes,
    }) {
        Err(error) if closed(&error) => Ok(()),
        result => result,
    }
}

fn write_more(op: WriteOp) -> io::Result<()> {
    let io = Arc::clone(&op.io);
    let handle = io.get().as_raw_handle();
    // SAFETY: op owns the bytes until the one overlapped write completes.
    unsafe {
        io.submit(op, |overlapped, state| {
            start_write(handle, overlapped, state)
        })
    }
}

fn start_write(
    handle: HANDLE,
    overlapped: *mut windows_sys::Win32::System::IO::OVERLAPPED,
    state: &WriteOp,
) -> io::Result<()> {
    // SAFETY: the submitted WriteOp keeps this slice alive until completion.
    pending(unsafe {
        WriteFile(
            handle,
            state.bytes.as_ptr(),
            state.bytes.len().min(CHUNK) as u32,
            null_mut(),
            overlapped,
        )
    })
}

fn pending(result: i32) -> io::Result<()> {
    match check(result) {
        Err(error) if error.raw_os_error() == Some(ERROR_IO_PENDING as i32) => Ok(()),
        result => result,
    }
}

fn closed(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error().map(|code| code as u32),
        Some(ERROR_BROKEN_PIPE | ERROR_NO_DATA)
    )
}

fn eof(error: io::Error) -> io::Result<Option<Bytes>> {
    if closed(&error) { Ok(None) } else { Err(error) }
}

fn wide(s: &OsStr) -> io::Result<Vec<u16>> {
    let mut units: Vec<_> = s.encode_wide().collect();
    if units.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "embedded NUL"));
    }
    units.push(0);
    Ok(units)
}

fn command_line(program: &OsStr, args: &[OsString]) -> io::Result<Vec<u16>> {
    const QUOTE: u16 = b'"' as u16;
    const SLASH: u16 = b'\\' as u16;
    let mut line = vec![QUOTE];
    // The CRT parses argv[0] separately: quotes delimit it and backslashes are literal.
    let mut argv0 = wide(program)?;
    argv0.pop();
    if argv0.contains(&QUOTE) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "quote in executable name",
        ));
    }
    line.extend(argv0);
    line.push(QUOTE);
    for arg in args {
        let mut units = wide(arg)?;
        units.pop();
        line.push(u16::from(b' '));
        let quoted = units.is_empty()
            || units
                .iter()
                .any(|&c| c == u16::from(b' ') || c == u16::from(b'\t'));
        if quoted {
            line.push(QUOTE);
        }
        let mut slashes = 0;
        for unit in units {
            if unit == SLASH {
                slashes += 1;
            } else {
                let escapes = if unit == QUOTE {
                    2 * slashes + 1
                } else {
                    slashes
                };
                line.extend(std::iter::repeat_n(SLASH, escapes));
                line.push(unit);
                slashes = 0;
            }
        }
        line.extend(std::iter::repeat_n(
            SLASH,
            if quoted { slashes * 2 } else { slashes },
        ));
        if quoted {
            line.push(QUOTE);
        }
    }
    line.push(0);
    Ok(line)
}

/// A key and its value; `None` removes the key.
type Variable = (Vec<u16>, Option<Vec<u16>>);

struct EnvBlock(Vec<u16>);

impl EnvBlock {
    fn edits(command: &Command) -> io::Result<Vec<Variable>> {
        let mut vars = Vec::new();
        for (key, value) in &command.env {
            let mut key = wide(key)?;
            key.pop();
            if key.is_empty()
                || key.iter().skip(1).any(|&c| c == u16::from(b'='))
                || key == [u16::from(b'=')]
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid environment key",
                ));
            }
            let value = value.as_deref().map(wide).transpose()?;
            Self::insert(&mut vars, (key, value));
        }
        Ok(vars)
    }

    fn new(command: &Command, edits: Vec<Variable>) -> io::Result<Self> {
        if !command.env_clear && edits.is_empty() {
            return Ok(Self(Vec::new()));
        }
        let mut vars = Vec::new();
        if !command.env_clear {
            for (key, value) in env::vars_os() {
                Self::insert(
                    &mut vars,
                    (key.encode_wide().collect(), Some(wide(&value)?)),
                );
            }
        }
        for edit in edits {
            Self::insert(&mut vars, edit);
        }
        let mut block = Vec::new();
        for (key, value) in vars {
            let Some(value) = value else { continue };
            block.extend(key);
            block.push(u16::from(b'='));
            block.extend(value);
        }
        if block.is_empty() {
            block.push(0);
        }
        block.push(0);
        Ok(Self(block))
    }

    fn insert(vars: &mut Vec<Variable>, entry: Variable) {
        match vars.binary_search_by(|(key, _)| compare_keys(key, &entry.0)) {
            Ok(index) => vars[index] = entry,
            Err(index) => vars.insert(index, entry),
        }
    }

    fn as_ptr(&self) -> *const c_void {
        if self.0.is_empty() {
            null()
        } else {
            self.0.as_ptr().cast()
        }
    }
}

fn compare_keys(a: &[u16], b: &[u16]) -> Ordering {
    // SAFETY: each pointer is readable for its stated number of UTF-16 units.
    match unsafe { CompareStringOrdinal(a.as_ptr(), a.len() as i32, b.as_ptr(), b.len() as i32, 1) }
    {
        CSTR_LESS_THAN => Ordering::Less,
        CSTR_EQUAL => Ordering::Equal,
        _ => Ordering::Greater,
    }
}

/// Finds `program` the way `CreateProcessW` is meant to: the child's edited `PATH`, then the
/// executable's and the system directories, then the parent's `PATH` (`parent_path`).
fn resolve(
    program: &OsStr,
    edits: &[Variable],
    parent_path: Option<&OsStr>,
) -> io::Result<PathBuf> {
    let path = Path::new(program);
    if path.file_name().is_none()
        || program
            .as_encoded_bytes()
            .last()
            .is_some_and(|last| matches!(last, b'/' | b'\\'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "program has no file name",
        ));
    }
    let bin = if path.extension().is_none() {
        let mut bin = program.to_os_string();
        bin.push(".exe");
        PathBuf::from(bin)
    } else {
        path.to_owned()
    };
    if path.file_name() != Some(program) {
        return std::path::absolute(bin);
    }

    let path_key = [80, 65, 84, 72];
    let edited = edits.binary_search_by(|(key, _)| compare_keys(key, &path_key));
    if let Ok(index) = edited
        && let Some(value) = &edits[index].1
        && let Some(path) = search_path(&OsString::from_wide(&value[..value.len() - 1]), &bin)
    {
        return Ok(path);
    }
    let current = env::current_exe()?;
    let dirs = [
        current.parent().map(Path::to_path_buf),
        system_dir(GetSystemDirectoryW),
        system_dir(GetWindowsDirectoryW),
    ];
    if let Some(path) = dirs
        .into_iter()
        .flatten()
        .map(|dir| dir.join(&bin))
        .find(|path| path.is_file())
    {
        return Ok(path);
    }
    // The parent's PATH, unless the child's was removed.
    let removed = edited.is_ok_and(|index| edits[index].1.is_none());
    if !removed && let Some(path) = parent_path.and_then(|value| search_path(value, &bin)) {
        return Ok(path);
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "executable not found",
    ))
}

fn search_path(value: &OsStr, bin: &Path) -> Option<PathBuf> {
    env::split_paths(value)
        .filter(|path| !path.as_os_str().is_empty())
        .map(|dir| dir.join(bin))
        .find(|path| path.is_file())
        .and_then(|path| std::path::absolute(path).ok())
}

fn system_dir(get: unsafe extern "system" fn(*mut u16, u32) -> u32) -> Option<PathBuf> {
    let mut dir = [0; 260];
    // SAFETY: get is one of the Windows directory queries and dir is writable.
    let len = unsafe { get(dir.as_mut_ptr(), dir.len() as u32) } as usize;
    (len > 0 && len < dir.len()).then(|| PathBuf::from(OsString::from_wide(&dir[..len])))
}

#[cfg(test)]
mod tests {
    use super::{EnvBlock, Variable, resolve};
    use std::{
        ffi::{OsStr, OsString},
        fs,
        io::ErrorKind,
        path::PathBuf,
    };

    fn key(name: &str) -> Vec<u16> {
        name.encode_utf16().collect()
    }

    fn value(dir: &std::path::Path) -> Vec<u16> {
        let mut wide: Vec<u16> = dir.as_os_str().to_string_lossy().encode_utf16().collect();
        wide.push(0);
        wide
    }

    /// Two directories, the second holding `name.exe`.
    fn fixture(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("proc-resolve-{name}-{}", std::process::id()));
        let (empty, full) = (root.join("empty"), root.join("full"));
        fs::create_dir_all(&empty).expect("dir");
        fs::create_dir_all(&full).expect("dir");
        let exe = full.join(format!("{name}.exe"));
        fs::write(&exe, b"").expect("file");
        (empty, full, exe)
    }

    #[test]
    fn a_narrow_child_path_falls_back_to_the_parents() {
        let (empty, full, exe) = fixture("narrowpath");
        let edits: Vec<Variable> = vec![(key("Path"), Some(value(&empty)))];
        let found = resolve(OsStr::new("narrowpath"), &edits, Some(full.as_os_str()));
        assert_eq!(found.expect("found on the parent's PATH"), exe);
    }

    #[test]
    fn the_childs_path_wins_over_the_parents() {
        let (empty, full, exe) = fixture("childfirst");
        let edits: Vec<Variable> = vec![(key("PATH"), Some(value(&full)))];
        let found = resolve(OsStr::new("childfirst"), &edits, Some(empty.as_os_str()));
        assert_eq!(found.expect("found on the child's PATH"), exe);
    }

    #[test]
    fn a_removed_path_never_uses_the_parents() {
        let (_, full, _) = fixture("removedpath");
        let edits: Vec<Variable> = vec![(key("path"), None)];
        let err = resolve(OsStr::new("removedpath"), &edits, Some(full.as_os_str()))
            .expect_err("the parent's PATH is not searched");
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    #[test]
    fn set_remove_and_set_again_in_mixed_case_keeps_the_last_edit() {
        let (empty, full, exe) = fixture("mixedcase");
        let mut edits = Vec::new();
        EnvBlock::insert(&mut edits, (key("Path"), Some(value(&empty))));
        EnvBlock::insert(&mut edits, (key("PATH"), None));
        let parent = Some(full.as_os_str());
        assert!(resolve(OsStr::new("mixedcase"), &edits, parent).is_err());
        EnvBlock::insert(&mut edits, (key("pAtH"), Some(value(&full))));
        assert_eq!(edits.len(), 1);
        let found = resolve(
            OsStr::new("mixedcase"),
            &edits,
            Some(OsString::new().as_os_str()),
        );
        assert_eq!(found.expect("re-set PATH is searched"), exe);
    }
}
