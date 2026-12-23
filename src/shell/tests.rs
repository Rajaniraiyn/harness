use super::log::{Ends, KEEP};
use super::*;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::Instant;

/// Run `input`: what was shown, and the answer.
fn run_in(shell: &Shell, input: &str) -> (String, ToolResult) {
    end(&mut *shell.start(input))
}

fn run(input: &str) -> (String, ToolResult) {
    run_in(&Shell::new(None, None), input)
}

fn end(job: &mut (dyn Running + Send)) -> (String, ToolResult) {
    let mut shown = String::new();
    rt::run(std::future::poll_fn(|cx| {
        loop {
            match std::task::ready!(job.poll_progress(cx)) {
                Progress::Output(text) => shown.push_str(&text),
                Progress::Done(result) => return Poll::Ready((shown.clone(), result)),
            }
        }
    }))
}

fn news(shell: &Shell) -> String {
    let news = std::future::poll_fn(|cx| shell.poll_news(cx));
    rt::run(rt::timeout(Duration::from_secs(20), news)).expect("news")
}

fn text(result: &ToolResult) -> &str {
    let [llm::Part::Text(text)] = &result.content[..] else {
        panic!("{result:?}");
    };
    text
}

fn input(script: &str, more: &str) -> String {
    format!("{{\"command\":{}{more}}}", json::encode(script))
}

