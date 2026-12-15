//! 零第三方依赖的 HTTP/1.1 请求解析器、回环 CSRF `Origin` 门禁、静态资产写出、
//! RFC 7233 `Range` 媒体分段流（`200 OK` / `206 Partial Content`）与 SSE 实时帧工具。

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::json;

const MAX_HEADER_LINES: usize = 128;
const MAX_LINE_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

/// 解析后的单次 HTTP/1.1 请求。
#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub query: BTreeMap<String, String>,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    pub fn json<T: DeserializeOwned>(&self) -> Result<T, HttpError> {
        serde_json::from_slice(&self.body)
            .map_err(|e| HttpError::bad_request(format!("invalid JSON body: {e}")))
    }

    pub fn json_or_default<T: DeserializeOwned + Default>(&self) -> Result<T, HttpError> {
        if self.body.iter().all(u8::is_ascii_whitespace) {
            return Ok(T::default());
        }
        self.json()
    }
}

/// 统一结构化 HTTP 错误，自动渲染为 `{ "error": "<message>" }` JSON 响应。
#[derive(Debug, Clone)]
pub struct HttpError {
    pub status: u16,
    pub message: String,
}

impl HttpError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self { status, message: message.into() }
    }
    pub fn bad_request(message: impl Into<String>) -> Self { Self::new(400, message) }
    pub fn forbidden(message: impl Into<String>) -> Self { Self::new(403, message) }
    pub fn not_found(message: impl Into<String>) -> Self { Self::new(404, message) }
    pub fn method_not_allowed(message: impl Into<String>) -> Self { Self::new(405, message) }
    pub fn conflict(message: impl Into<String>) -> Self { Self::new(409, message) }
    pub fn internal(message: impl Into<String>) -> Self { Self::new(500, message) }
}

/// 标准一次性 HTTP/1.1 响应载荷。
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn html(status: u16, html: &str) -> Self {
        Self::static_asset(status, "text/html; charset=utf-8", html.as_bytes())
    }

    pub fn static_asset(status: u16, content_type: &'static str, bytes: &[u8]) -> Self {
        Self { status, content_type, body: bytes.to_vec() }
    }

    pub fn json<T: Serialize>(status: u16, value: &T) -> Self {
        match serde_json::to_vec(value) {
            Ok(bytes) => Self { status, content_type: "application/json; charset=utf-8", body: bytes },
            Err(e) => Self::from_error(&HttpError::internal(format!("JSON serialize error: {e}"))),
        }
    }

    pub fn from_error(err: &HttpError) -> Self {
        let payload = json!({ "error": err.message });
        Self {
            status: err.status,
            content_type: "application/json; charset=utf-8",
            body: serde_json::to_vec(&payload).unwrap_or_else(|_| b"{\"error\":\"internal error\"}".to_vec()),
        }
    }
}

/// 校验变更类请求（`POST`/`PUT`/`DELETE`）的 `Origin` 头必须属于本机回环（`127.0.0.1`/`localhost`/`[::1]`）。
pub fn verify_csrf_origin(req: &HttpRequest) -> Result<(), HttpError> {
    if !matches!(req.method.as_str(), "POST" | "PUT" | "DELETE" | "PATCH") {
        return Ok(());
    }
    let Some(origin) = req.headers.get("origin") else {
        return Ok(());
    };
    if is_loopback_origin(origin) {
        Ok(())
    } else {
        Err(HttpError::forbidden(format!(
            "cross-origin mutating request from `{origin}` blocked by loopback CSRF guard"
        )))
    }
}

fn is_loopback_origin(raw_origin: &str) -> bool {
    let trimmed = raw_origin.trim();
    let Some(after_scheme) = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = after_scheme.split('/').next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    if let Some(v6_rest) = authority.strip_prefix('[') {
        let Some((v6_host, tail)) = v6_rest.split_once(']') else { return false };
        let port_ok = tail.is_empty()
            || tail.strip_prefix(':').is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
        return port_ok && v6_host == "::1";
    }
    let (host, port_opt) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if let Some(port) = port_opt {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    host.eq_ignore_ascii_case("127.0.0.1") || host.eq_ignore_ascii_case("localhost")
}

/// 从 TCP 套接字读取并解析一条完整的 HTTP/1.1 请求；若对端在发送字节前关闭连接则返回 `Ok(None)`。
pub fn read_http_request(stream: &mut TcpStream) -> Result<Option<HttpRequest>, HttpError> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let mut reader = BufReader::new(stream);

    let Some(req_line) = read_bounded_line(&mut reader)? else { return Ok(None) };
    let trimmed_req = req_line.trim_end_matches(['\r', '\n']);
    if trimmed_req.is_empty() {
        return Ok(None);
    }

    let mut parts = trimmed_req.split_whitespace();
    let method = parts.next().ok_or_else(|| HttpError::bad_request("missing HTTP method"))?.to_ascii_uppercase();
    let raw_target = parts.next().ok_or_else(|| HttpError::bad_request("missing HTTP request target"))?;
    let _version = parts.next().ok_or_else(|| HttpError::bad_request("missing HTTP version"))?;

    let mut headers = BTreeMap::new();
    for _ in 0..MAX_HEADER_LINES {
        let Some(line) = read_bounded_line(&mut reader)? else {
            return Err(HttpError::bad_request("unexpected EOF inside HTTP headers"));
        };
        let clean = line.trim_end_matches(['\r', '\n']);
        if clean.is_empty() {
            break;
        }
        let Some((name, val)) = clean.split_once(':') else {
            return Err(HttpError::bad_request("malformed HTTP header line"));
        };
        headers.insert(name.trim().to_ascii_lowercase(), val.trim().to_string());
    }

    let body = read_request_body(&mut reader, &headers)?;
    let (path, query) = parse_target(raw_target);
    Ok(Some(HttpRequest { method, path, query, headers, body }))
}

