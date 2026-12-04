//! Minimal HTTP/1.1 for the bridge: one request per connection, then close.

use std::collections::HashMap;
use std::io::{Read, Write};

/// Largest header block accepted before the request is refused.
const MAX_HEADER_BYTES: usize = 65536;

/// A parsed request. Header names are lower-cased.
#[derive(Debug, Clone, Default)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl Request {
    /// Header value by case-insensitive name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

/// A response the bridge writes back, always with CORS headers and
/// `Connection: close`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub body: String,
}

impl Response {
    pub fn text(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            content_type: "text/plain",
            body: body.into(),
        }
    }

    pub fn json(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: body.into(),
        }
    }
}

/// CORS for the web till, which calls the bridge from its own HTTPS origin.
/// `Access-Control-Allow-Private-Network` answers Chrome's Private Network
/// Access preflight (a public page calling a loopback address).
pub(crate) const CORS_HEADERS: &str = "Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
     Access-Control-Allow-Headers: Content-Type, X-Printer-Cups-Name, X-Printer-Host, X-Printer-Port\r\n\
     Access-Control-Allow-Private-Network: true\r\n\
     Vary: Origin\r\n";

/// `Access-Control-Allow-Origin`: the caller's origin echoed back (ADR 0075 —
/// whether the site may act is decided by the bridge, not the browser, and the
/// web till must be able to read a refusal), or `*` when there is none.
fn allow_origin_header(origin: Option<&str>) -> String {
    let echoed = origin
        .map(str::trim)
        .filter(|o| !o.is_empty() && o.len() <= 300 && o.chars().all(|c| c.is_ascii_graphic()));
    format!("Access-Control-Allow-Origin: {}\r\n", echoed.unwrap_or("*"))
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "Error",
    }
}

pub(crate) fn write_response<W: Write>(
    out: &mut W,
    response: &Response,
    origin: Option<&str>,
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         {allow}\
         {CORS_HEADERS}\
         Content-Length: {len}\r\n\
         Connection: close\r\n\
         Content-Type: {ctype}\r\n\r\n",
        status = response.status,
        reason = reason_phrase(response.status),
        allow = allow_origin_header(origin),
        len = response.body.len(),
        ctype = response.content_type,
    );
    out.write_all(head.as_bytes())?;
    out.write_all(response.body.as_bytes())?;
    out.flush()
}

pub(crate) fn read_request<R: Read>(stream: &mut R) -> std::io::Result<Request> {
    let mut buf = Vec::with_capacity(8192);
    let mut chunk = [0u8; 8192];

    let (body_start, content_length, mut request) = loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "connection closed before HTTP headers completed",
            ));
        }
        buf.extend_from_slice(&chunk[..n]);

        let header_end = match find_header_end(&buf) {
            Some(i) => i,
            None => {
                if buf.len() > MAX_HEADER_BYTES {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "HTTP headers too large",
                    ));
                }
                continue;
            }
        };

        let sep_len = if buf[header_end..].starts_with(b"\r\n\r\n") {
            4
        } else {
            2
        };
        let body_start = header_end + sep_len;
        let header_text = String::from_utf8_lossy(&buf[..header_end]);
        let mut lines = header_text.lines();
        let request_line = lines.next().unwrap_or("");
        let parts: Vec<&str> = request_line.split_whitespace().collect();
        if parts.len() < 2 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "bad request line",
            ));
        }

        let mut headers = HashMap::new();
        let mut content_length = 0usize;
        for line in lines {
            if line.is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                if k.trim().eq_ignore_ascii_case("content-length") {
                    content_length = v.trim().parse().unwrap_or(0);
                }
            }
        }

        let request = Request {
            method: parts[0].to_string(),
            path: parts[1].to_string(),
            headers,
            body: Vec::new(),
        };
        break (body_start, content_length, request);
    };

    while buf.len() < body_start + content_length {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!(
                    "connection closed with {}/{} body bytes",
                    buf.len().saturating_sub(body_start),
                    content_length
                ),
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
    }

    request.body = buf[body_start..body_start + content_length].to_vec();
    Ok(request)
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .or_else(|| buf.windows(2).position(|w| w == b"\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn parses_request_line_headers_and_body() {
        let raw = b"POST /print HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Printer-Cups-Name: XP-80C\r\nContent-Length: 3\r\n\r\nabc";
        let req = read_request(&mut Cursor::new(&raw[..])).unwrap();
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/print");
        assert_eq!(req.header("X-PRINTER-CUPS-NAME"), Some("XP-80C"));
        assert_eq!(req.body, b"abc");
    }

    #[test]
    fn accepts_bare_newline_separator() {
        let raw = b"GET /health HTTP/1.1\nHost: x\n\n";
        let req = read_request(&mut Cursor::new(&raw[..])).unwrap();
        assert_eq!(req.path, "/health");
        assert!(req.body.is_empty());
    }

    #[test]
    fn short_body_is_an_error() {
        let raw = b"POST /print HTTP/1.1\r\nContent-Length: 10\r\n\r\nabc";
        assert!(read_request(&mut Cursor::new(&raw[..])).is_err());
    }

    #[test]
    fn oversized_headers_are_refused() {
        let mut raw = b"GET / HTTP/1.1\r\nX: ".to_vec();
        raw.extend(std::iter::repeat(b'a').take(MAX_HEADER_BYTES + 10));
        assert!(read_request(&mut Cursor::new(raw)).is_err());
    }

    #[test]
    fn response_carries_cors_and_private_network_headers() {
        let mut out = Vec::new();
        write_response(&mut out, &Response::json(200, r#"{"ok":true}"#), None).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(text.contains("Access-Control-Allow-Origin: *\r\n"));
        assert!(text.contains("Vary: Origin\r\n"));
        assert!(text.contains("Access-Control-Allow-Private-Network: true\r\n"));
        assert!(text.contains("Content-Length: 11\r\n"));
        assert!(text.ends_with("\r\n\r\n{\"ok\":true}"));
    }

    #[test]
    fn echoes_a_clean_origin_and_never_a_header_injection() {
        let mut out = Vec::new();
        write_response(&mut out, &Response::text(403, "x"), Some("https://duka.example.co.ke")).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Access-Control-Allow-Origin: https://duka.example.co.ke\r\n"));
        assert!(text.starts_with("HTTP/1.1 403 Forbidden\r\n"));

        let mut out = Vec::new();
        write_response(&mut out, &Response::text(200, "x"), Some("https://a.ke X-Evil: 1")).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Access-Control-Allow-Origin: *\r\n"));
        assert!(!text.contains("X-Evil"));
    }
}
