use std::io::{Read as _, Write};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, PtySize, native_pty_system};

pub(super) fn run(args: &bench::Args) {
    let remote = args.flavor == "cli-openai";
    let case = args.scenario.as_str();
    let Some(bin) = std::env::args_os().nth(7) else {
        bench::unsupported("pass --harness with the CLI executable");
    };
    let started_at = bench::agent::epoch_us();
    let start = Instant::now();
    let size = PtySize {
        rows: 24,
        cols: 100,
        pixel_width: 0,
        pixel_height: 0,
    };
    let pair = native_pty_system()
        .openpty(size)
        .expect("open pseudoterminal");
    let mut command = CommandBuilder::new(bin);
    if remote {
        let profile = match case {
            "agent_soak" => "/soak/v1",
            "agent_loaded" => "/interactive/v1",
            _ => "/v1",
        };
        command.args([
            "--model",
            "openai:bench-1",
            "--base",
            &format!("{}{profile}", args.arg),
        ]);
    } else {
        command.args(["--model", "echo"]);
    }
    command.env("TERM", "xterm-256color");
    let mut child = pair
        .slave
        .spawn_command(command)
        .expect("start CLI in pseudoterminal");
    drop(pair.slave);
    if let Some(pid) = child.process_id() {
        println!("pid {pid}");
    }
    let input = Arc::new(Mutex::new(
        pair.master.take_writer().expect("terminal writer"),
    ));
    let replies = Arc::clone(&input);
    let mut reader = pair.master.try_clone_reader().expect("terminal reader");
    let (send, output) = mpsc::channel();
    let pump = std::thread::spawn(move || {
        let mut buffer = [0; 4096];
        let mut screen = vt100::Parser::new_with_callbacks(
            size.rows.try_into().expect("terminal rows"),
            size.cols.try_into().expect("terminal columns"),
            0,
            CursorReports::default(),
        );
        while let Ok(n) = reader.read(&mut buffer) {
            if n == 0 {
                break;
            }
            let received = bench::agent::epoch_us();
            screen.process(&buffer[..n]);
            let reports = &mut screen.callbacks_mut().pending;
            if !reports.is_empty() {
                let mut writer = replies.lock().expect("terminal writer lock");
                let _ = writer.write_all(reports).and_then(|()| writer.flush());
                reports.clear();
            }
            // ConPTY can flush output as it closes. Keep draining after the
            // benchmark stops waiting on the receiver.
            let _ = send.send((buffer[..n].to_vec(), received));
        }
    });
    let mut terminal = Terminal {
        input: &input,
        output,
        unconsumed: Vec::new(),
        start,
        remote,
        stamps: Stamps {
            started_at,
            pending: Vec::new(),
            lag: Vec::new(),
        },
    };
    let result = terminal.wait(b"> ").and_then(|()| {
        bench::report("cli_start_ms", start.elapsed().as_secs_f64() * 1000.0);
        match case {
            "console_loaded" | "agent_loaded" => loaded(&mut terminal, case),
            "agent" | "agent_idle" | "agent_soak" => session(case, &mut terminal),
            other => Err(format!("unsupported CLI case {other}")),
        }
    });
    // Closing the helper always reaps its CLI, even when a paint or a turn timed out.
    let _ = terminal.send(b"\x04");
    drop(terminal);
    let _ = child.kill();
    child.wait().expect("reap CLI");
    drop(input);
    drop(pair.master);
    pump.join().expect("terminal reader");
    result.expect("CLI benchmark");
}

#[derive(Default)]
struct CursorReports {
    pending: Vec<u8>,
}

impl vt100::Callbacks for CursorReports {
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        first: Option<u8>,
        second: Option<u8>,
        params: &[&[u16]],
        command: char,
    ) {
        if (first, second, params, command) == (None, None, &[&[6][..]], 'n') {
            let (row, col) = screen.cursor_position();
            let col = (col + 1).min(screen.size().1.get());
            write!(self.pending, "\x1b[{};{col}R", row + 1).expect("write to vector");
        }
    }
}

#[derive(Clone, Copy)]
enum Input {
    Draft,
    Submit,
}

struct Terminal<'a> {
    input: &'a Mutex<Box<dyn Write + Send>>,
    output: mpsc::Receiver<(Vec<u8>, u64)>,
    start: Instant,
    unconsumed: Vec<u8>,
    remote: bool,
    stamps: Stamps,
}

impl Terminal<'_> {
    fn send(&mut self, bytes: &[u8]) -> Result<(), String> {
        let mut writer = self.input.lock().expect("terminal writer lock");
        writer
            .write_all(bytes)
            .and_then(|()| writer.flush())
            .map_err(|e| e.to_string())
    }

    fn wait(&mut self, needle: &[u8]) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(offset) = memchr::memmem::find(&self.unconsumed, needle) {
                self.unconsumed.drain(..offset + needle.len());
                return Ok(());
            }
            if self.unconsumed.len() > 64 * 1024 {
                self.unconsumed
                    .drain(..self.unconsumed.len() - needle.len());
            }
            match self
                .output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok((bytes, received)) => {
                    if self.remote {
                        self.stamps.observe(&bytes, received);
                    }
                    self.unconsumed.extend(bytes);
                }
                Err(error) => {
                    return Err(format!(
                        "{error} waiting for terminal text {:?}",
                        String::from_utf8_lossy(needle)
                    ));
                }
            }
        }
    }

    fn finish(&mut self) -> Result<(), String> {
        self.wait(b"\x1b]133;D;0")
    }

    fn start_stream(&mut self) -> Result<(), String> {
        self.send(b"beginstream\r")?;
        self.wait(b"stamp:")
    }

    fn turn(&mut self, index: usize, input: Input) -> Result<u64, String> {
        let text = format!("benchmark{index:06}");
        let started = Instant::now();
        self.send(text.as_bytes())?;
        self.wait(text.as_bytes())?;
        let latency = bench::ns_since(started) / 1000;
        if matches!(input, Input::Submit) {
            self.send(b"\r")?;
            if self.remote {
                self.wait(b"stamp:")?;
            } else {
                self.wait(text.as_bytes())?;
            }
            if index == 0 {
                bench::report("cold_epoch_us", bench::agent::epoch_us() as f64);
                bench::report("cold_main_ms", self.start.elapsed().as_secs_f64() * 1000.0);
                bench::agent::sample("first");
            }
            if self.remote {
                self.finish()?;
            }
        } else {
            // Remove the draft between independent keystroke trials.
            for _ in 0..text.len() {
                self.send(b"\x7f")?;
            }
        }
        Ok(latency)
    }
}

