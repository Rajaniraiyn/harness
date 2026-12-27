use std::future::poll_fn;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::*;

/// A short path: a socket's may have some hundred bytes.
fn dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("harness-ipc-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

async fn read(conn: &mut Box<dyn Conn>) -> Vec<u8> {
    let mut buf = Vec::new();
    poll_fn(|cx| conn.poll_read(cx, &mut buf)).await.unwrap();
    buf
}

async fn write(conn: &mut Box<dyn Conn>, bytes: &[u8]) {
    let n = poll_fn(|cx| conn.poll_write(cx, bytes)).await.unwrap();
    assert_eq!(n, bytes.len());
}

#[test]
#[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
fn the_first_starts_the_hub_and_the_next_finds_it() {
    let dir = dir("first");
    let mut started = None;
    let mut one = connect_or(&dir, 1, |l| {
        started = Some(l);
        Ok(())
    })
    .unwrap();
    let mut two = connect_or(&dir, 1, |_| panic!("there is one")).unwrap();
    let mut hub = Hub::new(started.unwrap(), socket(&dir, 1)).unwrap();
    rt::run(async {
        // They could write before anybody accepted.
        write(&mut one, b"one").await;
        write(&mut two, b"two").await;
        for want in ["one", "two"] {
            let mut conn = poll_fn(|cx| hub.poll_accept(cx)).await.unwrap();
            assert_eq!(read(&mut conn).await, want.as_bytes());
            write(&mut conn, b"hello").await;
        }
        assert_eq!(read(&mut one).await, b"hello");
        assert_eq!(read(&mut one).await, b"", "it closed");
    });
    // Somebody came just now: it cannot close.
    let late = connect_or(&dir, 1, |_| panic!("still there")).unwrap();
    assert!(hub.close().is_some());
    assert!(hub.close().is_none());
    assert!(!socket(&dir, 1).exists());
    drop(late);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
#[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
fn a_crashed_hub_is_replaced() {
    let dir = dir("crash");
    // The listener is gone, its file is not.
    sys::private(&dir).unwrap();
    drop(sys::bind(&socket(&dir, 1)).unwrap());
    let mut started = false;
    let r = connect_or(&dir, 1, |l| {
        started = true;
        std::mem::forget(l);
        Ok(())
    });
    assert!(r.is_ok() && started);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(unix)]
#[test]
fn a_directory_others_can_use_is_refused() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = dir("open");
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let e = connect_or(&dir, 1, |_| panic!("never asked"));
    assert_eq!(e.err().map(|e| e.kind()), Some(ErrorKind::PermissionDenied));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Many come at once while hubs keep leaving: each finds one that is there
/// to serve it, and there is never more than one. Now and then all of them
/// wait until the hub has left, so that there are many.
#[test]
#[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
fn nobody_is_lost_between_two_hubs() {
    const ROUNDS: usize = 200;
    const PAUSE: usize = 5;
    let together = std::sync::Barrier::new(4);
    let dir = dir("race");
    let hubs = Arc::new(AtomicUsize::new(0));
    let alive = Arc::new(AtomicUsize::new(0));
    let threads = Arc::new(Mutex::new(Vec::new()));
    let serve = {
        let (dir, alive) = (dir.clone(), Arc::clone(&alive));
        move |listener: sys::Bound| {
            let mut hub = Hub::new(listener, socket(&dir, 1)).unwrap();
            // Serves whoever is there, and leaves at the first chance.
            while let Some(mut conn) = hub.close() {
                rt::run(write(&mut conn, b"hi"));
            }
            alive.fetch_sub(1, Ordering::SeqCst);
        }
    };
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                for round in 0..ROUNDS {
                    if round % PAUSE == 0 {
                        together.wait();
                        while alive.load(Ordering::SeqCst) != 0 {
                            std::thread::yield_now();
                        }
                        together.wait();
                    }
                    let mut conn = connect_or(&dir, 1, |l| {
                        hubs.fetch_add(1, Ordering::SeqCst);
                        // (The one before has closed, but maybe not ended.)
                        alive.fetch_add(1, Ordering::SeqCst);
                        let serve = serve.clone();
                        let hub = std::thread::spawn(move || serve(l));
                        threads.lock().unwrap().push(hub);
                        Ok(())
                    })
                    .unwrap();
                    assert_eq!(rt::run(read(&mut conn)), b"hi");
                }
            });
        }
    });
    for t in std::mem::take(&mut *threads.lock().unwrap()) {
        t.join().unwrap();
    }
    assert_eq!(alive.load(Ordering::SeqCst), 0);
    assert!(hubs.load(Ordering::SeqCst) >= ROUNDS / PAUSE);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The hub's process is called after it.
