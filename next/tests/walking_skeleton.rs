//! The Phase 0 walking skeleton, end to end on a real Windows console (SPEC §10.2 step 3):
//! keys typed into a fresh console reach `Term` → `Editor` → echo `Provider` → `Turn` →
//! `Term::print`, and Ctrl+D exits cleanly.
//!
//! The test starts `harness.exe` in its own console, attaches to that console, writes key
//! records into its input buffer and reads its screen back.

#![cfg(windows)]

use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr,
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Foundation::{GENERIC_READ, GENERIC_WRITE, WAIT_OBJECT_0},
    Storage::FileSystem::{CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING},
    System::{
        Console::{
            AttachConsole, CONSOLE_SCREEN_BUFFER_INFO, COORD, FreeConsole,
            GetConsoleScreenBufferInfo, INPUT_RECORD, KEY_EVENT, LEFT_CTRL_PRESSED,
            ReadConsoleOutputCharacterW, WriteConsoleInputW,
        },
        Threading::{
            CREATE_NEW_CONSOLE, CreateProcessW, GetExitCodeProcess, PROCESS_INFORMATION,
            STARTF_USESHOWWINDOW, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
        },
    },
};

const DEADLINE: Duration = Duration::from_secs(20);

#[test]
fn typed_prompt_is_echoed_by_the_turn() {
    let child = spawn_in_new_console(env!("CARGO_BIN_EXE_harness"));
    let console = Console::attach(&child);

    console.type_text("hi there\r");
    // The prompt line `> hi there` is printed by the CLI, and the echo provider's answer
    // `hi there` by the turn: the second occurrence proves the turn ran.
    let screen = console.wait_for(|screen| screen.matches("hi there").count() >= 2);
    assert!(
        screen.contains("> hi there"),
        "submitted prompt printed above the frame:\n{screen}"
    );

    console.key('\u{4}', 'D', LEFT_CTRL_PRESSED); // Ctrl+D on an empty draft
    assert_eq!(child.wait_exit(), 0, "Ctrl+D exits cleanly");
}

struct Child {
    process: OwnedHandle,
    pid: u32,
}

impl Child {
    fn wait_exit(&self) -> u32 {
        let ms = DEADLINE.as_millis() as u32;
        // SAFETY: a live process handle.
        let waited = unsafe { WaitForSingleObject(self.process.as_raw_handle(), ms) };
        assert_eq!(waited, WAIT_OBJECT_0, "harness did not exit");
        let mut code = 0;
        // SAFETY: a live process handle and a valid out pointer.
        let ok = unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &raw mut code) };
        assert_ne!(ok, 0, "GetExitCodeProcess");
        code
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        // A no-op after a clean exit; kills a hung child after a failed assertion.
        // SAFETY: a live process handle.
        unsafe { TerminateProcess(self.process.as_raw_handle(), 1) };
    }
}

/// `CreateProcessW` with `CREATE_NEW_CONSOLE` and no std handles, so the child's stdin
/// and stdout are its own console (std's `Command` always passes pipes or files).
fn spawn_in_new_console(exe: &str) -> Child {
    let mut command: Vec<u16> = format!("\"{exe}\"").encode_utf16().chain([0]).collect();
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESHOWWINDOW,
        wShowWindow: 7, // SW_SHOWMINNOACTIVE: no focus stolen
        ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: a mutable NUL-terminated command line and valid in / out structs.
    let ok = unsafe {
        CreateProcessW(
            ptr::null(),
            command.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            CREATE_NEW_CONSOLE,
            ptr::null(),
            ptr::null(),
            &raw const startup,
            &raw mut info,
        )
    };
    assert_ne!(ok, 0, "CreateProcessW: {}", std::io::Error::last_os_error());
    // SAFETY: CreateProcessW returned these handles to us.
    drop(unsafe { OwnedHandle::from_raw_handle(info.hThread) });
    // SAFETY: as above.
    let process = unsafe { OwnedHandle::from_raw_handle(info.hProcess) };
    Child {
        process,
        pid: info.dwProcessId,
    }
}

/// This test process attached to the child's console.
struct Console {
    input: OwnedHandle,
    output: OwnedHandle,
}

impl Console {
    fn attach(child: &Child) -> Console {
        let start = Instant::now();
        // SAFETY: plain calls; this test binary has one test, so moving the process to
        // another console affects nothing else.
        unsafe { FreeConsole() };
        // The child's console exists once its process starts; retry until then.
        // SAFETY: as above.
        while unsafe { AttachConsole(child.pid) } == 0 {
            assert!(
                start.elapsed() < DEADLINE,
                "AttachConsole: {}",
                std::io::Error::last_os_error()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        Console {
            input: open("CONIN$"),
            output: open("CONOUT$"),
        }
    }

    fn type_text(&self, text: &str) {
        for c in text.chars() {
            let vk = c.to_ascii_uppercase(); // VK_RETURN is CR
            self.key(c, vk, 0);
        }
    }

    fn key(&self, c: char, vk: char, state: u32) {
        let records = [true, false].map(|down| {
            let mut record = INPUT_RECORD {
                EventType: KEY_EVENT as u16,
                ..Default::default()
            };
            record.Event.KeyEvent.bKeyDown = down.into();
            record.Event.KeyEvent.wRepeatCount = 1;
            record.Event.KeyEvent.wVirtualKeyCode = vk as u16;
            record.Event.KeyEvent.uChar.UnicodeChar = c as u16;
            record.Event.KeyEvent.dwControlKeyState = state;
            record
        });
        let mut written = 0;
        // SAFETY: a console input handle and a valid record array.
        let ok = unsafe {
            WriteConsoleInputW(
                self.input.as_raw_handle(),
                records.as_ptr(),
                2,
                &raw mut written,
            )
        };
        assert_ne!(
            ok,
            0,
            "WriteConsoleInputW: {}",
            std::io::Error::last_os_error()
        );
    }

    fn screen(&self) -> String {
        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        // SAFETY: a console output handle and a valid out struct.
        unsafe { GetConsoleScreenBufferInfo(self.output.as_raw_handle(), &raw mut info) };
        let width = info.dwSize.X.max(1) as usize;
        let rows = (info.dwCursorPosition.Y as usize + 1).min(info.dwSize.Y as usize);
        let mut cells = vec![0u16; width * rows];
        let mut read = 0;
        // SAFETY: the buffer holds `cells.len()` UTF-16 units.
        unsafe {
            ReadConsoleOutputCharacterW(
                self.output.as_raw_handle(),
                cells.as_mut_ptr(),
                cells.len() as u32,
                COORD { X: 0, Y: 0 },
                &raw mut read,
            )
        };
        cells.truncate(read as usize);
        cells
            .chunks(width)
            .map(|row| String::from_utf16_lossy(row).trim_end().to_owned())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn wait_for(&self, done: impl Fn(&str) -> bool) -> String {
        let start = Instant::now();
        loop {
            let screen = self.screen();
            if done(&screen) {
                return screen;
            }
            assert!(
                start.elapsed() < DEADLINE,
                "timed out; the screen was:\n{screen}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn open(name: &str) -> OwnedHandle {
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    // SAFETY: a NUL-terminated name; the console devices take these flags.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };
    assert_ne!(
        handle as isize,
        -1,
        "open {name}: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: a fresh handle we own.
    unsafe { OwnedHandle::from_raw_handle(handle) }
}
