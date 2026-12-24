//! Starting processes on Windows. A new one gets the handles it is meant to
//! have and no others (`std` gives it all that may be inherited), and is in
//! its job before it runs.

use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{AsRawHandle as _, BorrowedHandle, FromRawHandle as _, OwnedHandle};
use std::os::windows::process::ExitStatusExt as _;
use std::path::Path;
use std::process::ExitStatus;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, GetExitCodeProcess, INFINITE,
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_INFORMATION,
    PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    SetProcessInformation, UpdateProcThreadAttribute, WaitForSingleObject,
};

/// What to start.
#[derive(Debug)]
#[expect(clippy::exhaustive_structs, reason = "it is there to be filled in")]
pub struct Start<'a> {
    /// The file, with its directory: nothing is searched.
    pub program: &'a Path,
    /// All after the program on its command line, quoted as it reads that.
    pub arguments: &'a str,
    /// Where it runs, if not where this process does.
    pub cwd: Option<&'a Path>,
    /// Its variables, if not those of this process: `NAME=value` each, a
    /// zero after each and one after all.
    pub env: Option<&'a [u16]>,
    /// Its input.
    pub input: BorrowedHandle<'a>,
    /// Its output, errors too.
    pub output: Option<BorrowedHandle<'a>>,
    /// The job it is in.
    pub job: Option<BorrowedHandle<'a>>,
    /// `CREATE_…` and the like.
    pub flags: u32,
}

/// A process that was started. Dropping it lets it go on.
#[derive(Debug)]
pub struct Process {
    handle: OwnedHandle,
    id: u32,
}

/// Have a process run at full speed. On battery the system otherwise holds
/// back what has no window (slow cores at low clocks: a third of the speed),
/// and that somebody waits for this one it cannot know. New processes do not
/// inherit it.
pub fn hurry(process: BorrowedHandle<'_>) {
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: 0,
    };
    // SAFETY: the handle is open, and the size is that of what the class
    // calls for. (A system that does not know it holds nothing back.)
    let _ = unsafe {
        SetProcessInformation(
            process.as_raw_handle(),
            ProcessPowerThrottling,
            (&raw const state).cast(),
            size_of_val(&state) as u32,
        )
    };
}

/// [`hurry`], for this process.
pub fn hurry_up() {
    // SAFETY: only names this process.
    let this = unsafe { GetCurrentProcess() };
    // SAFETY: it is always open, and never closed.
    hurry(unsafe { BorrowedHandle::borrow_raw(this) });
}

fn check(done: i32) -> io::Result<()> {
    if done == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// With the zero at its end that says where that is.
fn ended(text: &OsStr) -> io::Result<Vec<u16>> {
    let mut wide: Vec<u16> = text.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    wide.push(0);
    Ok(wide)
}

/// What a process is started with beyond the usual.
struct Attributes([usize; 16]);

impl Attributes {
    /// Room for two.
    fn new() -> io::Result<Self> {
        let mut list = Self([0; 16]);
        let mut size = size_of_val(&list.0);
        // SAFETY: that much may be written.
        check(unsafe { InitializeProcThreadAttributeList(list.raw(), 2, 0, &raw mut size) })?;
        Ok(list)
    }

    fn raw(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.0.as_mut_ptr().cast()
    }

    /// `handles` have to stay where they are until the process is started.
    fn set(&mut self, what: u32, handles: &[HANDLE]) -> io::Result<()> {
        let (none, nowhere) = (std::ptr::null_mut(), std::ptr::null());
        let size = size_of_val(handles);
        // SAFETY: the list is one, and the handles are there.
        check(unsafe {
            UpdateProcThreadAttribute(
                self.raw(),
                0,
                what as usize,
                handles.as_ptr().cast(),
                size,
                none,
                nowhere,
            )
        })
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: the list is one, and not used again.
        unsafe { DeleteProcThreadAttributeList(self.raw()) };
    }
}

impl Start<'_> {
    /// Start it.
    ///
    /// # Errors
    /// The system does not, or a text has a zero in it.
    pub fn start(&self) -> io::Result<Process> {
        let program = ended(self.program.as_os_str())?;
        let mut line = std::ffi::OsString::from("\"");
        line.push(self.program);
        line.push("\" ");
        line.push(self.arguments);
        let mut line = ended(&line)?;
        let cwd = self.cwd.map(|cwd| ended(cwd.as_os_str())).transpose()?;

        let output = self.output.map_or_default(|h| h.as_raw_handle());
        let handles = [self.input.as_raw_handle(), output];
        let handles = &handles[..=usize::from(self.output.is_some())];
        for handle in handles {
            // (Others are not started with it: they are not told of it.)
            crate::sys::inherit_handle(*handle, true);
        }
        let job = self.job.map(|job| job.as_raw_handle());
        let mut attributes = Attributes::new()?;
        attributes.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, handles)?;
        if let Some(job) = &job {
            attributes.set(PROC_THREAD_ATTRIBUTE_JOB_LIST, std::slice::from_ref(job))?;
        }

        let mut info = STARTUPINFOEXW {
            lpAttributeList: attributes.raw(),
            ..STARTUPINFOEXW::default()
        };
        info.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        info.StartupInfo.hStdInput = handles[0];
        info.StartupInfo.hStdOutput = output;
        info.StartupInfo.hStdError = output;
        let mut made = PROCESS_INFORMATION::default();
        // SAFETY: the texts end with a zero, the environment with two; the
        // handles are open, and all of it outlives the call.
        check(unsafe {
            CreateProcessW(
                program.as_ptr(),
                line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
                self.flags | EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                self.env.map_or(std::ptr::null(), |env| env.as_ptr().cast()),
                cwd.as_ref().map_or(std::ptr::null(), Vec::as_ptr),
                (&raw const info).cast(),
                &raw mut made,
            )
        })?;
        // SAFETY: just made, and nobody else's.
        unsafe { CloseHandle(made.hThread) };
        Ok(Process {
            // SAFETY: as above.
            handle: unsafe { OwnedHandle::from_raw_handle(made.hProcess) },
            id: made.dwProcessId,
        })
    }
}

impl Process {
    /// What the system calls it.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Wait for its end.
    ///
    /// # Errors
    /// The system does not say.
    pub fn wait(&self) -> io::Result<ExitStatus> {
        let handle = self.handle.as_raw_handle();
        // SAFETY: the handle is open.
        if unsafe { WaitForSingleObject(handle, INFINITE) } != WAIT_OBJECT_0 {
            return Err(io::Error::last_os_error());
        }
        let mut code = 0;
        // SAFETY: the handle is open, and `code` written to.
        check(unsafe { GetExitCodeProcess(handle, &raw mut code) })?;
        Ok(ExitStatus::from_raw(code))
    }
}
