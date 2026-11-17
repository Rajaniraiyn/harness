//! One async WinHTTP request: send → headers → body reads, with pause/resume
//! and cancellation wired to [`BodyControl`].
//!
//! Ownership: the request handle's context value is one [`ArcCtx`] lease,
//! reclaimed only in `WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING`. Everything the
//! OS may still touch (request body, read buffer) lives in the context, so it
//! outlives every in-flight operation. The body control holds only a `Weak`.

use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Mutex, Weak};

use bytes::Bytes;
use http::header::{CACHE_CONTROL, PRAGMA};
use lease::ArcCtx;
use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, FALSE, GetLastError};
use windows_sys::Win32::Networking::WinHttp::*;

use super::Session;
use super::ffi::{self, Gate, Handle, Hinternet};
use crate::buffer::{BufferPool, CHUNK_SIZE, PooledBuf};
use crate::error::NetError;
use crate::options::{CachingBehavior, ClientOptions};
use crate::reactor::{BodyControl, BodyStream, ChunkSender, StreamLimits};
use crate::request::Request;
use crate::util::{
    Oneshot, OneshotSender, ResponseMeta, complete_meta, fail_meta_and_body, lock, request_body,
};

const FLAGS: u32 = WINHTTP_CALLBACK_FLAG_SENDREQUEST_COMPLETE
    | WINHTTP_CALLBACK_FLAG_HEADERS_AVAILABLE
    | WINHTTP_CALLBACK_FLAG_READ_COMPLETE
    | WINHTTP_CALLBACK_FLAG_REQUEST_ERROR
    | WINHTTP_CALLBACK_FLAG_SECURE_FAILURE
    | WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING;

/// Reads at least this large are handed to the consumer zero-copy (the slab
/// is ≤ 2× the payload); smaller ones are copied and the slab is reused, so a
/// stream of small TLS records never pins 64 KiB per record.
const ZERO_COPY_MIN: usize = CHUNK_SIZE / 2;

/// Security flags for `insecure_skip_verify`.
pub(super) const INSECURE_FLAGS: u32 = SECURITY_FLAG_IGNORE_UNKNOWN_CA
    | SECURITY_FLAG_IGNORE_CERT_DATE_INVALID
    | SECURITY_FLAG_IGNORE_CERT_CN_INVALID
    | SECURITY_FLAG_IGNORE_CERT_WRONG_USAGE;

#[derive(Default)]
struct ReadState {
    /// Headers delivered; body reads may be issued.
    reading: bool,
    /// Terminal: finished, failed or cancelled.
    done: bool,
    /// Consumer asked us to stop reading (level from the core).
    paused: bool,
    /// Slab currently lent to an in-flight `WinHttpReadData`.
    lent: Option<PooledBuf>,
    /// Idle slab reused by the next read.
    spare: Option<PooledBuf>,
    /// A thread is inside the issue loop ([`Transfer::pump`]).
    pumping: bool,
    /// Someone asked for another read while `pumping` (trampoline flag).
    repump: bool,
}

pub(super) struct Transfer {
    /// Request handle (closed once, via the gate).
    gate: Gate,
    /// Dropped after the request handle is gone (HANDLE_CLOSING ran).
    _connect: Handle,
    _session: Arc<Session>,
    /// Request body — referenced by WinHTTP until the send completes.
    body: Option<Bytes>,
    meta_tx: Mutex<Option<OneshotSender<ResponseMeta>>>,
    body_tx: ChunkSender,
    pool: BufferPool,
    state: Mutex<ReadState>,
}

