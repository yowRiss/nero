//! Gzip compression of responses (CMP-01 to CMP-03).
//!
//! [`negotiate`] decides and adjusts the headers, for both request paths. The
//! general path wraps the response body; the fast path uses [`Gzip`] directly.

use std::cell::RefCell;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use flate2::{Compress, FlushCompress, Status};
use http::header::{
    ACCEPT_ENCODING, ACCEPT_RANGES, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE,
    CONTENT_TYPE, ETAG, VARY,
};
use http::{HeaderMap, HeaderValue, Response, StatusCode};
use http_body::{Body, Frame};
use http_body_util::BodyExt;

use crate::http_util::{body_empty, body_full, box_body, BoxError, ResBody};
use crate::model::Compression;

/// Static files up to this size are compressed whole, so that the result can be
/// cached and has a known length. Larger ones are compressed while they are sent.
pub const WHOLE_FILE_LIMIT: u64 = 1024 * 1024;
/// Compressed bytes collected before a body frame is passed on.
const FRAME_SIZE: usize = 16 * 1024;
/// Idle compressors kept per thread; each holds about 300 KiB.
const MAX_IDLE: usize = 2;

/// What the `Accept-Encoding` headers of a request say about gzip.
#[derive(Clone, Copy, Debug, Default)]
pub struct AcceptEncoding {
    gzip: Option<bool>,
    any: Option<bool>,
}

impl AcceptEncoding {
    pub fn of(headers: &HeaderMap) -> Self {
        let mut accept = AcceptEncoding::default();
        for value in headers.get_all(ACCEPT_ENCODING) {
            accept.add(value.as_bytes());
        }
        accept
    }

    /// Take one header value into account.
    pub fn add(&mut self, value: &[u8]) {
        for item in value.split(|&b| b == b',') {
            let mut parts = item.split(|&b| b == b';').map(<[u8]>::trim_ascii);
            let coding = parts.next().unwrap_or_default();
            let wanted = parts.all(|parameter| match parameter {
                [b'q' | b'Q', b'=', weight @ ..] => std::str::from_utf8(weight)
                    .ok()
                    .and_then(|weight| weight.trim().parse::<f32>().ok())
                    .is_some_and(|weight| weight > 0.0),
                _ => true,
            });
            if coding.eq_ignore_ascii_case(b"gzip") || coding.eq_ignore_ascii_case(b"x-gzip") {
                self.gzip = Some(wanted);
            } else if coding == b"*" {
                self.any = Some(wanted);
            }
        }
    }

    pub fn gzip(self) -> bool {
        self.gzip.or(self.any).unwrap_or(false)
    }
}

