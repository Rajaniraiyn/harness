//! Who serves a lane: the counts of its consumers and the rule that adds
//! one. Pure, and the only code that changes a count; the lane lock makes
//! each call atomic. Kani proves for every state (no bound on the counts)
//! that each transition keeps [`Crew::valid`] and wraps no count.

use super::lane::Claim;

/// A lane's consumers. Each is in one place: submitted and on its way,
/// draining, parked, or blocked inside a task.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(test, derive(Hash))]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub(crate) struct Crew {
    /// Submitted or unparked, and not at the queue yet.
    starting: usize,
    /// Submitted and not retired.
    live: usize,
    /// Of `live`, parked waiting for work.
    parked: usize,
    /// Of `starting`, unparks not consumed yet (at most `parked`).
    unparking: usize,
    /// Of `live`, blocked inside a task (not counted against the cap).
    blocked: usize,
}

impl Crew {
    /// On their way to the queue.
    pub(crate) const fn starting(&self) -> usize {
        self.starting
    }

    /// Submitted and not retired.
    #[cfg(any(test, kani))]
    pub(crate) const fn live(&self) -> usize {
        self.live
    }

    /// Draining now, or submitted to.
    pub(crate) const fn running(&self) -> usize {
        self.live - self.parked - self.blocked
    }

    /// The backlog `wants` one more: a parked one if any is left to unpark
    /// (`parks`: thread lanes), else a new one while fewer than `parallel`
    /// are live and not blocked. Counts it.
    pub(crate) const fn claim(&mut self, wants: bool, parks: bool, parallel: usize) -> Claim {
        if !wants {
            Claim::None
        } else if parks && self.unparking < self.parked {
            self.unparking += 1;
            self.starting += 1;
            Claim::Unpark
        } else if self.live - self.blocked < parallel {
            self.starting += 1;
            self.live += 1;
            Claim::Submit
        } else {
            Claim::None
        }
    }

    /// A submitted consumer reached the queue.
    pub(crate) const fn arrive(&mut self) {
        self.starting -= 1;
    }

    /// A submitted consumer did not start. `true`: nobody is left to drain
    /// the queue.
    #[cfg(any(target_os = "linux", target_os = "android", test, kani))]
    pub(crate) const fn unstart(&mut self) -> bool {
        self.starting -= 1;
        self.live -= 1;
        self.live == self.blocked
    }

    /// A draining consumer leaves the lane.
    pub(crate) const fn retire(&mut self) {
        self.live -= 1;
    }

    /// A draining callback returns and submits its successor.
    pub(crate) const fn succeed(&mut self) {
        self.starting += 1;
    }

    /// A draining consumer blocks inside its task.
    pub(crate) const fn block(&mut self) {
        self.blocked += 1;
    }

    pub(crate) const fn unblock(&mut self) {
        self.blocked -= 1;
    }

    /// A draining thread parks.
    #[cfg(any(target_os = "linux", target_os = "android", test, kani))]
    pub(crate) const fn park(&mut self) {
        self.parked += 1;
    }

    /// A parked thread woke (unparked, timed out or spuriously). An unpark
    /// is consumed by whichever wakes first; one left over beyond the
    /// threads still parked found nobody to wake.
    #[cfg(any(target_os = "linux", target_os = "android", test, kani))]
    pub(crate) fn unpark(&mut self) {
        self.parked -= 1;
        let unparking = self.unparking.saturating_sub(1).min(self.parked);
        self.starting -= self.unparking - unparking;
        self.unparking = unparking;
    }

    /// Submitted and not at the queue yet.
    #[cfg(any(test, kani))]
    pub(crate) const fn submitted(&self) -> usize {
        self.starting - self.unparking
    }

    /// The counts describe some set of consumers.
    #[cfg(any(test, kani))]
    pub(crate) fn valid(&self) -> bool {
        self.unparking <= self.parked
            && self.unparking <= self.starting
            && self
                .submitted()
                .checked_add(self.parked)
                .and_then(|n| n.checked_add(self.blocked))
                .is_some_and(|n| n <= self.live)
    }

    #[cfg(any(test, kani))]
    pub(crate) const fn parked(&self) -> usize {
        self.parked
    }

    #[cfg(any(test, kani))]
    pub(crate) const fn blocked(&self) -> usize {
        self.blocked
    }

    /// `(submitted, parked, blocked, live)`.
    #[cfg(test)]
    pub(crate) const fn places(&self) -> (usize, usize, usize, usize) {
        (self.submitted(), self.parked, self.blocked, self.live)
    }

    /// At the queue or in a task: may park, block, retire or be succeeded.
    #[cfg(any(test, kani))]
    pub(crate) const fn draining(&self) -> usize {
        self.live - self.submitted() - self.parked - self.blocked
    }
}
