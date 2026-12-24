//! Tiny no-deps HTTP helpers shared by `serve` and `collect`.
//!
//! We speak just enough HTTP/1.1 to serve JSON, Prometheus text, an embedded
//! HTML page, and Server-Sent Events. No framework, no async runtime, no
//! third-party dependencies.

use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Max bytes accepted in the request head before giving up. Anything larger
/// than this is either a malformed client or a probe.
const MAX_HEADER_BYTES: usize = 8192;

/// RAII permit for the connection-thread budget. Dropping decrements the
/// in-flight counter.
pub struct Permit {
    counter: Arc<AtomicUsize>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Bounded slot reservation. Returns `Some(Permit)` when a slot is free, or
/// `None` when all `max` slots are already busy.
pub fn try_acquire(counter: &Arc<AtomicUsize>, max: usize) -> Option<Permit> {
    let prev = counter.fetch_add(1, Ordering::Relaxed);
    if prev >= max {
        counter.fetch_sub(1, Ordering::Relaxed);
        return None;
    }
    Some(Permit {
        counter: Arc::clone(counter),
    })
}

/// Default cap for concurrent HTTP connection handlers per server.
pub const MAX_INFLIGHT: usize = 16;

/// Longest a client may take to send its whole request head. The socket's read
/// timeout only bounds each individual read, so without this a client sending
/// one byte at a time could hold a handler slot for hours.
const HEAD_DEADLINE: Duration = Duration::from_secs(15);

/// Read from `stream` into a fresh buffer until `\r\n\r\n` is seen, EOF,
/// [`MAX_HEADER_BYTES`] is reached, or [`HEAD_DEADLINE`] passes. Returns the
/// bytes read so far.
pub fn read_request_head(stream: &mut impl Read) -> Vec<u8> {
    read_head_within(stream, HEAD_DEADLINE)
}

fn read_head_within(stream: &mut impl Read, deadline: Duration) -> Vec<u8> {
    let started = Instant::now();
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    // High-water mark of bytes already scanned for the terminator. Each new
    // chunk only re-checks from `scanned - 3`, so a terminator straddling a
    // read boundary is still caught while the search stays O(total bytes).
    let mut scanned = 0usize;
    while buf.len() < MAX_HEADER_BYTES && started.elapsed() < deadline {
        // Never read more than the remaining budget, so `buf` is capped at
        // exactly MAX_HEADER_BYTES rather than overshooting by up to a chunk.
        let want = (MAX_HEADER_BYTES - buf.len()).min(chunk.len());
        let n = match stream.read(&mut chunk[..want]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        buf.extend_from_slice(&chunk[..n]);
        let from = scanned.saturating_sub(3);
        if buf[from..].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        scanned = buf.len();
    }
    buf
}

/// Build a full HTTP/1.1 response with `Connection: close` and permissive CORS.
pub fn http_response(status: &str, content_type: &str, body: &str) -> Vec<u8> {
    let len = body.len();
    format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {len}\r\n\
         Connection: close\r\n\
         Access-Control-Allow-Origin: *\r\n\
         \r\n\
         {body}"
    )
    .into_bytes()
}

/// Extract the request path from a raw HTTP request buffer.
///
/// Parses the first line: `METHOD /path HTTP/1.1\r\n...`. Returns `None` on
/// malformed input. Path is copied into an owned `String`.
pub fn extract_path(buf: &[u8]) -> Option<String> {
    let line_end = buf.iter().position(|&b| b == b'\r').unwrap_or(buf.len());
    let line = std::str::from_utf8(&buf[..line_end]).ok()?;
    let mut parts = line.splitn(3, ' ');
    parts.next()?; // method
    let path = parts.next()?;
    Some(path.to_string())
}

/// Constant-time comparison of a presented bearer token against the expected
/// one. Avoids leaking the length of the matching prefix via early-return
/// timing — `&str`'s `==` short-circuits on the first mismatching byte, which a
/// networked attacker can exploit to recover the token byte-by-byte.
///
/// The length check still reveals whether the lengths match, which is
/// acceptable for fixed-length secrets; the byte loop runs in time proportional
/// only to the (public) expected length.
pub fn constant_time_eq(presented: Option<&str>, expected: &str) -> bool {
    let Some(presented) = presented else {
        return false;
    };
    let (a, b) = (presented.as_bytes(), expected.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Value of the `Authorization` header of a raw request, if there is one.
fn authorization(buf: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(buf).ok()?;
    text.split("\r\n")
        .take_while(|line| !line.is_empty()) // end of headers
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .map(|(_, value)| value.trim())
}

/// Look for a bearer token in the `Authorization` header of a raw request.
///
/// Case-insensitive on the header name, trims whitespace around the token.
/// Returns `None` if the header is absent or malformed.
pub fn extract_bearer(buf: &[u8]) -> Option<&str> {
    authorization(buf)?.strip_prefix("Bearer ").map(str::trim)
}

/// The password from an HTTP Basic `Authorization` header. The user name is
/// ignored.
fn extract_basic_password(buf: &[u8]) -> Option<String> {
    let (scheme, credentials) = authorization(buf)?.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = String::from_utf8(decode_base64(credentials.trim())?).ok()?;
    let (_user, password) = decoded.split_once(':')?;
    Some(password.to_string())
}

fn decode_base64(s: &str) -> Option<Vec<u8>> {
    let s = s.trim_end_matches('=');
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut pending, mut bits) = (0u32, 0u32);
    for b in s.bytes() {
        let value = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        pending = (pending << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((pending >> bits) as u8);
            pending &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// Whether a request to the dashboard carries `token`: as a bearer token, or as
/// the password of HTTP Basic auth. A browser can't be told to send a bearer
/// token, but it asks for a Basic password by itself and then sends it with
/// every request to the site, including the event stream.
pub fn dashboard_authorized(buf: &[u8], token: &str) -> bool {
    constant_time_eq(extract_bearer(buf), token)
        || constant_time_eq(extract_basic_password(buf).as_deref(), token)
}

/// A `401` that makes browsers prompt for the password.
pub fn dashboard_unauthorized() -> Vec<u8> {
    let body = "{\"error\":\"unauthorized\"}";
    format!(
        "HTTP/1.1 401 Unauthorized\r\n\
         WWW-Authenticate: Basic realm=\"power-monitor (any user name, token as password)\", charset=\"UTF-8\"\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {body}",
        body.len()
    )
    .into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A client dripping one byte per read must be cut off by total time, since
    /// no single read ever times out.
    #[test]
    fn dripping_client_is_cut_off_at_the_deadline() {
        struct Drip;
        impl Read for Drip {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                std::thread::sleep(Duration::from_millis(1));
                buf[0] = b'x';
                Ok(1)
            }
        }
        let head = read_head_within(&mut Drip, Duration::from_millis(20));
        assert!(!head.is_empty() && head.len() <= 20, "read {}", head.len());
    }

    #[test]
    fn extract_path_basic() {
        assert_eq!(
            extract_path(b"GET /json HTTP/1.1\r\nHost: localhost\r\n\r\n").as_deref(),
            Some("/json")
        );
    }

    #[test]
    fn extract_path_root() {
        assert_eq!(
            extract_path(b"GET / HTTP/1.1\r\n\r\n").as_deref(),
            Some("/")
        );
    }

    #[test]
    fn extract_path_malformed_returns_none() {
        assert!(extract_path(b"nonsense").is_none());
    }

    #[test]
    fn extract_bearer_present() {
        let req = b"GET /json HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer abc123\r\n\r\n";
        assert_eq!(extract_bearer(req), Some("abc123"));
    }

    #[test]
    fn extract_bearer_case_insensitive_header() {
        let req = b"GET / HTTP/1.1\r\nauthorization: Bearer tok\r\n\r\n";
        assert_eq!(extract_bearer(req), Some("tok"));
    }

    #[test]
    fn extract_bearer_missing_returns_none() {
        let req = b"GET / HTTP/1.1\r\nHost: x\r\n\r\n";
        assert!(extract_bearer(req).is_none());
    }

    #[test]
    fn extract_bearer_wrong_scheme_returns_none() {
        let req = b"GET / HTTP/1.1\r\nAuthorization: Basic ZGVtbw==\r\n\r\n";
        assert!(extract_bearer(req).is_none());
    }

    fn with_auth(value: &str) -> Vec<u8> {
        format!("GET / HTTP/1.1\r\nHost: x\r\nAuthorization: {value}\r\n\r\n").into_bytes()
    }

    #[test]
    fn dashboard_accepts_the_token_as_bearer_or_basic_password() {
        // base64 of "me:s3cret", ":s3cret" and "me:s3cret:x".
        for ok in ["Bearer s3cret", "Basic bWU6czNjcmV0", "basic OnMzY3JldA=="] {
            assert!(dashboard_authorized(&with_auth(ok), "s3cret"), "{ok}");
        }
        assert!(dashboard_authorized(
            &with_auth("Basic bWU6czNjcmV0Ong="),
            "s3cret:x"
        ));
        for bad in [
            "Bearer nope",
            "Basic bWU6bm9wZQ==", // me:nope
            "Basic czNjcmV0",     // s3cret, no colon
            "Basic czNjcmV0Og==", // s3cret: (token as user name)
            "Basic !!!!",
            "Basic",
            "s3cret",
        ] {
            assert!(!dashboard_authorized(&with_auth(bad), "s3cret"), "{bad}");
        }
        assert!(!dashboard_authorized(b"GET / HTTP/1.1\r\n\r\n", "s3cret"));
    }

    #[test]
    fn base64_decodes_every_padding_length() {
        for (encoded, want) in [("", ""), ("eA==", "x"), ("aGk=", "hi"), ("Y2F0", "cat")] {
            assert_eq!(decode_base64(encoded).as_deref(), Some(want.as_bytes()));
        }
        assert_eq!(decode_base64("+/8="), Some(vec![0xFB, 0xFF]));
        assert_eq!(decode_base64("Y2 F0"), None);
    }

    #[test]
    fn constant_time_eq_matches() {
        assert!(constant_time_eq(Some("s3cret"), "s3cret"));
    }

    #[test]
    fn constant_time_eq_rejects_mismatch_and_none() {
        assert!(!constant_time_eq(Some("s3cret"), "s3crit"));
        assert!(!constant_time_eq(Some("short"), "longer-token"));
        assert!(!constant_time_eq(Some(""), "x"));
        assert!(!constant_time_eq(None, "s3cret"));
    }

    #[test]
    fn http_response_contains_headers_and_body() {
        let r = http_response("200 OK", "application/json", "{}");
        let s = std::str::from_utf8(&r).unwrap();
        assert!(s.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(s.contains("Content-Type: application/json\r\n"));
        assert!(s.contains("Content-Length: 2\r\n"));
        assert!(s.ends_with("\r\n\r\n{}"));
    }
}
