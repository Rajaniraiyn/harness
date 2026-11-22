//! `rt::work` on Linux / Android: the one place a thread is created (gate G9 allows only
//! this file).

use std::io;

use super::super::Job;
use crate::Qos;

/// One short-lived thread per job: regular files and `waitid` have no async API without
/// `io_uring`, which container and Android seccomp filters block (SPEC §D.3).
pub(crate) fn submit(_qos: Qos, job: Job) -> io::Result<()> {
    std::thread::Builder::new()
        .name("rt-work".into())
        .spawn(job)
        .map(drop)
}
