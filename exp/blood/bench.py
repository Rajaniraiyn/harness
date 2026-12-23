"""Measures harness binaries the same way: python3 -I bench.py BINARY...

Local only: the "provider" is a server in here. Times are in ms unless they say otherwise; the
median of several runs. Memory and CPU count every process of a session, so the hub as well.
"""
import fcntl, http.server, json, os, pty, re, select, shutil, signal, statistics, struct, subprocess, sys, tempfile, termios, threading, time

MB = 1 << 20
TICK = os.sysconf("SC_CLK_TCK")
WORDS = "The quick brown fox jumps over the lazy dog and runs away, "


def sse(kind, **more):
    return f"event: {kind}\ndata: {json.dumps({'type': kind, **more})}\n\n".encode()


def reply(deltas):
    """A reply of so many pieces of 60 characters, a line of 240; THE-END is its last word."""
    out = [sse("message_start", message={"id": "m", "type": "message", "role": "assistant", "model": "claude-opus-5-6", "content": [], "usage": {"input_tokens": 9, "output_tokens": 1}}),
           sse("content_block_start", index=0, content_block={"type": "text", "text": ""})]
    pieces = [sse("content_block_delta", index=0, delta={"type": "text_delta", "text": WORDS + ("\n" if i == 3 else "")}) for i in range(4)]
    out.append(b"".join(pieces) * (deltas // 4))
    out += [sse("content_block_delta", index=0, delta={"type": "text_delta", "text": "THE-END"}), sse("content_block_stop", index=0),
            sse("message_delta", delta={"stop_reason": "end_turn"}, usage={"output_tokens": 9}), sse("message_stop")]
    return b"".join(out)


REPLIES = {"small": reply(4), "large": reply(100_000)}


class Provider(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    which = "small"

    def do_POST(self):
        self.rfile.read(int(self.headers["content-length"]))
        body = REPLIES[Provider.which]
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        try:
            self.wfile.write(body)
        except OSError:
            pass

    def do_GET(self):
        self.send_error(404)

    def log_message(self, *_):
        pass


class Session:
    """What a binary runs in: a runtime directory of its own, by which its processes are found."""

    def __init__(self, binary, port, cwd):
        self.binary, self.cwd = binary, cwd
        self.dir = tempfile.mkdtemp(prefix="hb-")
        self.env = {"PATH": "/usr/bin:/bin", "TERM": "xterm-256color", "HOME": self.dir, "XDG_RUNTIME_DIR": self.dir, "XDG_STATE_HOME": self.dir,
                    "ANTHROPIC_API_KEY": "none", "ANTHROPIC_BASE_URL": f"http://127.0.0.1:{port}", "LANG": "C.UTF-8"}

    def pids(self):
        mark = f"XDG_RUNTIME_DIR={self.dir}".encode()
        found = []
        for p in filter(str.isdigit, os.listdir("/proc")):
            try:
                if mark in open(f"/proc/{p}/environ", "rb").read().split(b"\0"):
                    found.append(int(p))
            except OSError:
                pass
        return found

    def memory(self):
        """Proportional and private memory of all of them, in KB."""
        pss = private = 0
        for p in self.pids():
            for line in open(f"/proc/{p}/smaps_rollup"):
                k, *v = line.split()
                pss += int(v[0]) if k == "Pss:" else 0
                private += int(v[0]) if k in ("Private_Dirty:", "Private_Clean:") else 0
        return pss, private

    def cpu(self):
        t = 0
        for p in self.pids():
            f = open(f"/proc/{p}/stat").read().rsplit(")", 1)[1].split()
            t += int(f[11]) + int(f[12])
        return t * 1000 / TICK

    def peak(self):
        """The most each of them had resident at a time, added up, in KB."""
        return sum(int(re.search(r"VmHWM:\s+(\d+)", open(f"/proc/{p}/status").read())[1]) for p in self.pids())

    def end(self):
        for p in self.pids():
            try:
                os.kill(p, signal.SIGKILL)
            except OSError:
                pass
        shutil.rmtree(self.dir, ignore_errors=True)


class Terminal(Session):
    def __init__(self, *a):
        super().__init__(*a)
        self.t0 = time.perf_counter()
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
        self.child = subprocess.Popen([self.binary], stdin=slave, stdout=slave, stderr=slave, env=self.env, cwd=self.cwd, start_new_session=True,
                                      preexec_fn=lambda: fcntl.ioctl(0, termios.TIOCSCTTY, 0))
        os.close(slave)
        self.fd, self.tail = master, b""

    def read(self, limit):
        if not select.select([self.fd], [], [], limit)[0]:
            return b""
        b = os.read(self.fd, 1 << 16)
        # A terminal that answers what it is asked.
        if b"\x1b[c" in b:
            os.write(self.fd, b"\x1b[?62;22c")
        if b"\x1b[6n" in b:
            os.write(self.fd, b"\x1b[1;1R")
        return b

    def until(self, what, limit=15):
        end, n = time.perf_counter() + limit, 0
        while time.perf_counter() < end:
            b = self.read(1)
            n += len(b)
            self.tail = (self.tail + b)[-(1 << 17):]
            if what in self.tail:
                self.tail = b""
                return n
        raise SystemExit(f"{self.binary}: no {what!r} but {self.tail[-600:]!r}")

    def quiet(self, limit=0.25):
        while self.read(limit):
            pass
        self.tail = b""

    def type(self, b):
        while b:
            if select.select([self.fd], [self.fd], [], 5)[1]:
                b = b[os.write(self.fd, b[:4096]):]
            if select.select([self.fd], [], [], 0)[0]:
                self.tail = (self.tail + self.read(0))[-(1 << 17):]

    def end(self):
        super().end()
        self.child.wait()
        os.close(self.fd)


def median(f, n):
    return statistics.median(f() for _ in range(n))


def ms(f):
    t = time.perf_counter()
    f()
    return (time.perf_counter() - t) * 1000


def repository(files):
    """A git index (version 2) of so many files: nothing else is read for mentions."""
    d = tempfile.mkdtemp(prefix="hb-repo-")
    os.mkdir(f"{d}/.git")
    open(f"{d}/.git/HEAD", "w").write("ref: refs/heads/main\n")
    open(f"{d}/.git/config", "w").write("[core]\n")
    out = [b"DIRC" + struct.pack(">II", 2, files)]
    for i in range(files):
        name = f"src/module{i // 1000:03}/component{i // 20 % 50:02}/file{i % 20:02}_{i:06}.rs".encode()
        e = bytes(60) + struct.pack(">H", len(name)) + name
        out.append(e + bytes(8 - len(e) % 8))
    open(f"{d}/.git/index", "wb").write(b"".join(out) + bytes(20))
    return d


def measure(binary, port, repo):
    r = {"size": os.path.getsize(binary)}
    quiet = {"stdout": subprocess.DEVNULL, "env": {}}
    for _ in range(20):
        subprocess.run([binary, "--help"], **quiet)
    r["--help"] = median(lambda: ms(lambda: subprocess.run([binary, "--help"], **quiet)), 200)

    # Through pipes.
    def piped(which):
        Provider.which = which
        s = Session(binary, port, "/tmp")
        t = time.perf_counter()
        p = subprocess.run([binary, "go"], stdin=subprocess.DEVNULL, capture_output=True, env=s.env, cwd="/tmp")
        t = (time.perf_counter() - t) * 1000
        assert b"THE-END" in p.stdout, (p.stdout[-300:], p.stderr[-300:])
        s.end()
        return t
    r["a short question, piped"] = median(lambda: piped("small"), 15)
    r["a reply of 6 MB, piped"] = median(lambda: piped("large"), 5)

    # At a terminal.
    def first():
        s = Terminal(binary, port, "/tmp")
        s.until(b"\x1b]133;B")
        t = (time.perf_counter() - s.t0) * 1000
        s.end()
        return t
    r["until there is a prompt"] = median(first, 15)

    s = Terminal(binary, port, repo)
    s.quiet(1)
    r["memory when idle, KB"], r["of it private, KB"] = s.memory()

    def key():
        s.type(b"a")
        t = time.perf_counter()
        s.read(5)
        t = (time.perf_counter() - t) * 1000
        time.sleep(0.002)
        s.quiet(0.004)
        return t
    r["a key"] = median(key, 300)
    s.type(b"\x15")
    s.quiet()
    c, t = s.cpu(), time.perf_counter()
    for i in range(20):
        s.type(b"\x1b[200~" + (WORDS * 18).encode() * 100 + b"END%02d\x1b[201~" % i)
        s.until(b"END%02d" % i)
        s.type(b"\x03")
        s.quiet(0.02)
    r["pasting 100 KB"] = (time.perf_counter() - t) * 1000 / 20 - 20
    r["CPU for it"] = (s.cpu() - c) / 20

    s.quiet()
    t = time.perf_counter()
    s.type(b"@module07319")
    s.until(b"073")
    s.quiet(0.05)
    r["the first mention, 100,000 files"] = (time.perf_counter() - t) * 1000 - 50
    c = s.cpu()
    words = [b"module%02dfile" % i for i in range(10)]
    for w in words:
        s.type(b"\x03")
        s.quiet(0.01)
        s.type(b"@")
        for k in w:
            s.quiet(0.004)
            s.type(bytes([k]))
    r["CPU for a key in one"] = (s.cpu() - c) / 120
    s.type(b"\x03")
    s.quiet()

    Provider.which = "large"
    c, t = s.cpu(), time.perf_counter()
    s.type(b"go\r")
    n = s.until(b"THE-END")
    r["a reply of 6 MB, terminal"] = (time.perf_counter() - t) * 1000
    s.quiet()
    r["CPU for it "] = s.cpu() - c
    r["written for it, KB"] = n // 1024
    r["memory after it, KB"], _ = s.memory()
    r["peak, KB"] = s.peak()
    s.end()
    return r


def main():
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    repo = repository(100_000)
    try:
        all = [measure(os.path.abspath(b), server.server_port, repo) for b in sys.argv[1:]]
    finally:
        shutil.rmtree(repo)
    for k in all[0]:
        print(f"{k:34}" + "".join(f"{r[k]:>14,.2f}" if isinstance(r[k], float) else f"{r[k]:>14,}" for r in all))


main()
