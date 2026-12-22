//! Properties (docs/VERIFICATION.md; numbers refer to the table in
//! docs/reference/net-core.md §8). Each `prop_*` is the single source of
//! truth; the harnesses below only choose inputs.

use std::time::Duration;

use crate::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use crate::url::Url;

use crate::altsvc::{self, Advert, Attempt, Table};
use crate::error::NetError;
use crate::policy::{self, Redirect, Redirects};
use crate::util::{self, MAX_HEAD_FIELDS};

/// 12: `expected_len` agrees with RFC 9110 §8.6 on the given values.
pub(crate) fn prop_expected_len(values: &[&[u8]], status: u16, chunked: bool) {
    let Ok(status) = StatusCode::from_u16(status) else {
        return;
    };
    let mut h = HeaderMap::new();
    for v in values {
        let Ok(v) = HeaderValue::from_bytes(v) else {
            return;
        };
        h.append(crate::http::header::CONTENT_LENGTH, v);
    }
    if chunked {
        h.insert(
            crate::http::header::TRANSFER_ENCODING,
            HeaderValue::from_static("chunked"),
        );
    }
    let got = policy::expected_len(status, &h);
    let model = if util::bodyless(status.as_u16()) || chunked {
        None
    } else {
        let parts: Vec<Option<u64>> = values
            .iter()
            .flat_map(|v| v.split(|&b| b == b','))
            .map(|p| {
                let p = p.trim_ascii();
                (!p.is_empty() && p.iter().all(u8::is_ascii_digit))
                    .then(|| std::str::from_utf8(p).ok()?.parse::<u64>().ok())
                    .flatten()
            })
            .collect();
        match parts.first() {
            Some(Some(n)) if parts.iter().all(|p| *p == Some(*n)) => Some(*n),
            _ => None,
        }
    };
    assert_eq!(got, model, "expected_len vs RFC 9110 model");
}

const METHODS: [Method; 5] = [
    Method::GET,
    Method::HEAD,
    Method::POST,
    Method::PUT,
    Method::DELETE,
];
const URLS: [&str; 6] = [
    "http://a.test/x",
    "http://A.TEST:80/y",
    "https://a.test/",
    "http://a.test:8080/",
    "http://b.test/",
    "https://[::1]/",
];

/// 13: one redirect decision: follows only the five redirect codes within
/// the hop limit; the body goes iff the method becomes GET; credentials
/// go iff the origin changes.
pub(crate) fn prop_redirect(status: u16, hops: u32, max: u8, method: u8, from: u8, to: u8) {
    let method = &METHODS[usize::from(method) % METHODS.len()];
    let from: Url = URLS[usize::from(from) % URLS.len()]
        .parse()
        .expect("static url");
    let to: Url = URLS[usize::from(to) % URLS.len()]
        .parse()
        .expect("static url");
    let policy = Redirects { max };
    let redirect_code = matches!(status, 301 | 302 | 303 | 307 | 308);
    match policy::redirect(policy, hops, status, method, &from, &to) {
        Redirect::Stop => assert!(
            !redirect_code || max == 0,
            "a redirect within policy is followed"
        ),
        Redirect::TooMany => assert!(
            redirect_code && max > 0 && hops >= u32::from(max),
            "too many"
        ),
        Redirect::Follow {
            method: next,
            drop_body,
            strip_credentials,
        } => {
            assert!(
                redirect_code && hops < u32::from(max),
                "follow within the limit"
            );
            assert_eq!(
                drop_body,
                next != *method && next == Method::GET,
                "body dropped iff rewritten to GET"
            );
            let same = policy::Origin::of(&from) == policy::Origin::of(&to);
            assert_eq!(
                strip_credentials, !same,
                "credentials stripped iff the origin changes"
            );
            if matches!(status, 307 | 308) {
                assert_eq!(next, *method, "307 / 308 keep the method");
            }
        }
    }
}

