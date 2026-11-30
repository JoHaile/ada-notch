//! Blocking HTTP GET over the WinRT `HttpClient`.
//! Call only from a thread started with [`crate::worker::spawn`].

use windows::core::{Result, HSTRING};
use windows::Foundation::Uri;
use windows::Storage::Streams::DataReader;
use windows::Web::Http::HttpClient;

pub fn get_string(url: &str) -> Result<String> {
    let client = HttpClient::new()?;
    client
        .DefaultRequestHeaders()?
        .UserAgent()?
        .TryParseAdd(&HSTRING::from("Ada/0.1 (Windows)"))?;
    let uri = Uri::CreateUri(&HSTRING::from(url))?;
    let body = client.GetStringAsync(&uri)?.get()?;
    Ok(body.to_string_lossy())
}

/// Downloads the raw body (e.g. an image). Non-2xx statuses are errors.
pub fn get_bytes(url: &str) -> std::result::Result<Vec<u8>, String> {
    fetch_bytes(url).map_err(|e| e.message())
}

fn fetch_bytes(url: &str) -> Result<Vec<u8>> {
    let client = HttpClient::new()?;
    client
        .DefaultRequestHeaders()?
        .UserAgent()?
        .TryParseAdd(&HSTRING::from("Ada/0.1 (Windows)"))?;
    let uri = Uri::CreateUri(&HSTRING::from(url))?;
    let buffer = client.GetBufferAsync(&uri)?.get()?;
    let reader = DataReader::FromBuffer(&buffer)?;
    let mut bytes = vec![0u8; reader.UnconsumedBufferLength()? as usize];
    reader.ReadBytes(&mut bytes)?;
    Ok(bytes)
}

pub fn get_json(url: &str) -> std::result::Result<serde_json::Value, String> {
    let body = get_string(url).map_err(|e| e.message())?;
    serde_json::from_str(&body).map_err(|e| e.to_string())
}

/// `Authorization` header value for HTTP Basic auth (`Basic base64(user:pass)`).
pub fn basic_auth(user: &str, pass: &str) -> String {
    let mut creds = String::with_capacity(user.len() + 1 + pass.len());
    creds.push_str(user);
    creds.push(':');
    creds.push_str(pass);
    format!("Basic {}", base64_encode(creds.as_bytes()))
}

/// Blocking plain-HTTP GET (no TLS) with explicit timeouts, returning parsed JSON.
///
/// Unlike [`get_json`], this uses `std::net::TcpStream` rather than WinRT
/// `HttpClient`, which has no per-request timeout — a listener that accepts but
/// never responds would stall the caller. Meant for local APIs (loopback).
pub fn get_local_json(url: &str, authorization: Option<&str>, timeout_ms: u64) -> std::result::Result<serde_json::Value, String> {
    let body = http_get(url, authorization, std::time::Duration::from_millis(timeout_ms))?;
    serde_json::from_str(&body).map_err(|e| e.to_string())
}

fn http_get(url: &str, authorization: Option<&str>, timeout: std::time::Duration) -> std::result::Result<String, String> {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    let rest = url.strip_prefix("http://").ok_or("only http:// URLs are supported")?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().map_err(|_| "bad port".to_string())?),
        None => (authority, 80),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');

    let addr = std::net::ToSocketAddrs::to_socket_addrs(&(host, port))
        .map_err(|e| e.to_string())?
        .next()
        .ok_or_else(|| "could not resolve host".to_string())?;
    let mut stream = TcpStream::connect_timeout(&addr, timeout).map_err(|e| e.to_string())?;
    stream.set_read_timeout(Some(timeout)).ok();
    stream.set_write_timeout(Some(timeout)).ok();

    let mut req = String::new();
    req.push_str("GET ");
    req.push_str(path);
    req.push_str(" HTTP/1.1\r\nHost: ");
    req.push_str(authority);
    req.push_str("\r\nConnection: close\r\n");
    req.push_str("User-Agent: Ada/0.1 (Windows)\r\n");
    req.push_str("Accept: application/json\r\n");
    if let Some(auth) = authorization {
        req.push_str("Authorization: ");
        req.push_str(auth);
        req.push_str("\r\n");
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).map_err(|e| e.to_string())?;

    let mut raw = Vec::new();
    // Cap total read: local APIs answer small JSON; a hostile listener must not exhaust memory.
    let mut limited = stream.take(8 * 1024 * 1024);
    limited.read_to_end(&mut raw).map_err(|e| e.to_string())?;
    parse_http_response(&raw)
}

/// Splits status/headers/body, enforces 2xx, un-chunks `Transfer-Encoding: chunked`.
fn parse_http_response(raw: &[u8]) -> std::result::Result<String, String> {
    let split = find_subslice(raw, b"\r\n\r\n").ok_or("malformed HTTP response")?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("bad status line: {status_line}"))?;
    if !(200..300).contains(&status) {
        return Err(format!("HTTP {status}"));
    }
    let mut chunked = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("transfer-encoding") && value.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
        }
    }
    let body = &raw[split + 4..];
    let body = if chunked { decode_chunked(body)? } else { body.to_vec() };
    Ok(String::from_utf8_lossy(&body).into_owned())
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn decode_chunked(mut data: &[u8]) -> std::result::Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let line_end = find_subslice(data, b"\r\n").ok_or("malformed chunk")?;
        let size_str = String::from_utf8_lossy(&data[..line_end]);
        let size_str = size_str.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size_str, 16).map_err(|_| "bad chunk size".to_string())?;
        data = &data[line_end + 2..];
        if size == 0 {
            break;
        }
        if data.len() < size + 2 {
            return Err("truncated chunk".to_string());
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size + 2..];
    }
    Ok(out)
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { B64[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { B64[n as usize & 63] as char } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_roundtrip_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn basic_auth_format() {
        assert_eq!(basic_auth("opencode", "secret"), "Basic b3BlbmNvZGU6c2VjcmV0");
    }

    #[test]
    fn parse_http_response_2xx_and_rejects_others() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}";
        assert_eq!(parse_http_response(raw).unwrap(), "{}");
        assert!(parse_http_response(b"HTTP/1.1 401 Unauthorized\r\n\r\nnope").is_err());
        assert!(parse_http_response(b"garbage").is_err());
    }

    #[test]
    fn parse_http_response_unchunks() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"a\"\r\n1\r\n:\r\n2\r\n1}\r\n0\r\n\r\n";
        let body = parse_http_response(raw).unwrap();
        assert_eq!(body, "{\"a\":1}");
    }

    #[test]
    fn decode_chunked_handles_extensions_and_final_trailer() {
        let data = b"2;foo=bar\r\nhi\r\n1\r\n!\r\n0\r\nX-T: 1\r\n\r\n";
        assert_eq!(decode_chunked(data).unwrap(), b"hi!");
    }
}

/// Percent-encodes a query parameter value.
pub fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}
