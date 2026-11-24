//! Apple: GCD sources, timer sources and `dispatch_async_f` (U3, on the Mac machine).
#![expect(clippy::todo, reason = "U3 runs on the Mac machine")]

use std::{io, os::fd::RawFd, time::Instant};

use super::{Callback, Job};
use crate::{Interest, Qos};

pub(crate) type Raw = RawFd;

/// A GCD read / write source on one fd.
pub(crate) struct WaitReg;

impl WaitReg {
    #[expect(
        clippy::needless_pass_by_value,
        reason = "U3 consumes the arguments"
    )]
    pub(crate) fn new(
        fd: RawFd,
        interest: Interest,
        qos: Qos,
        callback: Callback,
    ) -> io::Result<Self> {
        todo!("U3: DISPATCH_SOURCE_TYPE_READ / WRITE")
    }

    pub(crate) fn arm(&self) -> io::Result<()> {
        todo!("U3: dispatch_resume")
    }
}

/// A GCD timer source.
pub(crate) struct TimerReg;

impl TimerReg {
    #[expect(
        clippy::needless_pass_by_value,
        reason = "U3 consumes the arguments"
    )]
    pub(crate) fn new(qos: Qos, callback: Callback) -> io::Result<Self> {
        todo!("U3: DISPATCH_SOURCE_TYPE_TIMER")
    }

    pub(crate) fn set(&self, at: Instant) {
        todo!("U3: dispatch_source_set_timer with the QoS leeway")
    }

    pub(crate) fn cancel(&self) {
        todo!("U3: disarm")
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "U3 consumes the arguments"
)]
pub(crate) fn submit(qos: Qos, job: Job) -> io::Result<()> {
    todo!("U3: dispatch_async_f on the QoS global queue")
}

/// Applies `qos` to the calling thread (`pthread_set_qos_class_self_np`).
pub(crate) fn set_qos(qos: Qos) -> io::Result<()> {
    todo!("U3: the per-OS knob table")
}
