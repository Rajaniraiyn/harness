//! Portable scheduling-intent class.

#[cfg(target_vendor = "apple")]
use dispatch2::DispatchQoS;

/// Scheduling intent, lowest to highest. `Default` lets the OS decide.
#[expect(
    clippy::exhaustive_enums,
    reason = "the five classes mirror Darwin's fixed QoS ontology; callers match exhaustively"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Qos {
    /// Deferrable work the user doesn't see (sync, indexing); throttled hardest.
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

/// The matching GCD class, for queue selection.
#[cfg(target_vendor = "apple")]
impl From<Qos> for DispatchQoS {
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
    pub fn to_ns_quality_of_service(self) -> isize {
        match self {
            Self::Background => 0x09,
            Self::Utility => 0x11,
            Self::Default => -1,
            Self::UserInitiated => 0x19,
            Self::UserInteractive => 0x21,
        }
    }
}
