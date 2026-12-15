//! Lightweight token-gated HTTP/1.1 asset server and SHA-256 verifying client downloader.
//!
//! Uses only `std::net` so neither `revived-server` nor `revived.dll` pulls in an async runtime or
//! heavy HTTP stack.
//!
//! Endpoints:
//! - `GET /manifest.json` -> canonical [`WireManifest`] JSON bytes
//! - `GET /blob/<64-hex-sha256>` -> immutable verified blob bytes
//!
//! Every request must supply `X-Revived-Token: <32-hex>` matching the session token announced in
//! `Event::ResourceManifest`.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use crate::{
    clean_rel_path, hex32, parse_hex32, sha256_bytes, ClientCache, ResourceError, ResourceRegistry, Result, WireManifest,
    MAX_FILE_BYTES, MAX_TOTAL_BYTES,
};

const IO_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HEADER_BYTES: usize = 8192;

/// Hex-encode a 16-byte session auth token.
pub fn hex16(bytes: &[u8; 16]) -> String {
    let mut s = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

/// A running background HTTP resource server bound to a local TCP socket.
pub struct ResourceHttpServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ResourceHttpServer {
    /// Starts serving `registry` on `bind_addr` (e.g. `"0.0.0.0:7778"` or `"127.0.0.1:0"`).
    pub fn start(bind_addr: &str, registry: Arc<ResourceRegistry>, token: [u8; 16]) -> std::io::Result<Self> {
        let listener = TcpListener::bind(bind_addr)?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let token_hex = hex16(&token);

        let thread = std::thread::Builder::new()
            .name("revived-res-http".into())
            .spawn(move || {
                while !stop_flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _peer)) => {
                            let reg = Arc::clone(&registry);
                            let tok = token_hex.clone();
                            let _ = std::thread::Builder::new()
                                .name("revived-res-conn".into())
                                .spawn(move || handle_client(stream, &reg, &tok));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
            })?;

        Ok(Self { addr, stop, thread: Some(thread) })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for ResourceHttpServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn handle_client(mut stream: TcpStream, registry: &ResourceRegistry, expected_token: &str) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

    let Ok(req_line_and_headers) = read_request_headers(&stream) else {
        let _ = write_response(&mut stream, 400, "Bad Request", "text/plain", b"bad request");
        return;
    };
    let mut lines = req_line_and_headers.lines();
    let Some(req_line) = lines.next() else {
        let _ = write_response(&mut stream, 400, "Bad Request", "text/plain", b"empty request");
        return;
    };
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    if method != "GET" {
        let _ = write_response(&mut stream, 405, "Method Not Allowed", "text/plain", b"GET only");
        return;
    }

    let mut auth_ok = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("x-revived-token") && constant_time_eq(v.trim().as_bytes(), expected_token.as_bytes()) {
                auth_ok = true;
            }
        }
    }
    if !auth_ok {
        let _ = write_response(&mut stream, 403, "Forbidden", "text/plain", b"invalid token");
        return;
    }

    if target == "/manifest.json" {
        let _ = write_response(&mut stream, 200, "OK", "application/json", &registry.manifest_json);
    } else if let Some(hex) = target.strip_prefix("/blob/") {
        if let Some(blob) = registry.blob_hex(hex) {
            let _ = write_response(&mut stream, 200, "OK", "application/octet-stream", blob);
        } else {
            let _ = write_response(&mut stream, 404, "Not Found", "text/plain", b"blob not found");
        }
    } else {
        let _ = write_response(&mut stream, 404, "Not Found", "text/plain", b"not found");
    }
}

fn read_request_headers(stream: &TcpStream) -> std::io::Result<String> {
    let mut reader = BufReader::new(stream);
    let mut out = String::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if out.len() + line.len() > MAX_HEADER_BYTES {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "headers too large"));
        }
        out.push_str(&line);
    }
    Ok(out)
}