struct Stamps {
    started_at: u64,
    pending: Vec<u8>,
    lag: Vec<u64>,
}

impl Stamps {
    fn observe(&mut self, bytes: &[u8], received: u64) {
        const PREFIX: &[u8] = b"stamp:";
        self.pending.extend_from_slice(bytes);
        let mut start = 0;
        while let Some(at) = memchr::memmem::find(&self.pending[start..], PREFIX) {
            start += at;
            let tail = &self.pending[start + PREFIX.len()..];
            let Some(end) = tail.iter().position(|byte| !byte.is_ascii_digit()) else {
                self.pending.drain(..start);
                return;
            };
            // ConPTY can interrupt a painted stamp with cursor motion at a
            // wrap. Only the fixture's complete, space-terminated stamp counts.
            if tail[end] == b' '
                && let Ok(text) = std::str::from_utf8(&tail[..end])
                && let Ok(stamp) = text.parse::<u64>()
                && (self.started_at..=received).contains(&stamp)
            {
                self.lag.push(received - stamp);
            }
            start += PREFIX.len() + end;
        }
        let keep = (self.pending.len() - start).min(PREFIX.len() - 1);
        self.pending.drain(..self.pending.len() - keep);
    }

    fn report(&mut self) -> Result<(), String> {
        if self.lag.is_empty() {
            return Err("terminal painted no complete fixture timestamps".into());
        }
        bench::report("lag_samples", self.lag.len() as f64);
        bench::percentiles("lag_us", &mut self.lag);
        Ok(())
    }
}

fn session(case: &str, terminal: &mut Terminal<'_>) -> Result<(), String> {
    use bench::agent::{idle_window, mark, soak_turns};
    let start = Instant::now();
    if case == "agent_soak" {
        let turns = soak_turns();
        for i in 0..turns {
            if i % 10 == 0 {
                mark(&format!("soak_{i}"));
            }
            terminal.turn(i, Input::Submit)?;
        }
        mark(&format!("soak_{turns}"));
        bench::report("soak_wall_s", start.elapsed().as_secs_f64());
        bench::report("soak_fail", 0.0);
        return Ok(());
    }
    terminal.turn(0, Input::Submit)?;
    mark("cold");
    mark("idle_start");
    std::thread::sleep(idle_window());
    mark("idle_end");
    if case == "agent" {
        for (i, phase) in ["turn", "warm", "mixed"].into_iter().enumerate() {
            mark(&format!("{phase}_start"));
            terminal.turn(i + 1, Input::Submit)?;
            if phase == "warm" {
                terminal.turn(4, Input::Submit)?;
            }
            mark(&format!("{phase}_end"));
        }
        mark("stale");
        terminal.turn(5, Input::Submit)?;
        mark("end");
    }
    if terminal.remote {
        terminal.stamps.report()?;
    }
    Ok(())
}

fn loaded(terminal: &mut Terminal<'_>, case: &str) -> Result<(), String> {
    bench::with_load(16, || {
        let mut latencies = Vec::new();
        for i in 0..bench::scale(256, bench::child_arg(4, 1.0)) {
            if terminal.remote && case == "agent_loaded" {
                terminal.start_stream()?;
            }
            latencies.push(terminal.turn(i, Input::Draft)?);
            if terminal.remote && case == "agent_loaded" {
                terminal.finish()?;
            }
        }
        bench::percentiles("key_paint_us", &mut latencies);
        if terminal.remote && case == "agent_loaded" {
            terminal.stamps.report()?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::{CursorReports, Stamps};

    #[test]
    fn cursor_reply_uses_position_when_split_query_finishes() {
        let mut terminal = vt100::Parser::new_with_callbacks(
            vt100::Parser::DEFAULT_ROWS,
            vt100::Parser::DEFAULT_COLS,
            0,
            CursorReports::default(),
        );
        terminal.process(b"abc\r\nxy\x1b[");
        assert!(terminal.callbacks().pending.is_empty());
        terminal.process(b"6n\x1b[5;7H\x1b[6n");
        assert_eq!(terminal.callbacks().pending, b"\x1b[2;3R\x1b[5;7R");
    }

    #[test]
    fn lag_requires_a_complete_stamp_from_this_session() {
        let mut stamps = Stamps {
            started_at: 1_000,
            pending: Vec::new(),
            lag: Vec::new(),
        };
        stamps.observe(b"stamp:10\x1b[2;1H20 stamp:99 stamp:20 stamp:10", 1_100);
        stamps.observe(b"20 ", 1_120);
        assert_eq!(stamps.lag, [100]);
    }
}