/// 13: after `strip_credentials` no credential header is left, and every
/// other header is kept.
pub(crate) fn prop_strip_credentials(names: &[u8], sensitive: &[bool]) {
    const NAMES: [&str; 8] = [
        "authorization",
        "cookie",
        "proxy-authorization",
        "x-api-key",
        "api-key",
        "x-goog-api-key",
        "x-other",
        "accept",
    ];
    let mut h = HeaderMap::new();
    for (i, &n) in names.iter().enumerate() {
        let mut v = HeaderValue::from_static("secret");
        v.set_sensitive(sensitive.get(i).copied().unwrap_or(false));
        h.append(
            HeaderName::from_static(NAMES[usize::from(n) % NAMES.len()]),
            v,
        );
    }
    let before = h.clone();
    policy::strip_credentials(&mut h);
    for (n, v) in &h {
        assert!(!policy::is_credential(n, v), "credential {n} survived");
    }
    for (n, _) in &before {
        let credential = before.get_all(n).any(|v| policy::is_credential(n, v));
        assert_eq!(
            h.contains_key(n),
            !credential,
            "{n}: kept iff not a credential"
        );
    }
}

/// 14: resolution is total and always yields an absolute URL with an
/// authority and no fragment.
pub(crate) fn prop_resolve_total(reference: &str) {
    for base in ["http://a/b/c/d;p?q", "https://h:8443/", "http://[::1]/x/y"] {
        let base: Url = base.parse().expect("static base");
        if let Some(u) = crate::url::resolve_reference(&base, reference) {
            assert_eq!(Url::parse(u.as_str()).as_ref(), Ok(&u), "{u} reparses");
            assert!(!u.to_string().contains('#'), "fragment dropped");
        }
    }
}

/// 15: `ProxyUrl` parsing is total; an accepted one reparses from its
/// `Display` to the same host and port; userinfo, paths and queries are
/// never accepted; errors never echo the input.
pub(crate) fn prop_proxy_url(raw: &str) {
    match raw.parse::<policy::ProxyUrl>() {
        Ok(p) => {
            assert!(
                !raw.contains('@') && !raw.contains('?'),
                "userinfo / query rejected"
            );
            assert!(p.port() != 0, "port never 0");
            let again: policy::ProxyUrl = p.to_string().parse().expect("Display reparses");
            assert_eq!(
                (again.host(), again.port()),
                (p.host(), p.port()),
                "round trip"
            );
        }
        Err(e) => {
            let msg = e.to_string();
            if raw.trim().len() >= 6 {
                assert!(!msg.contains(raw.trim()), "error echoes its input");
            }
        }
    }
}

/// 16: Alt-Svc parsing is total; `H3` only when the value names `h3`;
/// what it decides survives a serialize round trip.
pub(crate) fn prop_altsvc_parse(value: &[u8], port: u16) {
    let advert = altsvc::parse(value, "a.test", port);
    if let Advert::H3(_) = advert {
        assert!(
            value.windows(2).any(|w| w.eq_ignore_ascii_case(b"h3")),
            "H3 needs an h3 token"
        );
    }
    if let Some(text) = altsvc::serialize(advert, port) {
        assert_eq!(
            altsvc::parse(text.as_bytes(), "a.test", port),
            advert,
            "round trip of {text}"
        );
    }
}

/// 17, 18: any sequence of observations, attempts and merges keeps the
/// table's bounds (≤ 64 each, one entry per origin), and a withdrawn
/// origin is not brought back by a merge.
pub(crate) fn prop_altsvc_table(ops: &[(u8, u8, u16)]) {
    let mut t = Table::default();
    let mut now = Duration::ZERO;
    let mut network = 0u64;
    for &(op, host, arg) in ops {
        let host = format!("h{}.test", host % 80);
        let port = 443;
        now += Duration::from_secs(u64::from(arg % 600));
        let attempt = Attempt { network, at: now };
        match op % 6 {
            0 => t.observe(
                &host,
                port,
                Advert::H3(Duration::from_secs(u64::from(arg))),
                now,
                false,
            ),
            1 => t.observe(&host, port, Advert::Clear, now, op & 0x80 != 0),
            2 => t.h3_failed(&host, port, attempt, now, network),
            3 => t.h3_worked(&host, port, attempt),
            4 => network += 1,
            _ => {
                let merged = t.merged_for_save(Vec::new());
                t.settle(merged);
            }
        }
        t.check();
        if op % 6 == 2 {
            assert!(
                t.penalized(&host, port, now, network),
                "a failure penalizes on its network"
            );
            assert!(
                !t.penalized(&host, port, now, network + 1),
                "another network is unaffected"
            );
        }
    }
}