/// Decide whether to compress a response with these final headers, and adjust
/// them: `Vary` whenever the answer depends on the client, and the headers of
/// the compressed representation when the result is true.
pub fn negotiate(
    config: &Compression,
    accepted: bool,
    status: StatusCode,
    headers: &mut HeaderMap,
) -> bool {
    if !is_compressible(config, status, headers) {
        return false;
    }
    let varies = headers.get_all(VARY).iter().any(|value| {
        value.as_bytes().split(|&b| b == b',').any(|name| {
            let name = name.trim_ascii();
            name == b"*" || name.eq_ignore_ascii_case(b"accept-encoding")
        })
    });
    if !varies {
        headers.append(VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    if !accepted {
        return false;
    }
    headers.insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    headers.remove(CONTENT_LENGTH);
    // Ranges are only served from the uncompressed file.
    headers.remove(ACCEPT_RANGES);
    // The bytes differ from those the strong validator stands for.
    if let Some(etag) = headers.get(ETAG).map(HeaderValue::as_bytes) {
        if !etag.starts_with(b"W/") {
            match HeaderValue::from_bytes(&[b"W/", etag].concat()) {
                Ok(weak) => headers.insert(ETAG, weak),
                Err(_) => headers.remove(ETAG),
            };
        }
    }
    true
}

/// Give a `304` the validator and `Vary` that the `200` with the headers `full`
/// would have had.
pub fn negotiate_not_modified(
    config: &Compression,
    accepted: bool,
    headers: &mut HeaderMap,
    mut full: HeaderMap,
) {
    negotiate(config, accepted, StatusCode::OK, &mut full);
    for name in [ETAG, VARY] {
        headers.remove(&name);
        for value in full.get_all(&name) {
            headers.append(&name, value.clone());
        }
    }
}

fn is_compressible(config: &Compression, status: StatusCode, headers: &HeaderMap) -> bool {
    let has_other_body = status.is_informational()
        || matches!(
            status,
            StatusCode::NO_CONTENT | StatusCode::PARTIAL_CONTENT | StatusCode::NOT_MODIFIED
        );
    // Digests describe the bytes that were going to be sent.
    let is_fixed = [
        CONTENT_ENCODING.as_str(),
        CONTENT_RANGE.as_str(),
        "content-digest",
        "digest",
        "content-md5",
    ];
    if has_other_body || is_fixed.iter().any(|name| headers.contains_key(*name)) {
        return false;
    }
    let length = headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok()?.trim().parse::<u64>().ok());
    if length.is_some_and(|length| length < config.min_size) {
        return false;
    }
    let content_type = headers.get(CONTENT_TYPE).map(HeaderValue::as_bytes);
    let media_type = content_type
        .and_then(|value| value.split(|&b| b == b';').next())
        .unwrap_or_default()
        .trim_ascii();
    let listed = |known: &String| known.as_bytes().eq_ignore_ascii_case(media_type);
    config.types.iter().any(listed)
        && !headers.get_all(CACHE_CONTROL).iter().any(|value| {
            let mut directives = value.as_bytes().split(|&b| b == b',');
            directives.any(|name| name.trim_ascii().eq_ignore_ascii_case(b"no-transform"))
        })
}

/// A gzip stream. The compressor is reused, because setting one up costs more
/// than compressing a small response.
pub struct Gzip {
    /// `None` once it was returned.
    compress: Option<Compress>,
    level: u32,
    /// Keep the compressor for later streams of this thread.
    reuse: bool,
}

thread_local! {
    static IDLE: RefCell<Vec<(u32, Compress)>> = const { RefCell::new(Vec::new()) };
}

impl Gzip {
    pub fn new(level: u32) -> Self {
        let idle = IDLE.with_borrow_mut(|idle| {
            let index = idle
                .iter()
                .position(|(idle_level, _)| *idle_level == level)?;
            Some(idle.swap_remove(index).1)
        });
        Gzip {
            compress: Some(idle.unwrap_or_else(|| new_compressor(level))),
            level,
            reuse: true,
        }
    }

    /// Compress `input`, appending to `out`. Some of it stays inside until more
    /// input arrives.
    pub fn write(&mut self, input: &[u8], out: &mut Vec<u8>) {
        self.run(input, FlushCompress::None, out);
    }

    /// Append everything written so far, so the client can use it already.
    pub fn flush(&mut self, out: &mut Vec<u8>) {
        self.run(&[], FlushCompress::Sync, out);
    }

    /// Append the rest and the trailer.
    pub fn finish(&mut self, out: &mut Vec<u8>) {
        self.run(&[], FlushCompress::Finish, out);
        let compress = self.compress.take().filter(|_| self.reuse);
        if let Some(mut compress) = compress {
            compress.reset();
            IDLE.with_borrow_mut(|idle| {
                if idle.len() == MAX_IDLE {
                    idle.remove(0);
                }
                idle.push((self.level, compress));
            });
        }
    }

    fn run(&mut self, mut input: &[u8], flush: FlushCompress, out: &mut Vec<u8>) {
        let Some(compress) = &mut self.compress else {
            return;
        };
        loop {
            out.reserve(1024.max(input.len() / 4));
            let before = compress.total_in();
            // The only error is a misuse of the stream, which cannot happen here.
            let status = compress.compress_vec(input, out, flush);
            input = &input[(compress.total_in() - before) as usize..];
            let has_room = out.len() < out.capacity();
            let done = match flush {
                FlushCompress::Finish => matches!(status, Ok(Status::StreamEnd) | Err(_)),
                _ => input.is_empty() && has_room,
            };
            if done || status.is_err() {
                return;
            }
        }
    }
}

fn new_compressor(level: u32) -> Compress {
    const WINDOW_BITS: u8 = 15;
    Compress::new_gzip(flate2::Compression::new(level), WINDOW_BITS)
}

/// Compress a whole body. Meant for threads that rarely do this, so it leaves
/// nothing behind.
pub fn gzip(level: u32, input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() / 3 + 64);
    let mut gzip = Gzip {
        compress: Some(new_compressor(level)),
        level,
        reuse: false,
    };
    gzip.write(input, &mut out);
    gzip.finish(&mut out);
    out
}

