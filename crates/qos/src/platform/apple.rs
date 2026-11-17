//! Darwin: `pthread_set_qos_class_self_np` + [`dispatch2::DispatchQoS`].

use std::io;

use dispatch2::DispatchQoS;

use crate::Qos;

#[inline]
pub fn to_dispatch(qos: Qos) -> DispatchQoS {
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
    fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
}

#[inline]
pub fn apply(qos: Qos) -> io::Result<()> {
    let class = to_dispatch(qos).0;
    // SAFETY: pthread QoS for the calling thread; class values match Darwin headers.
    let rc = unsafe { pthread_set_qos_class_self_np(class, 0) };
    if rc != 0 {
        Err(io::Error::from_raw_os_error(rc))
    } else {
        Ok(())
    }
}
