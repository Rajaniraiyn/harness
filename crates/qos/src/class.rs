//! Portable scheduling-intent class.

/// Scheduling intent, lowest to highest. `Default` lets the OS decide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Qos {
    Background,
    Utility,
    #[default]
    Default,
    UserInitiated,
    UserInteractive,
}

impl Qos {
    #[cfg(target_vendor = "apple")]
    #[inline]
    pub fn to_dispatch(self) -> dispatch2::DispatchQoS {
        crate::platform::apple::to_dispatch(self)
    }
}

#[cfg(any(test, kani))]
mod checks {
    use super::Qos;

    pub fn order_is_monotonic() {
        assert!(Qos::Background < Qos::Utility);
        assert!(Qos::Utility < Qos::Default);
        assert!(Qos::Default < Qos::UserInitiated);
        assert!(Qos::UserInitiated < Qos::UserInteractive);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn order_is_monotonic() {
        super::checks::order_is_monotonic();
    }
}

#[cfg(kani)]
mod verify {
    #[kani::proof]
    fn order_is_monotonic() {
        super::checks::order_is_monotonic();
    }
}