/// The headers of the full response, attached to a `304` as an extension.
#[derive(Clone)]
pub struct FullHeaders(pub HeaderMap);

/// Compress a response of the general path when that is possible. `is_static`
/// tells that the body is a file, whose length is known.
pub async fn compress_response(
    config: &Compression,
    accepted: bool,
    is_static: bool,
    mut response: Response<ResBody>,
) -> Response<ResBody> {
    if let Some(FullHeaders(full)) = response.extensions_mut().remove() {
        negotiate_not_modified(config, accepted, response.headers_mut(), full);
        return response;
    }
    let status = response.status();
    let length = response.body().size_hint().exact();
    if !negotiate(config, accepted, status, response.headers_mut()) {
        return response;
    }
    let level = config.level;
    let body = std::mem::replace(response.body_mut(), body_empty());
    if is_static && length.is_some_and(|length| length <= WHOLE_FILE_LIMIT) {
        let read = body.collect().await.map(|body| body.to_bytes());
        let compressed = match read {
            // Up to some milliseconds of work, which would delay other clients.
            Ok(body) => tokio::task::spawn_blocking(move || gzip(level, &body)).await,
            Err(_) => return crate::http_util::error_response(StatusCode::INTERNAL_SERVER_ERROR),
        };
        let compressed = compressed.unwrap_or_default();
        let length = HeaderValue::from(compressed.len());
        response.headers_mut().insert(CONTENT_LENGTH, length);
        *response.body_mut() = body_full(compressed);
    } else {
        *response.body_mut() = box_body(GzipBody {
            inner: body,
            gzip: Gzip::new(level),
            out: Vec::new(),
            unflushed: false,
            finished: false,
        });
    }
    response
}

/// Compresses a body while it is sent. Whatever arrived is passed on as soon as
/// the inner body has to wait, so streamed responses are not held back.
struct GzipBody {
    inner: ResBody,
    gzip: Gzip,
    out: Vec<u8>,
    unflushed: bool,
    finished: bool,
}

impl GzipBody {
    fn frame(&mut self) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let out = std::mem::take(&mut self.out);
        Poll::Ready(Some(Ok(Frame::data(out.into()))))
    }
}