/// 18: the penalty doubles per strike from 5 min, capped at 2^9.
pub(crate) fn prop_penalty(strikes: u32) {
    let p = altsvc::penalty(strikes);
    let shift = strikes.saturating_sub(1).min(altsvc::BROKEN_MAX_SHIFT);
    assert_eq!(p, altsvc::BROKEN_BASE * (1 << shift), "penalty formula");
}

/// The names the header-map model draws from (repeats and case variants).
const FIELDS: [&str; 5] = ["cookie", "Cookie", "x-a", "X-B", "accept"];

/// `Url` against the `http` crate: what both accept has the same parts; what
/// only we refuse has a malformed authority `http` lets through (a port out
/// of range, an empty host, a second `@`); the text reparses to itself.
#[cfg(not(kani))]
pub(crate) fn prop_url_oracle(raw: &str) {
    let ours = Url::parse(raw);
    let theirs = raw.parse::<http::Uri>().ok().filter(|u| {
        // `http` also takes a scheme that starts with no letter (or is empty).
        u.scheme_str()
            .is_some_and(|s| s.starts_with(|c: char| c.is_ascii_alphabetic()))
    });
    if let Ok(u) = &ours {
        assert!(!u.host().is_empty() && u.path().starts_with('/'), "{u}");
        assert_eq!(Url::parse(u.as_str()).as_ref(), Ok(u), "canonical");
    }
    match (ours, theirs) {
        (Ok(u), Some(t)) => {
            let scheme = t.scheme_str().map(str::to_ascii_lowercase);
            assert_eq!(Some(u.scheme()), scheme.as_deref(), "scheme");
            assert_eq!(
                Some(u.authority()),
                t.authority().map(http::uri::Authority::as_str)
            );
            assert_eq!(Some(u.host()), t.host(), "host");
            assert_eq!(u.port(), t.port_u16(), "port");
            assert_eq!(
                (u.path(), u.query()),
                (t.path(), t.query()),
                "path and query"
            );
        }
        (Err(e), Some(t)) => {
            let authority = t.authority().map_or("", http::uri::Authority::as_str);
            assert!(
                crate::url::authority(authority.as_bytes()).is_err(),
                "{raw:?}: {e}"
            );
        }
        _ => {}
    }
}

/// Names, values and methods are accepted exactly when the `http` crate
/// accepts them, and read back the same.
#[cfg(not(kani))]
pub(crate) fn prop_fields_oracle(raw: &[u8]) {
    let name = HeaderName::from_bytes(raw).ok();
    let theirs = http::HeaderName::from_bytes(raw).ok();
    assert_eq!(
        name.as_ref().map(HeaderName::as_str),
        theirs.as_ref().map(http::HeaderName::as_str)
    );
    let value = HeaderValue::from_bytes(raw).ok();
    let theirs = http::HeaderValue::from_bytes(raw).ok();
    assert_eq!(
        value.as_ref().map(HeaderValue::as_bytes),
        theirs.as_ref().map(http::HeaderValue::as_bytes)
    );
    if let Ok(text) = std::str::from_utf8(raw) {
        assert_eq!(
            HeaderValue::try_from(text).is_ok(),
            http::HeaderValue::from_str(text).is_ok(),
            "value {text:?}"
        );
        assert_eq!(
            Method::new(text).is_ok(),
            http::Method::from_bytes(raw).is_ok(),
            "method {text:?}"
        );
    }
}

/// `HeaderMap` behaves as the `http` crate's under any operation sequence.
#[cfg(not(kani))]
pub(crate) fn prop_header_map_oracle(ops: &[(u8, u8, u8)]) {
    let mut ours = HeaderMap::new();
    let mut theirs = http::HeaderMap::new();
    for &(op, name, value) in ops {
        let raw = FIELDS[usize::from(name) % FIELDS.len()];
        let n = HeaderName::try_from(raw).expect("a field name");
        let t = http::HeaderName::try_from(raw).expect("a field name");
        let digits = value.to_string();
        let v = HeaderValue::try_from(digits.as_str()).expect("digits");
        let tv = http::HeaderValue::from_str(&digits).expect("digits");
        match op % 3 {
            0 => {
                ours.insert(n, v);
                theirs.insert(t, tv);
            }
            1 => {
                ours.append(n, v);
                theirs.append(t, tv);
            }
            _ => assert_eq!(ours.remove(raw), theirs.remove(raw).is_some(), "remove"),
        }
        assert_eq!(ours.len(), theirs.len(), "len");
        assert_eq!(ours.keys().count(), theirs.keys_len(), "distinct names");
        for f in FIELDS {
            assert_eq!(ours.contains_key(f), theirs.contains_key(f), "{f}");
            assert_eq!(
                ours.get(f).map(HeaderValue::as_bytes),
                theirs.get(f).map(http::HeaderValue::as_bytes),
                "{f}"
            );
            assert!(
                ours.get_all(f)
                    .map(HeaderValue::as_bytes)
                    .eq(theirs.get_all(f).iter().map(http::HeaderValue::as_bytes)),
                "{f}"
            );
        }
    }
}