#[test]
#[cfg_attr(miri, ignore = "calls Miri does not know")]
fn the_hub_has_a_name_of_its_own() {
    let dir = dir("name");
    std::fs::create_dir(&dir).unwrap();
    let program = dir.join("program");
    for contents in ["old", "new"] {
        std::fs::write(&program, contents).unwrap();
        let named = second_name(&program, &dir).unwrap();
        assert_eq!(named.file_stem().unwrap(), NAME);
        assert_eq!(std::fs::read_to_string(&named).unwrap(), contents);
        std::fs::remove_file(&program).unwrap();
    }
    // It cannot be had: then as it is.
    std::fs::remove_file(second_name(&program, &dir).unwrap()).unwrap_err();
    assert_eq!(second_name(&program, &dir).unwrap(), program);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `harness 3>&1 | less`: the hub is not to keep the pipe.
#[cfg(unix)]
#[test]
#[cfg_attr(miri, ignore = "calls Miri does not know")]
fn a_new_process_inherits_no_files() {
    let (mut reader, writer) = std::io::pipe().unwrap();
    rustix::io::fcntl_setfd(&writer, rustix::io::FdFlags::empty()).unwrap();
    sys::keep_files();
    let mut child = std::process::Command::new("sleep").arg("30").spawn();
    drop(writer);
    let mut rest = Vec::new();
    // Ends at once, unless the child holds the other end.
    let begun = std::time::Instant::now();
    std::io::Read::read_to_end(&mut reader, &mut rest).unwrap();
    let took = begun.elapsed();
    let child = child.as_mut().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(took.as_secs() < 10, "{took:?}");
}

/// What the hub's tools leave running must not hold a terminal's stream.
#[test]
#[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
fn tools_inherit_no_connection() {
    let dir = dir("tools");
    let mut hub = None;
    let _front = connect_or(&dir, 1, |l| {
        hub = Some(Hub::new(l, socket(&dir, 1))?);
        Ok(())
    });
    assert!(!hub.unwrap().door.accept().unwrap().is_inherited());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Not a test when it is run with the others: what
/// [`a_new_process_serves_the_socket_it_is_given`] starts.
#[test]
fn as_the_hub() {
    if !std::env::args().skip(1).eq(["tests::as_the_hub"]) {
        return;
    }
    let mut hub = Hub::new(sys::inherit().unwrap(), PathBuf::new()).unwrap();
    rt::run(async {
        let mut conn = poll_fn(|cx| hub.poll_accept(cx)).await.unwrap();
        write(&mut conn, b"hello").await;
    });
}

/// It has made no socket itself, which on Windows is not all the same.
#[test]
#[cfg_attr(miri, ignore = "Miri has no processes")]
fn a_new_process_serves_the_socket_it_is_given() {
    let dir = dir("process");
    let mut conn = connect_or(&dir, 1, |listener| {
        let program = std::env::current_exe()?;
        sys::start(&program, listener, "tests::as_the_hub")
    })
    .unwrap();
    assert_eq!(rt::run(read(&mut conn)), b"hello");
    std::fs::remove_dir_all(&dir).unwrap();
}
