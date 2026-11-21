//! Darwin: `pthread_set_qos_class_self_np` + [`dispatch2::DispatchQoS`].
//!
//! `QoS` classes are the native knob: they drive CPU priority, timer coalescing,
//! I/O throttling and P/E-core placement together. On a GCD worker the change
//! lasts until the block returns (dispatch resets the worker's class).

use std::io;

use dispatch2::DispatchQoS;

use crate::Qos;

#[link(name = "System", kind = "dylib")]
unsafe extern "C" {
    /// Returns 0 or an errno value (does not set `errno`).
    fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
}

pub(crate) fn apply(_prev: Option<Qos>, qos: Qos) -> io::Result<()> {
    let class = DispatchQoS::from(qos).0;
    // SAFETY: affects only the calling thread; class values come from Darwin headers.
    match unsafe { pthread_set_qos_class_self_np(class, 0) } {
        0 => Ok(()),
        rc => Err(io::Error::from_raw_os_error(rc)),
    }
}
