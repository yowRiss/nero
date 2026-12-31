//! Incremental HTTP/1.x message-boundary scanner.
//!
//! Hyper silently drops `Content-Length` when a request also carries
//! `Transfer-Encoding`, so ambiguous framing (HTTP-08) can only be seen in the
//! raw bytes. Pipelined requests may arrive in the same read as an earlier
//! request or its body, so the scanner follows message boundaries for the whole
//! connection instead of looking only at the first head of each read.
//!
//! The scanner fails closed: once it cannot follow the stream, every later
//! request on the connection is treated as ambiguous.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Between requests or inside a request head.
    Head,
    /// Inside a `Content-Length` body with this many bytes left.
    Body(u64),
    /// Reading a chunk-size line.
    ChunkSize,
    /// Inside chunk data, counting its trailing CRLF.
    ChunkData(u64),
    /// Reading trailer lines after the last chunk.
    Trailer,
    /// Boundaries are lost; nothing more is scanned.
    Lost,
}

/// Follows request boundaries on one connection.
#[derive(Debug)]
pub struct FramingScanner {
    state: State,
    /// A line split across reads. Bounded by `line_limit`.
    line: Vec<u8>,
    line_limit: usize,
    /// True once the request line of the current head was seen.
    in_head: bool,
    content_length: Option<u64>,
    has_content_length: bool,
    has_transfer_encoding: bool,
    /// The current head has a `Content-Length` this scanner cannot use.
    bad_length: bool,
    heads: u64,
    ambiguous_from: Option<u64>,
    /// Stop after one chunked body instead of following a whole connection.
    body_only: bool,
}

impl FramingScanner {
    pub fn new(line_limit: usize) -> Self {
        FramingScanner {
            state: State::Head,
            line: Vec::new(),
            line_limit,
            in_head: false,
            content_length: None,
            has_content_length: false,
            has_transfer_encoding: false,
            bad_length: false,
            heads: 0,
            ambiguous_from: None,
            body_only: false,
        }
    }

    /// A scanner for one chunked message body, starting at its first chunk.
    pub fn for_chunked_body(line_limit: usize) -> Self {
        FramingScanner {
            state: State::ChunkSize,
            body_only: true,
            ..FramingScanner::new(line_limit)
        }
    }

    /// With [`FramingScanner::for_chunked_body`]: the body is complete.
    pub fn body_done(&self) -> bool {
        self.body_only && self.state == State::Head
    }

    /// True when the scanned bytes were malformed.
    pub fn is_lost(&self) -> bool {
        self.state == State::Lost
    }

    /// Number of complete request heads seen so far.
    pub fn heads(&self) -> u64 {
        self.heads
    }

    /// The first request (counted from 1) that must be rejected, if any.
    pub fn ambiguous_from(&self) -> Option<u64> {
        self.ambiguous_from
    }

    /// True while a request head has started but not finished.
    pub fn in_partial_head(&self) -> bool {
        self.state == State::Head && (self.in_head || !self.line.is_empty())
    }

    /// Bytes left of the current `Content-Length` body.
    #[cfg(any(fuzzing, test))]
    pub(crate) fn body_left(&self) -> u64 {
        match self.state {
            State::Body(left) => left,
            _ => 0,
        }
    }

    /// Scan the next bytes. Returns how many were used, which is less than all
    /// of them only after an error or at the end of a single chunked body.
    pub fn feed(&mut self, input: &[u8]) -> usize {
        self.feed_with(input, |_| {})
    }