/// 将一次性 HTTP/1.1 响应写入套接字并刷新关闭。
pub fn write_http_response(stream: &mut TcpStream, resp: &HttpResponse) -> io::Result<()> {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        resp.status, status_reason(resp.status), resp.content_type, resp.body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(&resp.body)?;
    stream.flush()
}

pub fn write_static_asset(stream: &mut TcpStream, content_type: &'static str, body: &[u8]) -> io::Result<()> {
    write_http_response(stream, &HttpResponse::static_asset(200, content_type, body))
}

/// 支持 RFC 7233 `Range: bytes=start-end` 的本地交付物媒体流式输出（`200 OK` / `206 Partial Content` / `416`）。
pub fn stream_file_with_range(
    stream: &mut TcpStream,
    file_path: &Path,
    mime: &str,
    range_header: Option<&str>,
) -> io::Result<()> {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let mut file = File::open(file_path)?;
    let total = file.metadata()?.len();

    if let Some(raw_range) = range_header.map(str::trim).filter(|s| !s.is_empty()) {
        match parse_byte_range(raw_range, total) {
            Some((start, end)) => {
                let chunk_len = end - start + 1;
                file.seek(SeekFrom::Start(start))?;
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Type: {mime}\r\nContent-Length: {chunk_len}\r\nContent-Range: bytes {start}-{end}/{total}\r\nAccept-Ranges: bytes\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(header.as_bytes())?;
                let mut slice = file.take(chunk_len);
                io::copy(&mut slice, stream)?;
                return stream.flush();
            }
            None => {
                let header = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(header.as_bytes())?;
                return stream.flush();
            }
        }
    }

    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(header.as_bytes())?;
    io::copy(&mut file, stream)?;
    stream.flush()
}

