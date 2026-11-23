//! `rt::work` on Linux / Android: the one place a thread is created (gate G9 allows only
//! this file).

use std::io;

use super::super::Job;
use crate::{Qos, qos};

/// One short-lived thread per job: regular files and `waitid` have no async API without
/// `io_uring`, which container and Android seccomp filters block (SPEC §D.3).
///
/// The job's class is applied on its own thread, so it never leaks to the caller. A new
/// thread inherits its creator's class, hence nothing is set when they already agree. A
/// knob the OS refuses leaves the thread with the class it inherited and the job still
/// runs: priority is advice, the job is not.
pub(crate) fn submit(class: Qos, job: Job) -> io::Result<()> {
    let inherited = qos::current();
    std::thread::Builder::new()
        .name("rt-work".into())
        .spawn(move || {
            if inherited != class {
                // Best effort, documented above.
                let _ = qos::set_current(class);
            }
            job();
        })
        .map(drop)
}