    /// Like [`FramingScanner::feed`], passing the content of chunks to `on_data`.
    pub fn feed_with(&mut self, input: &[u8], mut on_data: impl FnMut(&[u8])) -> usize {
        let mut data = input;
        while !data.is_empty() && !self.body_done() {
            match self.state {
                State::Lost => break,
                State::Body(left) => {
                    let (rest, left) = skip(data, left);
                    data = rest;
                    self.state = if left == 0 {
                        State::Head
                    } else {
                        State::Body(left)
                    };
                }
                State::ChunkData(left) if left > 2 => {
                    let (rest, left_content) = skip(data, left - 2);
                    on_data(&data[..data.len() - rest.len()]);
                    data = rest;
                    self.state = State::ChunkData(left_content + 2);
                }
                State::ChunkData(left) => {
                    let (expected, next) = match left {
                        2 => (b'\r', State::ChunkData(1)),
                        _ => (b'\n', State::ChunkSize),
                    };
                    if data[0] != expected {
                        self.lose();
                        break;
                    }
                    data = &data[1..];
                    self.state = next;
                }
                State::Head | State::ChunkSize | State::Trailer => {
                    let newline = data.iter().position(|&b| b == b'\n');
                    let end = newline.map_or(data.len(), |pos| pos + 1);
                    let (part, rest) = data.split_at(end);
                    data = rest;
                    if self.line.len() + part.len() > self.line_limit {
                        // Hyper rejects heads this large on its own.
                        self.lose();
                        break;
                    }
                    if newline.is_none() {
                        self.line.extend_from_slice(part);
                    } else if self.line.is_empty() {
                        self.on_line(part);
                    } else {
                        let mut line = std::mem::take(&mut self.line);
                        line.extend_from_slice(part);
                        self.on_line(&line);
                        // Keep the allocation for the next split line.
                        line.clear();
                        self.line = line;
                    }
                }
            }
        }
        input.len() - data.len()
    }

    /// Handle one complete line, including its line ending.
    fn on_line(&mut self, raw: &[u8]) {
        let without_lf = raw.strip_suffix(b"\n").unwrap_or(raw);
        let (line, crlf) = match without_lf.strip_suffix(b"\r") {
            Some(line) => (line, true),
            None => (without_lf, false),
        };
        match self.state {
            State::Head => self.on_head_line(line),
            // Hyper requires CRLF inside a chunked body.
            State::ChunkSize | State::Trailer if !crlf => self.lose(),
            State::ChunkSize => match parse_chunk_size(line) {
                Some(0) => self.state = State::Trailer,
                Some(size) => match size.checked_add(2) {
                    Some(with_crlf) => self.state = State::ChunkData(with_crlf),
                    None => self.lose(),
                },
                None => self.lose(),
            },
            State::Trailer => {
                if line.is_empty() {
                    self.state = State::Head;
                }
            }
            State::Body(_) | State::ChunkData(_) | State::Lost => {}
        }
    }

    fn on_head_line(&mut self, line: &[u8]) {
        if !self.in_head {
            // Blank lines before a request line are ignored (RFC 9112 §2.2).
            self.in_head = !line.is_empty();
            return;
        }
        if line.is_empty() {
            self.finish_head();
            return;
        }
        let Some(colon) = line.iter().position(|&b| b == b':') else {
            return;
        };
        let name = line[..colon].trim_ascii();
        if name.eq_ignore_ascii_case(b"transfer-encoding") {
            self.has_transfer_encoding = true;
        } else if name.eq_ignore_ascii_case(b"content-length") {
            let parsed = parse_decimal(line[colon + 1..].trim_ascii());
            if parsed.is_none() || (self.has_content_length && parsed != self.content_length) {
                self.bad_length = true;
            }
            self.has_content_length = true;
            self.content_length = parsed;
        }
    }

    fn finish_head(&mut self) {
        self.heads += 1;
        if self.has_content_length && self.has_transfer_encoding {
            self.mark_ambiguous_from(self.heads);
        }
        if self.bad_length {
            self.lose();
        } else if self.has_transfer_encoding {
            // Hyper rejects a request whose final coding is not `chunked`.
            self.state = State::ChunkSize;
        } else {
            self.state = match self.content_length {
                Some(len) if len > 0 => State::Body(len),
                _ => State::Head,
            };
        }
        self.in_head = false;
        self.content_length = None;
        self.has_content_length = false;
        self.has_transfer_encoding = false;
        self.bad_length = false;
    }

    /// Stop scanning and reject every request after the last complete head.
    fn lose(&mut self) {
        self.state = State::Lost;
        self.line = Vec::new();
        self.mark_ambiguous_from(self.heads + 1);
    }

    fn mark_ambiguous_from(&mut self, head: u64) {
        self.ambiguous_from.get_or_insert(head);
    }
}

fn skip(data: &[u8], left: u64) -> (&[u8], u64) {
    let take = left.min(data.len() as u64);
    (&data[take as usize..], left - take)
}

fn parse_decimal(value: &[u8]) -> Option<u64> {
    if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(value).ok()?.parse().ok()
}

