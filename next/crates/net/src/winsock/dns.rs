//! Cancellable asynchronous `GetAddrInfoExW`.

use std::{
    cell::UnsafeCell,
    future::poll_fn,
    net::{IpAddr, SocketAddr},
    ptr::{null, null_mut},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use windows_sys::Win32::{Foundation::HANDLE, Networking::WinSock as ws, System::IO::OVERLAPPED};

use super::{Signal, os_error, socket};
use crate::{Code, Error, Kind};

#[repr(C)]
struct Lookup {
    overlapped: UnsafeCell<OVERLAPPED>,
    result: UnsafeCell<*mut ws::ADDRINFOEXW>,
    cancel: UnsafeCell<HANDLE>,
    /// From the start of the lookup until its completion routine begins: the only time the
    /// cancel handle is valid. The routine ends it, and a cancel takes it first, so no cancel
    /// starts once the resolver is completing (cancelling may run the routine inline, so
    /// nothing is held across the call).
    live: AtomicBool,
    done: Signal<Result<Vec<SocketAddr>, i32>>,
    name: Vec<u16>,
    hints: ws::ADDRINFOEXW,
    port: u16,
}

// SAFETY: the resolver owns writes to the result and OVERLAPPED before completion.
// Only the starting operation and its cancellation guard access the cancel handle.
unsafe impl Send for Lookup {}
// SAFETY: the completion publishes results through Signal; immutable inputs outlive it.
unsafe impl Sync for Lookup {}

struct Cancel<'a>(Option<&'a Lookup>);

impl Drop for Cancel<'_> {
    fn drop(&mut self) {
        if let Some(lookup) = self.0
            && lookup.live.swap(false, Ordering::AcqRel)
        {
            // SAFETY: this is the handle location from the pending GetAddrInfoExW, and its
            // completion routine has not begun (it clears `live` first); the routine still
            // runs after cancellation.
            unsafe { ws::GetAddrInfoExCancel(lookup.cancel.get()) };
        }
    }
}

unsafe extern "system" fn resolved(error: u32, _count: u32, ov: *const OVERLAPPED) {
    // SAFETY: the caller lent one Arc whose first member is this OVERLAPPED.
    let lookup = unsafe { Arc::from_raw(ov.cast::<Lookup>()) };
    lookup.live.store(false, Ordering::Release);
    // SAFETY: the completion has exclusive access to the resolver's final output.
    let result = unsafe { *lookup.result.get() };
    let mut addrs = Vec::new();
    if error == 0 {
        let mut at = result;
        // SAFETY: each nonnull node is live until FreeAddrInfoExW below.
        while let Some(node) = unsafe { at.as_ref() } {
            // SAFETY: the resolver returned this address and readable length.
            if let Some(mut addr) = unsafe { socket::from_sockaddr(node.ai_addr, node.ai_addrlen) }
            {
                addr.set_port(lookup.port);
                if !addrs.contains(&addr) {
                    addrs.push(addr);
                }
            }
            at = node.ai_next;
        }
    }
    if !result.is_null() {
        // SAFETY: the completed call returned this list; only this callback frees it.
        unsafe { ws::FreeAddrInfoExW(result) };
    }
    let value = if error == 0 {
        Ok(addrs)
    } else {
        Err(error.cast_signed())
    };
    lookup.done.finish(value);
}

pub(super) async fn resolve(host: &str, port: u16) -> Result<Vec<SocketAddr>, Error> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    socket::startup().map_err(|e| os_error(Kind::Dns, "Winsock startup", &e))?;
    let lookup = Arc::new(Lookup {
        overlapped: UnsafeCell::new(OVERLAPPED::default()),
        result: UnsafeCell::new(null_mut()),
        cancel: UnsafeCell::new(null_mut()),
        live: AtomicBool::new(false),
        done: Signal::default(),
        name: host.encode_utf16().chain([0]).collect(),
        hints: ws::ADDRINFOEXW {
            ai_family: i32::from(ws::AF_UNSPEC),
            ai_socktype: ws::SOCK_STREAM,
            ai_protocol: ws::IPPROTO_TCP,
            ..ws::ADDRINFOEXW::default()
        },
        port,
    });
    let mut cancel = Cancel(None);
    let mut started = false;
    let result = poll_fn(|cx| {
        lookup.done.watch(cx.waker());
        if !std::mem::replace(&mut started, true) {
            let lent = Arc::into_raw(Arc::clone(&lookup));
            lookup.live.store(true, Ordering::Release);
            // SAFETY: all parameters used after the call live in the Arc lent to the callback.
            let code = unsafe {
                ws::GetAddrInfoExW(
                    lookup.name.as_ptr(),
                    null(),
                    ws::NS_DNS,
                    null(),
                    &raw const lookup.hints,
                    lookup.result.get(),
                    null(),
                    lookup.overlapped.get(),
                    Some(resolved),
                    lookup.cancel.get(),
                )
            };
            if code == ws::WSA_IO_PENDING {
                cancel.0 = Some(&lookup);
            } else {
                // SAFETY: a nonpending call invokes no routine; reclaim the Arc inline.
                unsafe { resolved(code.cast_unsigned(), 0, lent.cast()) };
            }
        }
        lookup.done.poll(cx)
    })
    .await;
    cancel.0 = None;
    let result =
        result.map_err(|code| Error::new(Kind::Dns, "GetAddrInfoExW").with_code(Code::Os(code)))?;
    if result.is_empty() {
        return Err(Error::new(Kind::Dns, "no addresses"));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        pin::pin,
        task::{Context, Waker},
    };

    use super::resolve;

    /// A lookup dropped at any point of its life, including as its completion runs, cancels
    /// without touching a finished resolver's handle.
    #[test]
    fn dropping_a_lookup_in_flight_is_safe() {
        for _ in 0..200 {
            let mut lookup = pin!(resolve("localhost", 80));
            let _ = lookup
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()));
        }
    }

    #[test]
    fn localhost_resolves_on_winsock() {
        let addresses = rt::block_on(resolve("localhost", 32101)).expect("localhost resolves");
        assert!(
            addresses
                .iter()
                .any(|addr| addr.ip().is_loopback() && addr.port() == 32101),
            "localhost resolves to a loopback address on the requested port"
        );
    }
}