impl Body for GzipBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = &mut *self;
        while !this.finished {
            match Pin::new(&mut this.inner).poll_frame(cx) {
                Poll::Ready(Some(Ok(frame))) => {
                    // Trailers may describe the uncompressed body.
                    if let Ok(data) = frame.into_data() {
                        this.gzip.write(&data, &mut this.out);
                        this.unflushed |= !data.is_empty();
                    }
                    if this.out.len() >= FRAME_SIZE {
                        return this.frame();
                    }
                }
                Poll::Ready(Some(Err(err))) => {
                    this.finished = true;
                    return Poll::Ready(Some(Err(err)));
                }
                Poll::Ready(None) => {
                    this.finished = true;
                    this.gzip.finish(&mut this.out);
                    return this.frame();
                }
                Poll::Pending => {
                    if !this.unflushed {
                        return Poll::Pending;
                    }
                    this.unflushed = false;
                    this.gzip.flush(&mut this.out);
                    return this.frame();
                }
            }
        }
        Poll::Ready(None)
    }

    fn is_end_stream(&self) -> bool {
        self.finished
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    fn accepts(value: &str) -> bool {
        let mut accept = AcceptEncoding::default();
        accept.add(value.as_bytes());
        accept.gzip()
    }

    #[test]
    fn accept_encoding_is_understood() {
        for value in [
            "gzip",
            "gzip, deflate, br, zstd",
            "br;q=1.0, GZIP;q=0.5",
            "x-gzip",
            "*",
            "deflate, *;q=0.1",
        ] {
            assert!(accepts(value), "{value}");
        }
        for value in [
            "",
            "identity",
            "br",
            "gzip;q=0",
            "gzip; q=0.000",
            "gzip;q=0, *",
            "*;q=0",
            "gzip;q=x",
            "notgzip",
        ] {
            assert!(!accepts(value), "{value}");
        }
    }

    fn config() -> Compression {
        Compression {
            min_size: 1000,
            level: 5,
            types: vec!["text/html".into()],
        }
    }

    fn headers(raw: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in raw {
            map.append(*name, value.parse().unwrap());
        }
        map
    }

    const HTML: (&str, &str) = ("content-type", "Text/HTML; charset=utf-8");

    #[test]
    fn headers_describe_the_compressed_representation() {
        let mut map = headers(&[
            HTML,
            ("content-length", "1000"),
            ("etag", "\"a\""),
            ("accept-ranges", "bytes"),
            ("vary", "Origin"),
        ]);
        let mut identity = map.clone();
        assert!(!negotiate(&config(), false, StatusCode::OK, &mut identity));
        assert_eq!(identity.get(ETAG).unwrap(), "\"a\"");
        assert_eq!(identity.get(CONTENT_LENGTH).unwrap(), "1000");
        assert_eq!(identity.get_all(VARY).iter().count(), 2);

        assert!(negotiate(&config(), true, StatusCode::OK, &mut map));
        assert_eq!(map.get(ETAG).unwrap(), "W/\"a\"");
        assert_eq!(map.get(CONTENT_ENCODING).unwrap(), "gzip");
        assert_eq!(map.get_all(VARY).iter().count(), 2);
        assert!(!map.contains_key(CONTENT_LENGTH) && !map.contains_key(ACCEPT_RANGES));

        let mut varies = headers(&[HTML, ("vary", "origin, accept-encoding")]);
        assert!(negotiate(&config(), true, StatusCode::OK, &mut varies));
        assert_eq!(varies.get_all(VARY).iter().count(), 1);
    }

    #[test]
    fn unsuitable_responses_are_left_alone() {
        for raw in [
            &[HTML, ("content-length", "999")][..],
            &[HTML, ("content-encoding", "br")],
            &[HTML, ("content-range", "bytes 0-1/2")],
            &[HTML, ("cache-control", "public, No-Transform")],
            &[HTML, ("content-digest", "sha-256=:x:")],
            &[("content-type", "image/png")],
            &[("content-length", "5000")],
        ] {
            let mut map = headers(raw);
            assert!(!negotiate(&config(), true, StatusCode::OK, &mut map));
            assert_eq!(map, headers(raw));
        }
        for status in [204, 206, 304] {
            let status = StatusCode::from_u16(status).unwrap();
            assert!(!negotiate(&config(), true, status, &mut headers(&[HTML])));
        }
    }

    #[test]
    fn streams_can_be_read_back_after_every_flush() {
        let text = "hello gzip ".repeat(20_000);
        for level in [1, 5, 9] {
            // The second round uses a returned compressor.
            for _ in 0..2 {
                let mut out = Vec::new();
                let mut gzip = Gzip::new(level);
                let (mut sent, mut read) = (0, String::new());
                for part in text.as_bytes().chunks(70_001) {
                    gzip.write(part, &mut out);
                    gzip.flush(&mut out);
                    sent += part.len();
                    read.clear();
                    // The stream is unfinished, but all data so far is there.
                    let _ = flate2::read::GzDecoder::new(&out[..]).read_to_string(&mut read);
                    assert_eq!(read, text[..sent]);
                }
                gzip.finish(&mut out);
                read.clear();
                let mut decoder = flate2::read::GzDecoder::new(&out[..]);
                decoder.read_to_string(&mut read).unwrap();
                assert_eq!(read, text);
            }
        }
        let mut read = Vec::new();
        let empty = super::gzip(5, b"");
        assert_eq!(
            flate2::read::GzDecoder::new(&empty[..])
                .read_to_end(&mut read)
                .unwrap(),
            0
        );
    }
}