/// Start a request. Errors before the OS owns the context are returned
/// directly; later ones arrive through the returned oneshot / body.
pub(super) fn start(
    session: &Arc<Session>,
    req: &Request,
    options: &ClientOptions,
    limits: StreamLimits,
    pool: &BufferPool,
) -> Result<(Oneshot<ResponseMeta>, BodyStream), NetError> {
    let target = ffi::crack_url(&req.url)?;
    let body = request_body(req).cloned();
    let body_len = match &body {
        Some(b) => u32::try_from(b.len()).map_err(|_| {
            NetError::Invalid("request body of 4 GiB or more is not supported by WinHTTP".into())
        })?,
        None => 0,
    };

    // WinHttpConnect does no I/O; WinHTTP pools connections per session.
    // SAFETY: valid session handle; NUL-terminated host.
    let connect = Handle::new(
        unsafe { WinHttpConnect(session.raw(), target.host.as_ptr(), target.port, 0) },
        "WinHttpConnect",
    )?;
    let method = ffi::wide(req.method.as_str());
    // SAFETY: valid connect handle; NUL-terminated strings.
    let request = Handle::new(
        unsafe {
            WinHttpOpenRequest(
                connect.raw(),
                method.as_ptr(),
                target.path.as_ptr(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                if target.secure { WINHTTP_FLAG_SECURE } else { 0 },
            )
        },
        "WinHttpOpenRequest",
    )?;
    configure(request.raw(), req, options)?;
    // Callback first: a close before the context is set reports context 0 (ignored).
    ffi::set_callback(request.raw(), callback, FLAGS)?;

    let (body_tx, body_rx) = BodyStream::pair_with(limits);
    let (meta_tx, meta_rx) = Oneshot::channel();
    let ctx = Arc::new(Transfer {
        gate: Gate::new(request.into_raw()),
        _connect: connect,
        _session: Arc::clone(session),
        body,
        meta_tx: Mutex::new(Some(meta_tx)),
        body_tx,
        pool: pool.clone(),
        state: Mutex::new(ReadState::default()),
    });
    #[cfg(test)]
    super::LIVE_TRANSFERS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

    let lease = ArcCtx::leak(Arc::clone(&ctx)) as usize;
    if let Err(code) = ffi::set_option(ctx.gate.raw(), WINHTTP_OPTION_CONTEXT_VALUE, &lease) {
        // SAFETY: the OS never saw the pointer; reclaim our own lease.
        drop(unsafe { ArcCtx::from_raw(lease as *mut Transfer) }.reclaim());
        ctx.gate.close();
        return Err(ffi::map_error("WINHTTP_OPTION_CONTEXT_VALUE", code));
    }
    // From here on every exit path goes through `gate.close()` → HANDLE_CLOSING.
    ctx.body_tx.set_control(Arc::new(Control(Arc::downgrade(&ctx))));

    let (body_ptr, body_len) = match &ctx.body {
        Some(b) => (b.as_ptr().cast::<c_void>(), body_len),
        None => (ptr::null(), 0),
    };
    let sent = ctx.gate.call(|h| {
        // SAFETY: valid request; `body` lives in the leased context until
        // HANDLE_CLOSING; headers were added up front.
        let ok = unsafe {
            WinHttpSendRequest(h, ptr::null(), 0, body_ptr, body_len, body_len, lease)
        };
        // SAFETY: thread-local read right after the call.
        if ok == FALSE { Err(unsafe { GetLastError() }) } else { Ok(()) }
    });
    if let Some(Err(code)) = sent
        && code != ERROR_IO_PENDING
    {
        ctx.fail(ffi::map_error("WinHttpSendRequest", code));
    }
    Ok((meta_rx, body_rx))
}

/// Per-request options + headers (before the callback / context exist).
fn configure(h: Hinternet, req: &Request, options: &ClientOptions) -> Result<(), NetError> {
    let mut disable = 0u32;
    if !req.options.follow_redirects {
        disable |= WINHTTP_DISABLE_REDIRECTS;
    }
    if !req.options.use_cookies {
        disable |= WINHTTP_DISABLE_COOKIES;
    }
    if disable != 0 {
        ffi::set_option(h, WINHTTP_OPTION_DISABLE_FEATURE, &disable)
            .map_err(|c| ffi::map_error("WINHTTP_OPTION_DISABLE_FEATURE", c))?;
    }
    if options.insecure_skip_verify {
        ffi::set_option(h, WINHTTP_OPTION_SECURITY_FLAGS, &INSECURE_FLAGS)
            .map_err(|c| ffi::map_error("WINHTTP_OPTION_SECURITY_FLAGS", c))?;
    }
    if let Some(timeout) = req.options.timeout {
        ffi::set_timeouts(h, timeout);
    }

    let mut headers: Vec<(&[u8], &[u8])> = req
        .headers
        .iter()
        .map(|(n, v)| (n.as_str().as_bytes(), v.as_bytes()))
        .collect();
    // WinHTTP has no URL cache; `Off` asks intermediaries not to serve stale copies.
    if options.caching == CachingBehavior::Off && !req.headers.contains_key(CACHE_CONTROL) {
        headers.push((b"Cache-Control", b"no-cache"));
        if !req.headers.contains_key(PRAGMA) {
            headers.push((b"Pragma", b"no-cache"));
        }
    }
    ffi::add_request_headers(h, &headers)
}

/// Flow control / cancellation entry points for the core.
struct Control(Weak<Transfer>);

impl BodyControl for Control {
    fn set_paused(&self, paused: bool) {
        if let Some(ctx) = self.0.upgrade() {
            lock(&ctx.state).paused = paused;
            if !paused {
                ctx.pump();
            }
        }
    }

    fn cancel(&self) {
        if let Some(ctx) = self.0.upgrade() {
            ctx.cancel();
        }
    }
}

impl Transfer {
    /// Abort: the consumer went away. Closing the request handle cancels any
    /// in-flight WinHTTP operation; HANDLE_CLOSING frees the context.
    pub(super) fn cancel(&self) {
        self.fail(NetError::Cancelled);
    }

    /// Mark terminal once; `true` for the caller that won.
    fn mark_done(&self) -> bool {
        !std::mem::replace(&mut lock(&self.state).done, true)
    }

    fn fail(&self, err: NetError) {
        if self.mark_done() {
            fail_meta_and_body(&self.meta_tx, &self.body_tx, err);
            self.gate.close();
        }
    }

    fn finish(&self) {
        if self.mark_done() {
            self.body_tx.close();
            self.gate.close();
        }
    }

    fn on_send_complete(&self) {
        let rc = self.gate.call(|h| {
            // SAFETY: valid request handle.
            let ok = unsafe { WinHttpReceiveResponse(h, ptr::null_mut()) };
            // SAFETY: thread-local read right after the call.
            if ok == FALSE { Err(unsafe { GetLastError() }) } else { Ok(()) }
        });
        if let Some(Err(code)) = rc
            && code != ERROR_IO_PENDING
        {
            self.fail(ffi::map_error("WinHttpReceiveResponse", code));
        }
    }

    fn on_headers(&self) {
        let meta = self.gate.call(|h| -> Result<ResponseMeta, NetError> {
            Ok((ffi::query_status(h)?, ffi::query_headers(h)?, ffi::query_version(h)))
        });
        match meta {
            Some(Ok(meta)) => {
                complete_meta(&self.meta_tx, Ok(meta));
                lock(&self.state).reading = true;
                self.pump();
            }
            Some(Err(err)) => self.fail(err),
            None => {}
        }
    }

    /// Issue the next read unless paused / in flight / done. Trampolined: a
    /// completion that arrives while a thread is inside `WinHttpReadData`
    /// (inline or on another thread) sets `repump` instead of recursing.
    fn pump(&self) {
        loop {
            let buf_ptr = {
                let mut s = lock(&self.state);
                if s.pumping {
                    s.repump = true;
                    return;
                }
                if !s.reading || s.done || s.paused || s.lent.is_some() {
                    return;
                }
                let Some(mut buf) = s.spare.take().or_else(|| self.pool.checkout()) else {
                    drop(s);
                    self.fail(NetError::io("out of memory for read buffer"));
                    return;
                };
                let p = buf.as_mut_slice().as_mut_ptr();
                s.lent = Some(buf);
                s.pumping = true;
                p
            };
            let rc = self.gate.call(|h| {
                // SAFETY: the slab stays in `self.state.lent` (inside the
                // leased context) until READ_COMPLETE or HANDLE_CLOSING.
                let ok = unsafe {
                    WinHttpReadData(h, buf_ptr.cast(), CHUNK_SIZE as u32, ptr::null_mut())
                };
                // SAFETY: thread-local read right after the call.
                if ok == FALSE { Err(unsafe { GetLastError() }) } else { Ok(()) }
            });
            let again = {
                let mut s = lock(&self.state);
                s.pumping = false;
                std::mem::take(&mut s.repump)
            };
            if let Some(Err(code)) = rc
                && code != ERROR_IO_PENDING
            {
                self.fail(ffi::map_error("WinHttpReadData", code));
                return;
            }
            if !again {
                return;
            }
        }
    }

    fn on_read(&self, n: usize) {
        let Some(mut buf) = lock(&self.state).lent.take() else {
            self.fail(NetError::io("WinHTTP read completed without a buffer"));
            return;
        };
        if n == 0 {
            self.finish();
            return;
        }
        let n = n.min(CHUNK_SIZE);
        if n >= ZERO_COPY_MIN {
            self.body_tx.push(buf.freeze(n));
        } else {
            self.body_tx.push_slice(&buf.as_mut_slice()[..n]);
            let mut s = lock(&self.state);
            if s.spare.is_none() {
                s.spare = Some(buf);
            }
        }
        self.pump();
    }
}

#[cfg(test)]
impl Drop for Transfer {
    fn drop(&mut self) {
        super::LIVE_TRANSFERS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

unsafe extern "system" fn callback(
    _h: Hinternet,
    context: usize,
    status: u32,
    info: *mut c_void,
    info_len: u32,
) {
    if context == 0 {
        return;
    }
    if status == WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING {
        // SAFETY: the lease set as WINHTTP_OPTION_CONTEXT_VALUE; HANDLE_CLOSING
        // is the last notification for the handle — terminal reclaim.
        drop(unsafe { ArcCtx::from_raw(context as *mut Transfer) }.reclaim());
        return;
    }
    // SAFETY: lease is live until HANDLE_CLOSING. Hold our own strong ref so a
    // close issued below cannot free the context under us.
    let ctx: Arc<Transfer> = unsafe { ffi::clone_lease(context) };
    match status {
        WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE => ctx.on_send_complete(),
        WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE => ctx.on_headers(),
        WINHTTP_CALLBACK_STATUS_READ_COMPLETE => ctx.on_read(info_len as usize),
        WINHTTP_CALLBACK_STATUS_SECURE_FAILURE => {
            let flags = if info.is_null() {
                0
            } else {
                // SAFETY: SECURE_FAILURE passes a DWORD of flags.
                unsafe { info.cast::<u32>().read_unaligned() }
            };
            ctx.fail(ffi::secure_failure(flags));
        }
        WINHTTP_CALLBACK_STATUS_REQUEST_ERROR => {
            let err = if info.is_null() {
                NetError::io("WinHTTP request error")
            } else {
                // SAFETY: REQUEST_ERROR passes a WINHTTP_ASYNC_RESULT.
                let r = unsafe { &*info.cast::<WINHTTP_ASYNC_RESULT>() };
                ffi::map_error(ffi::api_name(r.dwResult), r.dwError)
            };
            ctx.fail(err);
        }
        _ => {}
    }
}