fn parse_chunk_size(line: &[u8]) -> Option<u64> {
    let size = line.split(|&b| b == b';').next()?.trim_ascii();
    if size.is_empty() || !size.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    u64::from_str_radix(std::str::from_utf8(size).ok()?, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GET: &str = "GET / HTTP/1.1\r\nHost: x\r\n\r\n";
    const AMBIGUOUS: &str =
        "POST / HTTP/1.1\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\n\r\n";

    /// Scan `input` whole and split at every size; all must agree.
    fn scan(input: &str) -> (u64, Option<u64>) {
        let run = |step: usize| {
            let mut scanner = FramingScanner::new(1024);
            for part in input.as_bytes().chunks(step) {
                scanner.feed(part);
            }
            (scanner.heads(), scanner.ambiguous_from())
        };
        let whole = run(input.len());
        for step in 1..input.len() {
            assert_eq!(run(step), whole, "step {step}");
        }
        whole
    }

    #[test]
    fn plain_and_pipelined_requests_are_counted() {
        assert_eq!(scan(GET), (1, None));
        assert_eq!(scan(&format!("{GET}\r\n{GET}{GET}")), (3, None));
    }

    #[test]
    fn ambiguous_head_is_found_after_any_kind_of_request() {
        assert_eq!(scan(AMBIGUOUS), (1, Some(1)));
        assert_eq!(scan(&format!("{GET}{AMBIGUOUS}")), (2, Some(2)));
        let sized = "POST / HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello";
        assert_eq!(scan(&format!("{sized}{AMBIGUOUS}")), (2, Some(2)));
        let chunked = "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n\
                       5;ext=1\r\nhello\r\n0\r\nX-Trailer: 1\r\n\r\n";
        assert_eq!(scan(&format!("{chunked}{AMBIGUOUS}")), (2, Some(2)));
    }

    #[test]
    fn bare_lf_line_endings_do_not_hide_ambiguous_framing() {
        assert_eq!(scan(&AMBIGUOUS.replace("\r\n", "\n")), (1, Some(1)));
    }

    #[test]
    fn body_bytes_that_look_like_a_head_are_not_scanned() {
        let body = format!(
            "POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n{AMBIGUOUS}",
            AMBIGUOUS.len()
        );
        assert_eq!(scan(&format!("{body}{GET}")), (2, None));
    }

    #[test]
    fn single_chunked_body_ends_exactly_after_its_trailers() {
        let body = b"5\r\nhello\r\n0\r\nX: 1\r\n\r\n";
        let input = [&body[..], b"HTTP/1.1 200 OK\r\n"].concat();
        for step in 1..input.len() {
            let mut scanner = FramingScanner::for_chunked_body(64);
            let used: usize = input.chunks(step).map(|part| scanner.feed(part)).sum();
            assert_eq!(used, body.len(), "step {step}");
            assert!(scanner.body_done() && !scanner.is_lost());
        }
        let mut scanner = FramingScanner::for_chunked_body(64);
        scanner.feed(b"xyz\r\n");
        assert!(scanner.is_lost() && !scanner.body_done());
    }

    #[test]
    fn chunk_contents_are_reported_and_chunk_ends_are_checked() {
        let body = b"5;x\r\nhello\r\n1\r\n \r\nA\r\n0123456789\r\n0\r\n\r\n";
        for step in 1..=body.len() {
            let mut scanner = FramingScanner::for_chunked_body(64);
            let mut content = Vec::new();
            for part in body.chunks(step) {
                scanner.feed_with(part, |data| content.extend_from_slice(data));
            }
            assert_eq!(content, b"hello 0123456789", "step {step}");
            assert!(scanner.body_done());
        }
        for bad in [
            "5\r\nhelloXX0\r\n\r\n",
            "5\r\nhello\r0\r\n\r\n",
            "5\r\nhello\n0\r\n\r\n",
        ] {
            let mut scanner = FramingScanner::for_chunked_body(64);
            scanner.feed(bad.as_bytes());
            assert!(scanner.is_lost(), "{bad:?}");
        }
    }

    #[test]
    fn unparseable_framing_fails_closed() {
        let bad = "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n";
        assert_eq!(scan(&format!("{bad}{GET}")), (1, Some(2)));
        let mut scanner = FramingScanner::new(16);
        scanner.feed(b"GET /a-very-long-request-target HTTP/1.1\r\n");
        assert_eq!(scanner.ambiguous_from(), Some(1));
        assert!(!scanner.in_partial_head());
    }
}
