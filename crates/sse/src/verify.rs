//! The decoder against the specification, read off word for word.

use crate::{Sse, TooLong};

/// <https://html.spec.whatwg.org/multipage/server-sent-events.html>, on a
/// whole body.
fn model(body: &[u8]) -> Vec<Vec<u8>> {
    let body = body.strip_prefix(b"\xef\xbb\xbf").unwrap_or(body);
    let (mut lines, mut line, mut i) = (Vec::new(), Vec::new(), 0);
    while i < body.len() {
        match body[i] {
            b'\r' | b'\n' => {
                lines.push(std::mem::take(&mut line));
                i += usize::from(body[i..].starts_with(b"\r\n"));
            }
            b => line.push(b),
        }
        i += 1;
    }
    let (mut out, mut data) = (Vec::new(), Vec::new());
    for line in lines {
        if line.is_empty() {
            if data.pop().is_some() {
                out.push(std::mem::take(&mut data));
            }
            continue;
        }
        let colon = line.iter().position(|&b| b == b':');
        let (name, value) = line.split_at(colon.unwrap_or(line.len()));
        if name == b"data" {
            let value = value.strip_prefix(b":").unwrap_or(value);
            data.extend_from_slice(value.strip_prefix(b" ").unwrap_or(value));
            data.push(b'\n');
        }
    }
    out
}

fn decode(body: &[u8], cuts: &[u8], max: usize) -> Result<Vec<Vec<u8>>, TooLong> {
    let (mut sse, mut out, mut rest) = (Sse::with_max(max), Vec::new(), body);
    let mut cuts = cuts.iter();
    while !rest.is_empty() {
        let n = cuts.next().map_or(rest.len(), |&c| usize::from(c % 16));
        let (now, later) = rest.split_at(n.min(rest.len()));
        rest = later;
        sse.push(now, |d| {
            out.push(d.to_vec());
            Ok::<_, TooLong>(())
        })?;
    }
    Ok(out)
}

/// Nothing is held beyond the limit.
fn prop_bounded(body: &[u8]) {
    let mut sse = Sse::with_max(8);
    for b in body.chunks(3) {
        if sse.push(b, |_| Ok::<_, TooLong>(())).is_err() {
            break;
        }
        assert!(sse.line.len() + sse.data.len() <= 9);
    }
}

fn prop(body: &[u8], cuts: &[u8]) {
    prop_bounded(body);
    let want = model(body);
    assert_eq!(decode(body, cuts, usize::MAX >> 1).as_ref(), Ok(&want));
    // With a limit: the same, or an error that did not come too early.
    if let Ok(got) = decode(body, cuts, 8) {
        assert_eq!(got, want);
    } else {
        assert!(body.len() > 8);
    }
}

#[test]
fn bytes() {
    bolero::check!()
        .with_type::<(Vec<u8>, Vec<u8>)>()
        .for_each(|(b, c)| prop(b, c));
}

#[test]
fn fields() {
    const T: [&str; 16] = [
        "data",
        "data:",
        "data: ",
        "x",
        "\n",
        "\r",
        "\r\n",
        "\n\n",
        ":",
        " ",
        "event: e",
        "id",
        "\u{feff}",
        "datum",
        "{}",
        "data: 1\n\n",
    ];
    bolero::check!()
        .with_type::<(Vec<u8>, Vec<u8>)>()
        .for_each(|(b, c)| {
            let s: String = b.iter().map(|b| T[usize::from(b & 15)]).collect();
            prop(s.as_bytes(), c);
        });
}

/// An event inside one chunk is not copied.
#[test]
fn borrows() {
    let body = b"event: a\r\ndata: one\r\n\r\ndata:two\n\n";
    let mut sse = Sse::default();
    let mut seen = 0;
    sse.push::<TooLong>(body, |d| {
        assert!(body.as_ptr_range().contains(&d.as_ptr()));
        seen += 1;
        Ok(())
    })
    .expect("small");
    assert_eq!((seen, sse.line.capacity(), sse.data.capacity()), (2, 0, 0));
}
