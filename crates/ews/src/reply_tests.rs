// SPDX-FileCopyrightText: MailCraft contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
//! A fault that names no code is logged by what it said, and what a server says is no place to
//! cut a string by byte count (#1784, the review: one straddling character would panic the read).

use crate::reply::Reply;

/// A logger that says nothing, installed so that the log lines of the reader really run: a
/// `warn!` with no logger evaluates nothing, and a test that never runs the cut catches no
/// panic from it.
struct Silent;

impl log::Log for Silent {
    fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, _record: &log::Record<'_>) {}

    fn flush(&self) {}
}

static SILENT: Silent = Silent;

fn logging() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = log::set_logger(&SILENT);
        log::set_max_level(log::LevelFilter::Warn);
    });
}

/// Reads a fault with no code anywhere — not in `detail`, not in `faultcode` — whose text is the
/// only thing the server said, and says what the reader made of it. The body outlives the call
/// through a leak a test may afford: a fault never answers as `Ok`, and the caller only ever
/// sees the error.
fn coded_nothing(text: &str) -> Result<(), crate::Error> {
    let body = format!(
        "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><s:Fault><Reason><Text>{text}</Text></Reason></s:Fault></s:Body></s:Envelope>"
    );
    Reply::parse(Box::leak(body.into_boxed_str()).as_bytes()).map(|_| ())
}

#[test]
fn a_fault_text_cut_at_two_hundred_characters_never_splits_one() {
    logging();
    // (199 ASCII characters, then two two-byte characters: byte 200 falls inside the first of
    // them, and a cut by bytes there is a panic on the sync thread over a log line.)
    let straddling = format!("{}é€tail", "a".repeat(199));
    let error = coded_nothing(&straddling).unwrap_err();
    assert!(matches!(&error, crate::Error::Server(crate::ResponseCode::Other(code)) if code.is_empty()), "{error:?}");
    // (And a text whose very last character straddles the boundary.)
    let boundary = format!("{}€", "b".repeat(198));
    assert!(coded_nothing(&boundary).is_err(), "the boundary cuts clean");
    // (A short text reads as it always did.)
    assert!(coded_nothing("nothing to see").is_err(), "and a short text is the same error");
}
