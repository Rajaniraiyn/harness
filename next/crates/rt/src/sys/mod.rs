//! The per-OS halves of each primitive, behind one crate-private shape:
//!
//! - `Raw`: what a `WaitObject` exposes (a `HANDLE` or an fd);
//! - `WaitReg::{new, arm}` and `TimerReg::{new, set, cancel}`, whose `Drop` unregisters
//!   and fences in-flight callbacks;
//! - `submit(qos, job)`: one job on the OS pool;
//! - `set_qos(qos)`: the calling thread's knobs from the `Qos` table.

/// A registration's callback.
pub(crate) type Callback = Box<dyn Fn() + Send + Sync>;
/// One `rt::work` job.
pub(crate) type Job = Box<dyn FnOnce() + Send>;

#[cfg(windows)]
pub(crate) mod windows;
#[cfg(windows)]
pub(crate) use windows::{Raw, TimerReg, WaitReg, set_qos, submit};

#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) use linux::{Raw, TimerReg, WaitReg, block_on, set_qos, submit};

#[cfg(target_vendor = "apple")]
mod apple;
#[cfg(target_vendor = "apple")]
pub(crate) use apple::{Raw, TimerReg, WaitReg, set_qos, submit};
