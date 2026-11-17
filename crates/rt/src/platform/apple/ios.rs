//! iOS / tvOS / watchOS notes — same GCD backend as macOS, with UI-main helpers.
//!
//! Apple platforms share libdispatch. You do **not** need a separate iOS
//! scheduler. Differences that matter:
//!
//! - **UI work** must hop to [`main_queue`] (UIKit/AppKit main thread).
//! - **Background budgets** are tighter on iOS; prefer `Qos::Utility` /
//!   `Background` for non-visible work so jetsam / energy scoring stay happy.
//! - watchOS has fewer worker threads; rely on GCD autoscaling, don't oversubscribe.
//!
//! This module is available on all `target_vendor = "apple"` targets so macOS
//! apps can also target the main queue when embedding UI.

use dispatch2::DispatchQueue;

/// Process main queue (`dispatch_get_main_queue`) — UIKit/AppKit thread.
#[inline]
pub fn main_queue() -> &'static DispatchQueue {
    DispatchQueue::main()
}

/// Submit `f` asynchronously onto the main queue.
#[inline]
pub fn run_on_main(f: impl FnOnce() + Send + 'static) {
    main_queue().exec_async(f);
}