fn write_response(stream: &mut TcpStream, status: u16, reason: &str, content_type: &str, body: &[u8]) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)?;
    stream.flush()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Verified, fully-downloaded set of client scripts and UI assets for a server session.
#[derive(Clone, Debug)]
pub struct SyncedBundle {
    pub manifest_hash: [u8; 32],
    pub manifest: WireManifest,
    /// `(plugin_name, clean_relative_path) -> verified file bytes`.
    pub files: BTreeMap<(String, String), Vec<u8>>,
}

impl SyncedBundle {
    /// Returns the UTF-8 source of a client script inside `plugin`.
    pub fn script_source(&self, plugin: &str, path: &str) -> Option<&str> {
        let bytes = self.files.get(&(plugin.to_string(), path.to_string()))?;
        std::str::from_utf8(bytes).ok()
    }

    /// Returns the raw bytes of any synced file inside `plugin` (for Phase 3 virtual host serving).
    pub fn file_bytes(&self, plugin: &str, path: &str) -> Option<&[u8]> {
        self.files.get(&(plugin.to_string(), path.to_string())).map(Vec::as_slice)
    }
}

/// Downloads and verifies the server's resource manifest and any missing blobs into `cache`.
pub fn sync_from_server(
    http_addr: SocketAddr,
    token: [u8; 16],
    expected_manifest_hash: [u8; 32],
    cache: &ClientCache,
) -> Result<SyncedBundle> {
    let token_hex = hex16(&token);

    // 1. Load manifest from cache if hash already present, else fetch over HTTP and verify hash.
    let manifest_bytes = if cache.has(&expected_manifest_hash) {
        cache.get(&expected_manifest_hash)?
    } else {
        let bytes = http_get(http_addr, "/manifest.json", &token_hex, MAX_FILE_BYTES)?;
        let actual = sha256_bytes(&bytes);
        if actual != expected_manifest_hash {
            return Err(ResourceError::HashMismatch {
                expected: hex32(&expected_manifest_hash),
                actual: hex32(&actual),
            });
        }
        cache.put(&expected_manifest_hash, &bytes)?;
        bytes
    };

    let manifest: WireManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|e| ResourceError::Json("manifest.json".into(), e.to_string()))?;

    // 2. Download any missing blobs, enforcing total bundle cap and verifying every SHA-256.
    let mut files = BTreeMap::new();
    let mut total: u64 = 0;

    for plugin in &manifest.plugins {
        crate::validate_plugin_name(&plugin.name)?;
        for entry in &plugin.files {
            let clean = clean_rel_path(&entry.path)?;
            if entry.size > MAX_FILE_BYTES {
                return Err(ResourceError::TooBig {
                    path: clean.into(),
                    size: entry.size,
                    limit: MAX_FILE_BYTES,
                });
            }
            total = total.saturating_add(entry.size);
            if total > MAX_TOTAL_BYTES {
                return Err(ResourceError::TooBig {
                    path: clean.into(),
                    size: total,
                    limit: MAX_TOTAL_BYTES,
                });
            }
            let hash = parse_hex32(&entry.sha256).ok_or_else(|| ResourceError::HashMismatch {
                expected: entry.sha256.clone(),
                actual: "<invalid hex>".into(),
            })?;
            let data = if cache.has(&hash) {
                cache.get(&hash)?
            } else {
                let path = format!("/blob/{}", entry.sha256);
                let bytes = http_get(http_addr, &path, &token_hex, MAX_FILE_BYTES)?;
                cache.put(&hash, &bytes)?;
                bytes
            };
            files.insert((plugin.name.clone(), clean), data);
        }
    }

    Ok(SyncedBundle { manifest_hash: expected_manifest_hash, manifest, files })
}

