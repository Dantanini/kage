
use std::io::{self, Write};

/// What replaces the token in the output.
const MASK: &str = "<redacted>";

/// Rewrite every `/bot<id>:<secret>` occurrence as `/bot<redacted>`.
///
/// Returns `None` when the input has nothing to redact, so the common path
/// allocates nothing.
///
/// The match deliberately starts at `/bot` rather than at `api.telegram.org`:
/// the host is sometimes absent (proxies, custom API servers, error text that
/// only carries the path), but the `/bot<token>/` path segment is fixed by the
/// Bot API and is what actually carries the secret.
pub fn redact(line: &str) -> Option<String> {
    let mut out: Option<String> = None;
    // Bytes of `line` already pushed into `out`.
    let mut copied = 0usize;
    // Where the next `/bot` search starts.
    let mut search = 0usize;
    while let Some(rel) = line[search..].find("/bot") {
        let hit = search + rel;
        let after_idx = hit + 4;
        let after = &line[after_idx..];
        // A token is `<digits>:<secret>`. Anything else after `/bot` — the
        // word "bottom", a path like `/bottles/12` — must be left alone, and
        // must not even cause an allocation.
        let digits = after
            .as_bytes()
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if digits == 0 || after.as_bytes().get(digits) != Some(&b':') {
            search = after_idx;
            continue;
        }
        // The secret runs until the next path separator or any delimiter that
        // cannot appear inside a token.
        let secret_start = after_idx + digits + 1;
        let secret_len = line[secret_start..]
            .find(|c: char| c == '/' || c.is_whitespace() || c == '"' || c == ')' || c == ',')
            .unwrap_or(line.len() - secret_start);
        let buf = out.get_or_insert_with(|| String::with_capacity(line.len()));
        buf.push_str(&line[copied..hit]);
        buf.push_str("/bot");
        buf.push_str(MASK);
        copied = secret_start + secret_len;
        search = copied;
    }
    out.map(|mut buf| {
        buf.push_str(&line[copied..]);
        buf
    })
}

/// Writer wrapper that redacts each chunk on its way to the real sink.
///
/// `tracing_subscriber`'s fmt layer writes one complete event per `write_all`,
/// so scrubbing per call is enough — a token is never split across two writes.
pub struct Redacting<W>(pub W);

impl<W: Write> Write for Redacting<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match std::str::from_utf8(buf) {
            // Report the caller's length, not the redacted one: a short count
            // would make `write_all` retry the tail of a line we already wrote.
            Ok(s) => match redact(s) {
                Some(clean) => self.0.write_all(clean.as_bytes()).map(|()| buf.len()),
                None => self.0.write_all(buf).map(|()| buf.len()),
            },
            // Non-UTF-8 can't contain a token we could match; pass it through.
            Err(_) => self.0.write_all(buf).map(|()| buf.len()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// `MakeWriter` that hands out [`Redacting`] stdout handles.
pub struct MakeRedacting;

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for MakeRedacting {
    type Writer = Redacting<io::Stdout>;

    fn make_writer(&'a self) -> Self::Writer {
        Redacting(io::stdout())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SYNTHETIC_ERROR: &str = concat!(
        "error sending request for url (https://api.telegram.org/bot",
        "1000000000", ":", "EXAMPLE_TEST_ONLY_", "00000000000000000",
        "/setMessageReaction)"
    );

    #[test]
    fn redacts_the_line_shape_that_actually_leaked() {
        let out = redact(SYNTHETIC_ERROR).expect("should have redacted");
        assert!(
            !out.contains("EXAMPLE_"),
            "secret survived redaction: {out}"
        );
        assert!(
            !out.contains("1000000000"),
            "bot id survived redaction: {out}"
        );
        assert!(
            out.contains("/bot<redacted>/setMessageReaction"),
            "method name must survive so the log stays useful: {out}"
        );
    }

    #[test]
    fn redacts_every_occurrence_not_just_the_first() {
        let two = format!("{SYNTHETIC_ERROR} and again {SYNTHETIC_ERROR}");
        let out = redact(&two).unwrap();
        assert_eq!(out.matches("<redacted>").count(), 2, "{out}");
        assert!(!out.contains("EXAMPLE_"), "{out}");
    }

    #[test]
    fn leaves_ordinary_lines_untouched() {
        // None = no allocation, and nothing rewritten.
        assert!(redact("inbound message chat_id=-100 text=\"hello\"").is_none());
        assert!(redact("hit the bottom of the queue").is_none());
        assert!(redact("/bottles/12").is_none());
    }

    #[test]
    fn token_at_end_of_line_without_trailing_slash() {
        let out = redact("https://api.telegram.org/bot123:SECRETVALUE").unwrap();
        assert!(!out.contains("SECRETVALUE"), "{out}");
    }

    #[test]
    fn writer_redacts_what_it_forwards() {
        let mut sink: Vec<u8> = Vec::new();
        {
            let mut w = Redacting(&mut sink);
            w.write_all(SYNTHETIC_ERROR.as_bytes()).unwrap();
        }
        let got = String::from_utf8(sink).unwrap();
        assert!(!got.contains("EXAMPLE_"), "writer leaked: {got}");
    }

    #[test]
    fn writer_reports_the_callers_length_so_write_all_terminates() {
        // Regression guard: returning the redacted (shorter) length makes
        // `write_all` loop and re-emit the tail of the same line.
        let mut sink: Vec<u8> = Vec::new();
        let mut w = Redacting(&mut sink);
        let n = w.write(SYNTHETIC_ERROR.as_bytes()).unwrap();
        assert_eq!(n, SYNTHETIC_ERROR.len());
    }

    /// The bug this whole module exists for was a *call site* bug: the helper
    /// was fine, nobody had wired it in. Assert on the wiring, not just the
    /// function — otherwise deleting `.with_writer(...)` leaves every test
    /// above green while the token goes back into the journal.
    #[test]
    fn init_tracing_installs_the_redacting_writer() {
        let main_rs = include_str!("main.rs");
        let at = main_rs
            .find("fn init_tracing()")
            .expect("init_tracing must exist");
        let body_end = main_rs[at..]
            .find("\n}\n")
            .map(|e| at + e)
            .unwrap_or(main_rs.len());
        let body = &main_rs[at..body_end];
        assert!(
            body.contains("MakeRedacting"),
            "init_tracing no longer installs the redacting writer — bot tokens \
             will reach the journal again:\n{body}"
        );
    }
}