/// `Table` behaves as a `BTreeMap` under any operation sequence.
#[cfg(not(kani))]
pub(crate) fn prop_table_oracle(ops: &[(u8, u8)]) {
    let mut ours = util::Table::default();
    let mut theirs = std::collections::BTreeMap::new();
    for (i, &(op, id)) in ops.iter().enumerate() {
        let id = usize::from(id % 16);
        match op % 3 {
            0 => {
                ours.insert(id, i);
                theirs.insert(id, i);
            }
            1 => assert_eq!(ours.remove(id), theirs.remove(&id), "remove"),
            _ => assert_eq!(ours.get_mut(id), theirs.get_mut(&id), "get"),
        }
        assert_eq!(ours.is_empty(), theirs.is_empty(), "empty");
        assert!(ours.values_mut().eq(theirs.values_mut()), "in id order");
    }
    assert!(ours.into_iter().eq(theirs.into_values()), "all of them");
}

/// 20: a header line adds at most one field, the head never exceeds
/// [`MAX_HEAD_FIELDS`], and nothing panics.
pub(crate) fn prop_header_lines(lines: &[Vec<u8>]) {
    let mut map = HeaderMap::new();
    for l in lines {
        let before = map.len();
        match util::append_header_line(&mut map, l) {
            Ok(()) => assert!(map.len() <= before + 1, "at most one field per line"),
            Err(_) => assert_eq!(map.len(), MAX_HEAD_FIELDS, "only a full head refuses"),
        }
        assert!(map.len() <= MAX_HEAD_FIELDS, "bounded head");
    }
}

/// Status lines: total, and a code is three digits.
pub(crate) fn prop_status_line(line: &[u8]) {
    if let Some(code) = util::parse_status_line(line) {
        assert!(code <= 999, "three digits");
        assert!(line.starts_with(b"HTTP/"), "a status line");
    }
}

/// 22: a close code / reason is accepted for sending iff it is for
/// receiving; one-byte payloads are rejected.
pub(crate) fn prop_close_codes(code: u16, reason_len: u8) {
    let reason = "r".repeat(usize::from(reason_len));
    let send = crate::ws::check_close(code, &reason);
    let recv = crate::ws::close_status(code, reason.as_bytes());
    assert_eq!(
        send.is_ok(),
        recv.is_ok(),
        "send / receive sets agree for {code}"
    );
    assert!(
        matches!(send, Ok(()) | Err(NetError::Invalid(_))),
        "send fails Invalid"
    );
    assert!(
        matches!(recv, Ok(_) | Err(NetError::Protocol(_))),
        "receive fails Protocol"
    );
    if send.is_ok() {
        assert!(reason.len() <= crate::ws::MAX_CLOSE_REASON, "reason bound");
    }
    assert!(
        crate::ws::parse_close(&[code.to_be_bytes()[0]]).is_err(),
        "one byte rejected"
    );
}

/// 23: `Debug` of a request never shows credential values, URL userinfo
/// or body bytes.
pub(crate) fn prop_debug_redacts(tag: u64) {
    let secret = format!("S3cret{tag:016x}");
    let req = crate::Request::post(format!("http://user:{secret}@a.test/p"))
        .body(secret.clone())
        .header("authorization", format!("Bearer {secret}").as_str())
        .and_then(|r| r.header("x-api-key", secret.as_str()));
    let Ok(req) = req else { return };
    let text = format!("{req:?}");
    assert!(!text.contains(&secret), "Debug leaks a secret: {text}");
}