fn http_get(addr: SocketAddr, path: &str, token_hex: &str, max_bytes: u64) -> Result<Vec<u8>> {
    let mut stream = TcpStream::connect_timeout(&addr, IO_TIMEOUT)
        .map_err(|e| ResourceError::Io(path.into(), e))?;
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nX-Revived-Token: {token_hex}\r\nConnection: close\r\n\r\n"
    )
    .map_err(|e| ResourceError::Io(path.into(), e))?;
    stream.flush().map_err(|e| ResourceError::Io(path.into(), e))?;

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).map_err(|e| ResourceError::Io(path.into(), e))?;
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if status_code != 200 {
        return Err(ResourceError::Io(
            path.into(),
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, format!("HTTP status {status_code} for {path}")),
        ));
    }

    let mut content_length: Option<u64> = None;
    let mut header_bytes = status_line.len();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(|e| ResourceError::Io(path.into(), e))?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        header_bytes += n;
        if header_bytes > MAX_HEADER_BYTES {
            return Err(ResourceError::Io(
                path.into(),
                std::io::Error::new(std::io::ErrorKind::InvalidData, "response headers too large"),
            ));
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().ok();
            }
        }
    }

    if let Some(len) = content_length {
        if len > max_bytes {
            return Err(ResourceError::TooBig { path: path.into(), size: len, limit: max_bytes });
        }
    }

    let mut body = Vec::new();
    let mut limited = reader.take(max_bytes + 1);
    limited.read_to_end(&mut body).map_err(|e| ResourceError::Io(path.into(), e))?;
    if body.len() as u64 > max_bytes {
        return Err(ResourceError::TooBig {
            path: path.into(),
            size: body.len() as u64,
            limit: max_bytes,
        });
    }
    if let Some(len) = content_length {
        if body.len() as u64 != len {
            return Err(ResourceError::Io(
                path.into(),
                std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "truncated HTTP body"),
            ));
        }
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_server_and_client_sync_verify_hashes_tokens_and_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let plugins_dir = tmp.path().join("plugins");
        let shop = plugins_dir.join("shop");
        std::fs::create_dir_all(shop.join("client")).unwrap();
        std::fs::create_dir_all(shop.join("ui")).unwrap();
        std::fs::write(
            shop.join("plugin.toml"),
            r#"
name = "shop"
version = "1.0.0"
client_scripts = ["client/main.lua"]
ui_page = "ui/index.html"
ui_files = ["ui/**"]
[capabilities]
ui = true
keybinds = true
"#,
        )
        .unwrap();
        std::fs::write(shop.join("client/main.lua"), "print('shop ready')").unwrap();
        std::fs::write(shop.join("ui/index.html"), "<h1>Shop UI</h1>").unwrap();

        let registry = Arc::new(ResourceRegistry::load_dir(&plugins_dir).unwrap());
        let token = [0x42u8; 16];
        let mut srv = ResourceHttpServer::start("127.0.0.1:0", Arc::clone(&registry), token).unwrap();
        let addr = srv.local_addr();

        // Wrong token must be refused with HTTP 403.
        let cache = ClientCache::open(tmp.path().join("cache")).unwrap();
        assert!(sync_from_server(addr, [0x99; 16], registry.manifest_hash, &cache).is_err());

        // Wrong manifest hash must fail with HashMismatch.
        assert!(matches!(
            sync_from_server(addr, token, [0x11; 32], &cache),
            Err(ResourceError::HashMismatch { .. })
        ));

        // Valid sync fetches and caches manifest + all client/UI files.
        let bundle = sync_from_server(addr, token, registry.manifest_hash, &cache).unwrap();
        assert_eq!(bundle.manifest.plugins.len(), 1);
        assert_eq!(bundle.script_source("shop", "client/main.lua"), Some("print('shop ready')"));
        assert_eq!(bundle.file_bytes("shop", "ui/index.html"), Some(b"<h1>Shop UI</h1>".as_slice()));

        // Stop the HTTP server — a second sync with the same manifest hash succeeds 100% from cache!
        srv.stop();
        let cached = sync_from_server(addr, token, registry.manifest_hash, &cache).unwrap();
        assert_eq!(cached.script_source("shop", "client/main.lua"), Some("print('shop ready')"));
    }
}
