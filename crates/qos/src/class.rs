//! The portable scheduling-intent class.

/// Scheduling intent, lowest to highest. `Default` lets the OS decide.
#[expect(
    clippy::exhaustive_enums,
    reason = "five fixed classes mirroring Darwin's QoS ontology; callers match exhaustively"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Qos {
    /// Deferrable work the user does not see (sync, indexing); throttled hardest.
    Background,
    /// Long-running work with user-visible progress; energy-efficient.
    Utility,
    /// No explicit intent: the OS (or the creating thread) decides.
    #[default]
    Default,
    /// Work the user started and is waiting on.
    UserInitiated,
    /// Work on the interactive path (input, animation); never throttled.
    UserInteractive,
}

impl Qos {
    /// Every class, lowest first (`ALL[q.index()] == q`).
    pub const ALL: [Self; 5] = [
        Self::Background,
        Self::Utility,
        Self::Default,
        Self::UserInitiated,
        Self::UserInteractive,
    ];

    /// Dense index `0..5`, lowest class first.
    #[inline]
    pub const fn index(self) -> usize {
        self as usize
    }
}

/// The matching GCD class, for queue selection.
#[cfg(target_vendor = "apple")]
impl From<Qos> for dispatch2::DispatchQoS {
    #[inline]
    fn from(qos: Qos) -> Self {
        match qos {
            Qos::Background => Self::Background,
            Qos::Utility => Self::Utility,
            Qos::Default => Self::Default,
            Qos::UserInitiated => Self::UserInitiated,
            Qos::UserInteractive => Self::UserInteractive,
        }
    }
}

#[cfg(target_vendor = "apple")]
impl Qos {
    /// Raw `NSQualityOfService` value (`NSOperationQueue`, `NSURLSession` delegate queues).
    ///
    /// `Default` maps to `NSQualityOfServiceDefault` (-1, "infer"), not GCD's default class.
    #[inline]
    pub const fn to_ns_quality_of_service(self) -> isize {
        match self {
            Self::Background => 0x09,
            Self::Utility => 0x11,
            Self::Default => -1,
            Self::UserInitiated => 0x19,
            Self::UserInteractive => 0x21,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Qos;

    #[test]
    fn order_and_index() {
        for (i, q) in Qos::ALL.iter().enumerate() {
            assert_eq!(q.index(), i, "dense index of {q:?}");
        }
        assert!(Qos::ALL.windows(2).all(|w| w[0] < w[1]), "lowest first");
        assert_eq!(Qos::default(), Qos::Default, "default class");
    }
}