/// 6–8: any interleaving of pushes, pops and an end keeps the exchange's
/// invariants: no `Ok` after `Err`, nothing after the end, bytes
/// conserved, flow control at the level the buffer implies.
pub(crate) fn prop_exchange(ops: &[(u8, u16)], window: u16) {
    use std::task::{Context, Poll, Waker};

    use crate::exchange::{BodyStream, Head, Pushed};

    let window = usize::from(window).max(1);
    let (tx, mut rx) = BodyStream::with_window(window, &Method::GET);
    tx.respond(Head::with_status(StatusCode::OK, HeaderMap::new(), None));
    let mut cx = Context::from_waker(Waker::noop());
    let (mut pushed, mut popped) = (0usize, 0usize);
    let (mut ended, mut failed, mut done) = (false, false, false);
    for &(op, len) in ops {
        match op % 4 {
            0 | 1 => {
                let chunk = vec![b'x'; usize::from(len % 4096)];
                if tx.push(chunk.as_slice()) == Pushed::Closed {
                    assert!(ended, "closed only after an end");
                } else {
                    assert!(!ended, "no push accepted after the end");
                    pushed += chunk.len();
                }
            }
            2 => match rx.poll_chunk(&mut cx) {
                Poll::Ready(Some(Ok(b))) => {
                    assert!(!failed && !done, "no Ok after Err or end");
                    popped += b.len();
                }
                Poll::Ready(Some(Err(_))) => {
                    assert!(!failed && !done, "one error");
                    failed = true;
                }
                Poll::Ready(None) => done = true,
                Poll::Pending => assert!(!ended, "an ended stream is never pending"),
            },
            _ => {
                if len % 2 == 0 {
                    tx.close_withheld();
                } else {
                    tx.fail(NetError::Cancelled);
                }
                ended = true;
            }
        }
        rx.check();
        if done {
            assert!(matches!(rx.poll_chunk(&mut cx), Poll::Ready(None)), "fused");
        }
    }
    if !ended {
        tx.close_withheld();
    }
    loop {
        match rx.poll_chunk(&mut cx) {
            Poll::Ready(Some(Ok(b))) => popped += b.len(),
            Poll::Ready(Some(Err(_))) => failed = true,
            Poll::Ready(None) => break,
            Poll::Pending => unreachable!("a closed stream is never pending"),
        }
    }
    if !failed {
        assert_eq!(pushed, popped, "bytes conserved");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_oracle() {
        const PARTS: [&str; 20] = [
            "http", "HTTPS", "://", ":", "/", "?", "#", "@", "[", "]", "::1", "a.b", "8080",
            "99999", "%41", "x=1", "..", "\u{e9}", " ", "\\",
        ];
        bolero::check!()
            .with_type::<(String, Vec<u8>)>()
            .for_each(|(raw, picks)| {
                prop_url_oracle(raw);
                let built: String = picks
                    .iter()
                    .map(|&p| PARTS[usize::from(p) % PARTS.len()])
                    .collect();
                prop_url_oracle(&built);
                prop_url_oracle(&format!("https://{built}"));
                prop_url_oracle(&format!("http://h/{raw}"));
            });
    }

    #[test]
    fn fields_oracle() {
        for b in 0..=u8::MAX {
            prop_fields_oracle(&[b]);
            prop_fields_oracle(&[b'a', b, b'z']);
        }
        prop_fields_oracle(b"");
        bolero::check!()
            .with_type::<Vec<u8>>()
            .for_each(|raw| prop_fields_oracle(raw));
    }

    #[test]
    fn header_map_oracle() {
        bolero::check!()
            .with_type::<Vec<(u8, u8, u8)>>()
            .for_each(|ops| prop_header_map_oracle(ops));
    }

    #[test]
    fn table_oracle() {
        bolero::check!()
            .with_type::<Vec<(u8, u8)>>()
            .for_each(|ops| prop_table_oracle(ops));
    }

    #[test]
    fn status_oracle_exhaustive() {
        let step = if cfg!(miri) { 97 } else { 1 };
        for code in (0..=u16::MAX).step_by(step) {
            let ours = StatusCode::from_u16(code).ok();
            let theirs = http::StatusCode::from_u16(code).ok();
            assert_eq!(
                ours.map(|s| s.to_string()),
                theirs.map(|s| s.to_string()),
                "{code}"
            );
            assert_eq!(
                ours.map(StatusCode::is_success),
                theirs.map(|s| s.is_success()),
                "{code}"
            );
        }
    }

    #[test]
    fn expected_len() {
        bolero::check!()
            .with_type::<(Vec<Vec<u8>>, u16, bool)>()
            .for_each(|(values, status, chunked)| {
                let values: Vec<&[u8]> = values.iter().map(Vec::as_slice).collect();
                prop_expected_len(&values, *status, *chunked);
            });
        for v in [
            &b"5"[..],
            b"5, 5",
            b"5,6",
            b" 18446744073709551615",
            b"18446744073709551616",
            b"",
            b"+1",
        ] {
            prop_expected_len(&[v], 200, false);
            prop_expected_len(&[v, b"5"], 200, false);
        }
        prop_expected_len(&[b"5"], 204, false);
        prop_expected_len(&[b"5"], 200, true);
    }

    #[test]
    fn redirect_decision() {
        bolero::check!()
            .with_type::<(u16, u32, u8, u8, u8, u8)>()
            .for_each(|&(s, h, m, me, f, t)| prop_redirect(s, h % 40, m % 30, me, f, t));
    }

    #[test]
    fn strip_credentials() {
        bolero::check!()
            .with_type::<(Vec<u8>, Vec<bool>)>()
            .for_each(|(n, s)| prop_strip_credentials(n, s));
    }

    #[test]
    fn resolve_total() {
        bolero::check!()
            .with_type::<String>()
            .for_each(|r| prop_resolve_total(r));
        for r in [
            "g",
            "../../../g",
            "//x",
            "?y",
            "#s",
            "g:h",
            "",
            ".",
            "//[::1]:8/p",
            "/./g/..",
            "http:g",
        ] {
            prop_resolve_total(r);
        }
    }

    #[test]
    fn proxy_url() {
        bolero::check!()
            .with_type::<String>()
            .for_each(|r| prop_proxy_url(r));
        for r in [
            "http://p:1",
            "https://[::1]:3128/",
            "user:pw@proxy:8080",
            "p/x",
            "p?q",
            "p:0",
            "[::1",
        ] {
            prop_proxy_url(r);
        }
    }

    #[test]
    fn altsvc_parse() {
        bolero::check!()
            .with_type::<(Vec<u8>, u16)>()
            .for_each(|(v, p)| prop_altsvc_parse(v, *p));
        for v in [
            &b"h3=\":443\"; ma=60"[..],
            b"clear",
            b"h3=\":443\"; ma=x",
            b"h2=\":443\", h3=\":443\"",
            b"h3=\"a:b,c\"",
        ] {
            prop_altsvc_parse(v, 443);
        }
    }

    #[test]
    fn altsvc_table() {
        bolero::check!()
            .with_type::<Vec<(u8, u8, u16)>>()
            .for_each(|ops| prop_altsvc_table(ops));
    }

    #[test]
    fn penalty_formula() {
        for s in 0..40 {
            prop_penalty(s);
        }
    }

    #[test]
    fn header_lines() {
        bolero::check!()
            .with_type::<Vec<Vec<u8>>>()
            .for_each(|l| prop_header_lines(l));
        let many: Vec<Vec<u8>> = (0..1100)
            .map(|i| format!("x-{i}: v").into_bytes())
            .collect();
        prop_header_lines(&many);
    }

    #[test]
    fn status_line() {
        bolero::check!()
            .with_type::<Vec<u8>>()
            .for_each(|l| prop_status_line(l));
    }

    #[test]
    fn close_codes_exhaustive() {
        let step = if cfg!(miri) { 97 } else { 1 };
        for code in (0..=u16::MAX).step_by(step) {
            prop_close_codes(code, 0);
        }
        for len in [123, 124, 255] {
            prop_close_codes(1000, len);
        }
    }

    #[test]
    fn debug_redacts() {
        bolero::check!()
            .with_type::<u64>()
            .for_each(|t| prop_debug_redacts(*t));
    }

    #[test]
    fn exchange_interleavings() {
        bolero::check!()
            .with_type::<(Vec<(u8, u16)>, u16)>()
            .for_each(|(ops, w)| prop_exchange(ops, *w));
    }
}

// L4: every input up to the bound.

#[cfg(kani)]
#[kani::proof]
#[kani::unwind(6)]
fn redirect_decision_total() {
    use crate::policy::{Redirect, decide};
    let status: u16 = kani::any();
    let hops: u32 = kani::any();
    let max: u8 = kani::any();
    let get = kani::any::<bool>();
    let method = if get { Method::GET } else { Method::POST };
    let same: bool = kani::any();
    match decide(Redirects { max }, hops, status, &method, same) {
        Redirect::Follow {
            strip_credentials, ..
        } => {
            assert!(strip_credentials != same);
            assert!(hops < u32::from(max));
            assert!(matches!(status, 301 | 302 | 303 | 307 | 308));
        }
        Redirect::TooMany => assert!(hops >= u32::from(max) && max > 0),
        Redirect::Stop => {}
    }
}

#[cfg(kani)]
#[kani::proof]
#[kani::unwind(10)]
fn parse_status_line_total() {
    let line: [u8; 9] = kani::any();
    prop_status_line(&line);
}

#[cfg(kani)]
#[kani::proof]
#[kani::unwind(22)]
fn parse_u64_total() {
    let digits: [u8; 4] = kani::any();
    if let Some(n) = util::parse_u64(&digits) {
        assert!(n <= 9999);
        assert!(digits.iter().all(u8::is_ascii_digit));
    }
}

#[cfg(kani)]
#[kani::proof]
fn penalty_bounded() {
    let strikes: u32 = kani::any();
    let p = altsvc::penalty(strikes);
    assert!(p >= altsvc::BROKEN_BASE && p <= altsvc::BROKEN_BASE * 512);
}

#[cfg(kani)]
#[kani::proof]
fn read_len_bounded() {
    let arrived: usize = kani::any();
    let room: usize = kani::any();
    let n = util::read_len(arrived, room);
    assert!(n >= 1, "progress");
    assert!(
        n == 1 || (n <= arrived && n <= room),
        "bounded by data and room"
    );
}

/// Any 4 bytes, one per class the grammar tells apart: the host range is
/// inside the input, not empty, and holds neither userinfo nor a port.
#[cfg(kani)]
#[kani::proof]
#[kani::unwind(6)]
fn url_authority_bounded() {
    let raw: [u8; 4] = kani::any();
    for b in raw {
        kani::assume(matches!(
            b,
            b'a' | b'7' | b':' | b'@' | b'[' | b']' | b'%' | b'/'
        ));
    }
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let raw = &raw[..len];
    if let Ok(((from, to), port)) = crate::url::authority(raw) {
        assert!(
            from < to && to <= raw.len(),
            "a non-empty host inside the input"
        );
        let host = &raw[from..to];
        assert!(
            !host.contains(&b'@') && !host.contains(&b'/'),
            "only the host"
        );
        assert!(
            host[0] == b'[' || !host.contains(&b':'),
            "no port in a name"
        );
        assert!(from == 0 || raw[from - 1] == b'@', "after the userinfo");
        assert!(to == raw.len() || raw[to] == b':', "before the port");
        assert!(port.is_none() || to + 1 < raw.len(), "a port was written");
    }
}

/// Any two entries and any removal: lookups find exactly what was stored
/// and not removed, in id order.
#[cfg(kani)]
#[kani::proof]
#[kani::unwind(4)]
fn table_bounded() {
    let ids: [u8; 2] = kani::any();
    let mut t = util::Table::default();
    for (i, &id) in ids.iter().enumerate() {
        t.insert(id.into(), i);
    }
    let gone: u8 = kani::any();
    let last = |id: u8| ids.iter().rposition(|&i| i == id);
    assert!(
        t.remove(gone.into()) == last(gone),
        "the latest value under an id"
    );
    assert!(t.get_mut(gone.into()).is_none(), "removed");
    let other: u8 = kani::any();
    kani::assume(other != gone);
    assert!(
        t.get_mut(other.into()).copied() == last(other),
        "the rest stay"
    );
}

/// Every code: accepted iff three digits, and read back unchanged.
#[cfg(kani)]
#[kani::proof]
fn status_code_total() {
    let code: u16 = kani::any();
    match StatusCode::from_u16(code) {
        Ok(s) => assert!(s.as_u16() == code && (100..=999).contains(&code)),
        Err(_) => assert!(!(100..=999).contains(&code)),
    }
}