fn parse_byte_range(raw: &str, total: u64) -> Option<(u64, u64)> {
    if total == 0 {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.len() < 6 || !trimmed[..6].eq_ignore_ascii_case("bytes=") {
        return None;
    }
    let first_range = trimmed[6..].split(',').next()?.trim();
    let (start_str, end_str) = first_range.split_once('-')?;
    let (start_str, end_str) = (start_str.trim(), end_str.trim());

    if start_str.is_empty() {
        let suffix_len = end_str.parse::<u64>().ok()?;
        if suffix_len == 0 {
            return None;
        }
        Some((total.saturating_sub(suffix_len), total - 1))
    } else {
        let start = start_str.parse::<u64>().ok()?;
        if start >= total {
            return None;
        }
        let end = if end_str.is_empty() {
            total - 1
        } else {
            end_str.parse::<u64>().ok()?.min(total - 1)
        };
        (start <= end).then_some((start, end))
    }
}

/// 建立 `text/event-stream` 长连接：立即发送 `: connected\n\n`，随后实时推送 `data: <json>\n\n`。
pub fn write_sse_stream(
    mut stream: TcpStream,
    rx: mpsc::Receiver<String>,
    shutting_down: Arc<AtomicBool>,
) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(None);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let preamble = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\n",
        "Cache-Control: no-cache\r\nConnection: close\r\nX-Accel-Buffering: no\r\n\r\n: connected\n\n"
    );
    if stream.write_all(preamble.as_bytes()).is_err() || stream.flush().is_err() {
        return;
    }

    loop {
        if shutting_down.load(Ordering::SeqCst) {
            break;
        }
        match rx.recv_timeout(Duration::from_secs(15)) {
            Ok(json_line) => {
                let clean = json_line.replace(['\r', '\n'], "");
                if write!(stream, "data: {clean}\n\n").is_err() || stream.flush().is_err() {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if shutting_down.load(Ordering::SeqCst) {
                    break;
                }
                if stream.write_all(b": keepalive\n\n").is_err() || stream.flush().is_err() {
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

pub fn split_path_segments(path: &str) -> Vec<&str> {
    path.split('/').filter(|seg| !seg.is_empty()).collect()
}

fn parse_target(raw_target: &str) -> (String, BTreeMap<String, String>) {
    let (raw_path, raw_query) = match raw_target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw_target, None),
    };
    let decoded_segments: Vec<String> = raw_path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|seg| percent_decode(seg, false))
        .collect();
    let normalized_path = if decoded_segments.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", decoded_segments.join("/"))
    };

    let mut query = BTreeMap::new();
    if let Some(q_str) = raw_query {
        for pair in q_str.split('&').filter(|p| !p.is_empty()) {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            query.insert(percent_decode(k, true), percent_decode(v, true));
        }
    }
    (normalized_path, query)
}

pub fn percent_decode(raw: &str, plus_as_space: bool) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' if plus_as_space => { out.push(b' '); i += 1; }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => { out.push(b); i += 1; }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn read_bounded_line<R: BufRead>(reader: &mut R) -> Result<Option<String>, HttpError> {
    let mut buf = Vec::new();
    let n = reader
        .take((MAX_LINE_BYTES + 1) as u64)
        .read_until(b'\n', &mut buf)
        .map_err(|e| HttpError::bad_request(format!("failed reading HTTP line: {e}")))?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > MAX_LINE_BYTES {
        return Err(HttpError::bad_request("HTTP header line exceeds maximum length"));
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

fn read_request_body<R: BufRead>(
    reader: &mut R,
    headers: &BTreeMap<String, String>,
) -> Result<Vec<u8>, HttpError> {
    if headers.get("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
        return read_chunked_body(reader);
    }
    let Some(raw_len) = headers.get("content-length") else { return Ok(Vec::new()) };
    let len = raw_len
        .trim()
        .parse::<usize>()
        .map_err(|_| HttpError::bad_request(format!("invalid Content-Length `{raw_len}`")))?;
    if len == 0 {
        return Ok(Vec::new());
    }
    if len > MAX_BODY_BYTES {
        return Err(HttpError::bad_request(format!("request body length {len} exceeds {MAX_BODY_BYTES}")));
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).map_err(|e| HttpError::bad_request(format!("incomplete HTTP body: {e}")))?;
    Ok(body)
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> Result<Vec<u8>, HttpError> {
    let mut out = Vec::new();
    loop {
        let Some(size_line) = read_bounded_line(reader)? else {
            return Err(HttpError::bad_request("unexpected EOF in chunked body"));
        };
        let hex_part = size_line.trim().split(';').next().unwrap_or_default().trim();
        let chunk_len = usize::from_str_radix(hex_part, 16)
            .map_err(|_| HttpError::bad_request("invalid chunked transfer size"))?;
        if chunk_len == 0 {
            let _ = read_bounded_line(reader)?;
            break;
        }
        if out.len().saturating_add(chunk_len) > MAX_BODY_BYTES {
            return Err(HttpError::bad_request("chunked body exceeds maximum limit"));
        }
        let prev_len = out.len();
        out.resize(prev_len + chunk_len, 0);
        reader.read_exact(&mut out[prev_len..]).map_err(|e| HttpError::bad_request(format!("chunk read: {e}")))?;
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf).map_err(|e| HttpError::bad_request(format!("chunk CRLF: {e}")))?;
    }
    Ok(out)
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        416 => "Range Not Satisfiable",
        _ => "Internal Server Error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_percent_paths_query_ranges_and_csrf_origins() {
        let (path, query) = parse_target("/api/sessions/sess-1/diff?member=worker%201&max=100+20");
        assert_eq!(path, "/api/sessions/sess-1/diff");
        assert_eq!(query.get("member").map(String::as_str), Some("worker 1"));
        assert_eq!(query.get("max").map(String::as_str), Some("100 20"));

        assert!(is_loopback_origin("http://127.0.0.1:7700"));
        assert!(is_loopback_origin("http://localhost:51234"));
        assert!(is_loopback_origin("http://[::1]:7700"));
        assert!(!is_loopback_origin("https://evil.example.com"));
        assert!(!is_loopback_origin("http://127.0.0.1.evil.com:7700"));
        assert!(!is_loopback_origin("null"));

        assert_eq!(parse_byte_range("bytes=0-99", 500), Some((0, 99)));
        assert_eq!(parse_byte_range("bytes=400-", 500), Some((400, 499)));
        assert_eq!(parse_byte_range("bytes=-50", 500), Some((450, 499)));
        assert_eq!(parse_byte_range("bytes=500-600", 500), None);
    }
}
