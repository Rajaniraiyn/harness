//! Darwin: `pthread_set_qos_class_self_np` + [`dispatch2::DispatchQoS`].
//!
//! `QoS` classes are the native knob: they drive CPU priority, timer coalescing,
//! I/O throttling and P/E-core placement together. On a GCD worker the change
//! lasts until the block returns (dispatch resets the worker's class).

use std::io;

use dispatch2::DispatchQoS;

use crate::Qos;

#[inline]
pub(crate) fn to_dispatch(qos: Qos) -> DispatchQoS {
    match qos {
        Qos::Background => DispatchQoS::Background,
        Qos::Utility => DispatchQoS::Utility,
        Qos::Default => DispatchQoS::Default,
        Qos::UserInitiated => DispatchQoS::UserInitiated,
        Qos::UserInteractive => DispatchQoS::UserInteractive,
    }
}

#[link(name = "System", kind = "dylib")]
unsafe extern "C" {
    /// Returns 0 or an errno value (does not set `errno`).
    fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
}

pub(crate) fn apply(_prev: Option<Qos>, qos: Qos) -> io::Result<()> {
    // SAFETY: affects only the calling thread; class values come from Darwin headers.
    match unsafe { pthread_set_qos_class_self_np(to_dispatch(qos).0, 0) } {
        0 => Ok(()),
        rc => Err(io::Error::from_raw_os_error(rc)),
    }
}