/// A shell that keeps output in files, and where.
fn keeping(name: &str) -> (Shell, PathBuf) {
    let dir = std::env::temp_dir().join(format!("harness-shell-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    (Shell::new(None, Some(dir.join("a/output"))), dir)
}

/// The file `text` names.
fn file(text: &str) -> PathBuf {
    let (_, rest) = text.split_once("all output: ").expect("a file is named");
    rest[..rest.find(".txt").expect("its name") + 4].into()
}

fn mode(path: &Path) -> u32 {
    let meta = std::fs::symlink_metadata(path).expect("it is there");
    meta.permissions().mode() & 0o777
}

fn script(script: &str) -> (String, ToolResult) {
    run(&input(script, ""))
}

#[test]
fn output_and_status() {
    let (shown, result) = script("echo out; echo err >&2; printf '\u{4e16}'");
    assert_eq!(shown, "out\nerr\n\u{4e16}");
    assert_eq!(result, ToolResult::ok(shown));
    assert_eq!(script("true").1, ToolResult::ok("(no output)"));
    let (shown, result) = script("echo oh; exit 3");
    assert_eq!(result, ToolResult::error("oh\n[exit status: 3]"));
    assert_eq!(shown, "oh\n\n[exit status: 3]\n");
    assert!(run("{\"cmd\":1}").1.is_error);
}

/// Longer than what the system takes as an argument: a file being written.
#[test]
fn a_command_of_any_length_runs() {
    let (shell, dir) = keeping("long");
    let line = "a line of a long file, with its 'quotes' and $dollars\n";
    let long = format!("cat <<'END' | wc -c\n{}END\nexit 3", line.repeat(5000));
    let (_, result) = run_in(&shell, &input(&long, ""));
    assert!(text(&result).contains(&(line.len() * 5000).to_string()));
    assert!(text(&result).contains("exit status: 3"), "{result:?}");
    std::fs::remove_dir_all(dir).expect("cleaned up");
}

#[test]
fn no_terminal_and_no_input() {
    let (_, result) = script("cat; test -t 1 || echo piped; (: </dev/tty) 2>&- || echo none");
    assert_eq!(result, ToolResult::ok("piped\nnone\n"));
}

/// A session's commands run in its place, not in the hub's.
#[test]
fn a_place_of_its_own() {
    let var = |name: &str, value: &str| proto::Var {
        name: name.into(),
        value: value.into(),
    };
    let place = proto::Open {
        version: proto::VERSION,
        cwd: "/".into(),
        env: vec![var("PATH", "/usr/bin:/bin"), var("MINE", "yes")],
    };
    let script = r#"{"command":"pwd; echo $MINE; echo ${CARGO_PKG_NAME-none}"}"#;
    let mut job = Shell::new(Some(Arc::new(place)), None).start(script);
    let result = loop {
        if let Progress::Done(r) = rt::run(std::future::poll_fn(|cx| job.poll_progress(cx))) {
            break r;
        }
    };
    assert_eq!(result, ToolResult::ok("/\nyes\nnone\n"));
}

#[test]
fn long_output_loses_its_middle() {
    let (shown, result) = script("seq 1 200000");
    let all: Vec<String> = (1..=200_000).map(|n| n.to_string()).collect();
    let all = format!("{}\n", all.join("\n"));
    assert_eq!(shown, all, "all of it is shown, in order");
    let [llm::Part::Text(text)] = &result.content[..] else {
        panic!("{result:?}");
    };
    let (head, rest) = text.split_once("\n[\u{2026} ").expect("a cut");
    let (cut, tail) = rest
        .split_once(" bytes left out \u{2026}]\n")
        .expect("how much");
    assert!(all.starts_with(head) && all.ends_with(tail));
    let cut: usize = cut.parse().expect("a number");
    assert_eq!(head.len() + cut + tail.len(), all.len());
    assert_eq!((head.len(), tail.len()), (KEEP, KEEP));
}

#[test]
fn long_output_is_whole_in_a_file() {
    let (shell, dir) = keeping("whole");
    // As much as is kept: no file.
    let some = format!("printf '%{}s' x", 2 * KEEP);
    let (_, result) = run_in(&shell, &input(&some, ""));
    assert_eq!(text(&result).len(), 2 * KEEP);
    assert!(!dir.exists(), "not needed yet");

    let outputs = dir.join("a/output");
    std::fs::create_dir_all(&outputs).expect("a directory");
    std::fs::set_permissions(&outputs, std::fs::Permissions::from_mode(0o755)).expect("ours");
    let made = |name: &str, days: u64| {
        let file = std::fs::File::create(outputs.join(name)).expect("a file");
        let time = std::time::SystemTime::now() - Duration::from_hours(24 * days);
        file.set_modified(time).expect("an old file");
    };
    made("old", 8);
    made("new", 6);
    let (shown, result) = run_in(&shell, &input("seq 1 200000", ""));
    let path = file(text(&result));
    assert_eq!(std::fs::read_to_string(&path).expect("a file"), shown);
    assert!(text(&result).contains(" bytes left out; all output: "));
    assert_eq!((mode(&path), mode(&outputs)), (0o600, 0o700));
    assert!(!outputs.join("old").exists() && outputs.join("new").exists());
    std::fs::remove_dir_all(dir).expect("cleaned up");
}

#[test]
fn a_file_takes_so_much() {
    let (shell, dir) = keeping("cap");
    let mut log = Log::new(shell.outputs.clone());
    log.room = 3 * KEEP;
    let line = [b'a'; 1000];
    for _ in 0..100 {
        log.push(&line);
    }
    let place = log.whereabouts();
    let kept = std::fs::read_to_string(file(&place)).expect("a file");
    let mark = "\n[the file ends after 64 MiB]\n";
    assert_eq!(kept.strip_suffix(mark).map(str::len), Some(3 * KEEP));
    assert!(place.ends_with(".txt (the file ends after 64 MiB)"));
    let text = log.text();
    let sum = text.matches('a').count() - place.matches('a').count();
    assert!(text.contains(&*place) && sum >= 2 * KEEP);
    std::fs::remove_dir_all(dir).expect("cleaned up");
}

/// Then the answer says so, and is there all the same.
#[test]
fn no_place_for_a_file() {
    let shell = Shell::new(None, Some("/dev/null/output".into()));
    let (_, result) = run_in(&shell, &input("seq 1 200000", ""));
    assert!(!result.is_error);
    assert!(text(&result).contains(" bytes left out; it could not be kept in a file: "));
}

#[test]
fn no_character_is_cut() {
    for shift in 0..3 {
        let mut ends = Ends::default();
        ends.push(&b"aa"[..shift]);
        ends.push("\u{4e16}".repeat(KEEP).as_bytes());
        let all = shift + 3 * KEEP;
        let text = ends.text("");
        assert!(!text.contains('\u{fffd}'), "{shift}");
        let (head, rest) = text.split_once("\n[\u{2026} ").expect("a cut");
        let (cut, tail) = rest
            .split_once(" bytes left out \u{2026}]\n")
            .expect("how much");
        let cut: usize = cut.parse().expect("a number");
        assert_eq!(head.len() + cut + tail.len(), all);
    }
    let unfinished = |b: &[u8]| super::log::unfinished(b);
    assert_eq!(unfinished(b"\xff\xe4\xb8"), 2);
    assert_eq!(unfinished(b"ab\xff"), 0);
    assert_eq!(unfinished("\u{4e16}".as_bytes()), 0);
}

/// Also not what foreign code opened without a thought for it.
#[test]
#[cfg(target_os = "linux")]
fn it_inherits_no_files() {
    let (one, _other) = std::os::unix::net::UnixStream::pair().expect("sockets");
    rustix::io::fcntl_setfd(&one, rustix::io::FdFlags::empty()).expect("inherited");
    // (`ls` has the directory open.)
    let (_, result) = script("exec ls /proc/self/fd");
    assert_eq!(result, ToolResult::ok("0\n1\n2\n3\n"));
    let (_, result) = script("exec ls -l /proc/self/fd");
    assert!(!text(&result).contains("socket:"), "{result:?}");
}

#[test]
#[cfg(target_os = "linux")]
fn the_kernel_ends_it_first() {
    let (_, result) = script("cat /proc/self/oom_score_adj");
    let ours = std::fs::read_to_string("/proc/self/oom_score_adj").expect("ours");
    let ours: i32 = ours.trim().parse().expect("a number");
    assert_eq!(text(&result).trim(), ours.max(500).to_string());
}

/// Whether a process still runs (a zombie does not).
fn alive(pid: &str) -> bool {
    let ps = Command::new("ps").args(["-o", "stat=", "-p", pid]).output();
    let stat = ps.expect("ps").stdout;
    !stat.trim_ascii().is_empty() && !stat.trim_ascii().starts_with(b"Z")
}
fn gone(pid: &str) {
    let start = Instant::now();
    while alive(pid) {
        assert!(start.elapsed() < Duration::from_secs(10), "{pid} goes on");
        thread::sleep(Duration::from_millis(5));
    }
}

/// (It was killed there once.)
#[test]
fn a_timeout_sends_it_to_the_background() {
    let (shell, dir) = keeping("late");
    let script = "echo one; sleep 2; echo two; exit 3";
    let (shown, result) = run_in(&shell, &input(script, ",\"timeout\":1"));
    let answer = text(&result);
    assert!(!result.is_error && answer.starts_with("one\n[still running after 1 s; "));
    assert!(shown.starts_with("one\n\n[still running"), "{shown}");
    let (_, id) = answer.split_once(" as process ").expect("its id");
    let id = &id[..id.find(';').expect("the end of it")];
    assert!(answer.ends_with(&format!("; to stop it: kill -TERM -{id}]")));
    assert!(alive(id));
    let path = file(answer);
    assert_eq!(std::fs::read_to_string(&path).expect("a file"), "one\n");
    assert_eq!((mode(&path), mode(&dir.join("a/output"))), (0o600, 0o700));

    let news = news(&shell);
    let place = path.display();
    assert_eq!(
        news,
        format!(
            "Background process {id} ended (exit status: 3; all output: {place}): $ {script}\ntwo"
        )
    );
    assert_eq!(
        std::fs::read_to_string(&path).expect("a file"),
        "one\ntwo\n"
    );
    no_children();
    std::fs::remove_dir_all(dir).expect("cleaned up");
}

/// No process of ours is left, not even a dead one.
fn no_children() {
    let ps = Command::new("ps")
        .args(["-A", "-o", "ppid=,pid=,args="])
        .output();
    let all = String::from_utf8(ps.expect("ps").stdout).expect("text");
    let us = std::process::id().to_string();
    let ours = all.lines().map(str::trim_start);
    let ours: Vec<_> = ours
        .filter(|l| l.split(' ').next() == Some(&us) && !l.contains("ps -A"))
        .collect();
    assert!(ours.is_empty(), "{ours:?}");
}

#[test]
fn a_server_is_not_waited_for() {
    let shell = Shell::new(None, None);
    let start = Instant::now();
    let (shown, result) = run_in(&shell, &input("echo up; sleep 99", ",\"background\":true"));
    assert!(!result.is_error && start.elapsed() < Duration::from_secs(10));
    // As the model is told to.
    let (_, stop) = text(&result).split_once("to stop it: ").expect("how");
    let (_, result) = script(stop.trim_end_matches(']'));
    assert!(!result.is_error, "{result:?} {shown}");
    let news = news(&shell);
    assert!(news.contains(" ended (signal: 15"), "{news}");
    // One that cannot start is answered as ever.
    let (_, result) = run_in(&shell, &input("exit 4", ",\"background\":true"));
    assert_eq!(result, ToolResult::error("[exit status: 4]"));
}

#[test]
fn the_background_ends_with_the_session() {
    let shell = Shell::new(None, None);
    let script = "sleep 99 & echo $!; wait";
    let (shown, _) = run_in(&shell, &input(script, ",\"background\":true"));
    let pid = shown.lines().next().expect("a pid");
    // One whose answer nobody took is nobody's.
    let mut other = shell.start(&input(script, ",\"background\":true"));
    let mut ids = String::new();
    while !ids.contains("still running") {
        match rt::run(std::future::poll_fn(|cx| other.poll_progress(cx))) {
            Progress::Output(text) => ids.push_str(&text),
            done @ Progress::Done(_) => panic!("{done:?}"),
        }
    }
    let theirs = ids.lines().next().expect("a pid");
    assert!(alive(pid) && alive(theirs));
    drop(other);
    gone(theirs);
    assert!(alive(pid));
    drop(shell);
    gone(pid);
}

/// Even when that is killed: this test once more, as the one that is.
#[test]
fn the_background_ends_with_the_process() {
    const INNER: &str = "HARNESS_TEST_INNER";
    if std::env::var_os(INNER).is_some() {
        let shell = Shell::new(None, None);
        let script = "sleep 99 & echo $!; wait";
        let (shown, _) = run_in(&shell, &input(script, ",\"background\":true"));
        println!("\npid {}", shown.lines().next().expect("a pid"));
        rt::run(std::future::pending::<()>());
    }
    let mut inner = Command::new(std::env::current_exe().expect("us"))
        .args(["--exact", "--nocapture"])
        .arg("shell::tests::the_background_ends_with_the_process")
        .env(INNER, "1")
        .stdout(Stdio::piped())
        .spawn()
        .expect("it runs");
    let out = io::BufReader::new(inner.stdout.take().expect("its output"));
    let pid = io::BufRead::lines(out)
        .map_while(Result::ok)
        .find_map(|l| l.strip_prefix("pid ").map(str::to_owned))
        .expect("a pid");
    assert!(alive(&pid));
    inner.kill().expect("killed");
    inner.wait().expect("reaped");
    gone(&pid);
}

/// One more than there is room for is stopped, the whole tree of it.
#[test]
fn the_background_has_so_many_places() {
    let shell = Shell::new(None, None);
    let script = input("sleep 99 & echo $!; wait", ",\"timeout\":1");
    let mut jobs: Vec<_> = (0..=MOST).map(|_| shell.start(&script)).collect();
    let ends: Vec<_> = jobs.iter_mut().map(|job| end(&mut **job)).collect();
    let (stopped, left): (Vec<_>, Vec<_>) = ends.iter().partition(|(_, r)| r.is_error);
    assert_eq!((stopped.len(), left.len()), (1, MOST));
    let (shown, result) = stopped[0];
    let note = "[stopped after 1 s: 8 commands are in the background already]";
    assert!(text(result).ends_with(note), "{result:?}");
    gone(shown.lines().next().expect("a pid"));
    drop(shell);
    for (shown, _) in left {
        gone(shown.lines().next().expect("a pid"));
    }
}

/// It neither waits for anybody nor is kept in memory.
#[test]
fn a_flood_in_the_background_flows() {
    let (shell, dir) = keeping("flow");
    let script = "seq 1 300000; sleep 1.5; seq 300001 600000; echo end";
    let (_, result) = run_in(&shell, &input(script, ",\"background\":true"));
    let news = news(&shell);
    assert!(
        news.ends_with("\n600000\nend") && news.len() < 3000,
        "{news}"
    );
    let want: String = (1..=600_000)
        .flat_map(|n| [n.to_string(), "\n".into()])
        .collect();
    let all = std::fs::read_to_string(file(text(&result))).expect("a file");
    assert!(all == format!("{want}end\n"), "all of it, in order");
    std::fs::remove_dir_all(dir).expect("cleaned up");
}

#[test]
fn what_it_leaves_running_does_not_hold_it_up() {
    let start = Instant::now();
    let (_, result) = script("sleep 7 & echo $!");
    assert!(start.elapsed() < Duration::from_secs(5), "waited for it");
    let [llm::Part::Text(pid)] = &result.content[..] else {
        panic!("{result:?}");
    };
    assert!(alive(pid.trim()), "it is the user's now");
    let _ = Command::new("kill").arg(pid.trim()).status();
}

#[test]
fn dropping_it_stops_the_tree() {
    let mut job = Shell::new(None, None).start(r#"{"command":"sleep 99 & echo $!; wait"}"#);
    let first = rt::run(std::future::poll_fn(|cx| job.poll_progress(cx)));
    let Progress::Output(pid) = first else {
        panic!("{first:?}");
    };
    assert!(alive(pid.trim()));
    drop(job);
    gone(pid.trim());
}

#[test]
fn a_flood_is_held_back() {
    let shell = Shell::new(None, None);
    let mut job = Job {
        run: Some(Run::start(shell.command("yes"), Log::default())),
        name: String::new(),
        background: Arc::default(),
        limit: 60,
        timeout: rt::sleep(Duration::from_secs(60)),
        late: false,
        stopped: false,
        partial: Vec::new(),
        place: None,
        result: None,
    };
    let first = rt::run(std::future::poll_fn(|cx| job.poll_progress(cx)));
    assert!(matches!(first, Progress::Output(_)));
    thread::sleep(Duration::from_millis(50));
    let shared = &job.run.as_ref().expect("it runs").shared;
    let state = shared.lock();
    assert!(state.fresh.len() <= AHEAD + PIECE, "{}", state.fresh.len());
    drop(state);
    let log = shared.log();
    assert!(log.ends.head.len() + log.ends.tail.len() <= 2 * KEEP);
}

#[test]
fn ends_keep_the_ends() {
    bolero::check!().with_type::<Vec<u16>>().for_each(|sizes| {
        let (mut ends, mut all) = (Ends::default(), Vec::new());
        for &n in sizes.iter().take(12) {
            let from = all.len();
            all.extend((from..from + usize::from(n)).map(|i| (i % 251) as u8));
            ends.push(&all[from..]);
        }
        let tail: Vec<u8> = ends.tail.iter().copied().collect();
        assert!(all.starts_with(&ends.head) && all.ends_with(&tail));
        assert_eq!(ends.head.len() + ends.cut + tail.len(), all.len());
        assert_eq!(ends.head.len(), all.len().min(KEEP));
        assert_eq!(tail.len(), (all.len() - ends.head.len()).min(KEEP));
    });
}
