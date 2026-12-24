//! A server this project did not write, `emulate`, speaking both APIs
//! offline. (mise provides it to the tasks that need it.)

use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// What npm's launcher is called: a batch file on Windows, which has to be
/// named in full.
const PROGRAM: &str = if cfg!(windows) {
    "emulate.cmd"
} else {
    "emulate"
};
/// Generous: Node starts slowly on a busy machine.
const LIMIT: Duration = Duration::from_secs(30);

/// One `emulate` process, answering by its rules.
pub(crate) struct Server {
    child: Child,
    pub(crate) port: u16,
    /// Its files; the tests' own go there too.
    pub(crate) dir: PathBuf,
}

impl Server {
    /// With a seed file (YAML, or the JSON that YAML includes), put into `dir`.
    pub(crate) fn seeded(dir: PathBuf, seed: &str) -> Self {
        std::fs::create_dir_all(&dir).expect("a directory");
        let file = dir.join("seed.yaml");
        std::fs::write(&file, seed).expect("the rules");
        // Free now, and very likely still when the server asks for it.
        let port = TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr());
        let port = port.expect("a port").port();
        let child = Command::new(PROGRAM)
            .args(["start", "--service", "ai", "--port", &port.to_string()])
            .arg("--seed")
            .arg(&file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .expect("emulate, from `mise run e2e`");
        let mut server = Self { child, port, dir };
        let end = Instant::now() + LIMIT;
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            let gone = server.child.try_wait().expect("its status");
            assert!(gone.is_none(), "emulate ended: {gone:?}");
            assert!(Instant::now() < end, "emulate does not listen");
            std::thread::sleep(Duration::from_millis(20));
        }
        server
    }

    /// Point a command at it, with a key for both APIs.
    pub(crate) fn serve(&self, cmd: &mut Command) {
        let url = format!("http://127.0.0.1:{}", self.port);
        cmd.env("ANTHROPIC_API_KEY", "offline")
            .env("ANTHROPIC_BASE_URL", &url)
            .env("OPENAI_API_KEY", "offline")
            .env("OPENAI_BASE_URL", format!("{url}/v1"));
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // The child is the launcher there; the server is a child of its own.
        #[cfg(windows)]
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &self.child.id().to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
