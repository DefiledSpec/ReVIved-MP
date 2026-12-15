//! Offline-only virtual asset router and JS <-> Luau IPC envelope framing for WebView2 NUI.
//!
//! Serves verified files directly out of a [`SyncedBundle`] in memory — no temporary HTML files on
//! disk and zero outbound network access (strict CSP + navigation allowlist).

use revived_resources::clean_rel_path;
use revived_resources::http::SyncedBundle;

/// Strict offline CSP preventing plugin HTML/JS from contacting external servers or leaking IPs.
pub const STRICT_CSP: &str = "default-src 'self' 'unsafe-inline'; connect-src 'none'; img-src 'self' data:; font-src 'self' data:; media-src 'self' data:; frame-src 'none'; object-src 'none';";

/// Bootstrap JS injected before any plugin script executes.
/// - Exposes `window.revived.post(channel, payload)` which posts to `window.ipc.postMessage`.
/// - Disables the browser right-click context menu.
/// - Wires `Shift+Escape` as an always-on emergency focus escape back to the game.
pub const BOOTSTRAP_JS: &str = r#"
(function() {
  if (window.revived) return;
  window.revived = Object.freeze({
    post: function(channel, data) {
      if (typeof channel !== 'string' || !window.ipc || typeof window.ipc.postMessage !== 'function') return;
      window.ipc.postMessage(JSON.stringify({ channel: channel, data: data === undefined ? null : data }));
    }
  });
  window.addEventListener('contextmenu', function(e) { e.preventDefault(); }, true);
  window.addEventListener('keydown', function(e) {
    if (e.key === 'Escape' && e.shiftKey) {
      e.preventDefault();
      window.revived.post('__escape', null);
    }
  }, true);
})();
"#;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetResponse {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

/// Resolves custom protocol URLs against a verified [`SyncedBundle`].
#[derive(Clone, Debug, Default)]
pub struct NuiAssetRouter {
    bundle: Option<SyncedBundle>,
}

impl NuiAssetRouter {
    pub fn new(bundle: Option<SyncedBundle>) -> Self {
        Self { bundle }
    }

    pub fn set_bundle(&mut self, bundle: Option<SyncedBundle>) {
        self.bundle = bundle;
    }

    /// Returns the URL to load a plugin's `ui_page` inside WebView2.
    /// On Windows `wry` maps custom scheme `nui` to `http://nui.localhost/...`.
    pub fn page_url(plugin: &str, entry_path: &str) -> String {
        let clean = entry_path.trim_start_matches('/');
        format!("http://nui.localhost/{plugin}/{clean}")
    }

    /// True only for our own offline NUI origin (blocks all external `https://`, `http://`, `file://`, etc.).
    pub fn is_allowed_navigation(url: &str) -> bool {
        url == "about:blank"
            || url.starts_with("nui://")
            || url.starts_with("http://nui.localhost/")
            || url.starts_with("https://nui.localhost/")
    }

    /// Resolves `nui://<plugin>/<path>` or `http(s)://nui.localhost/<plugin>/<path>` from the bundle.
    pub fn resolve(&self, uri: &str) -> AssetResponse {
        let Some(bundle) = &self.bundle else {
            return not_found();
        };
        let Some((plugin, rel)) = split_nui_uri(uri) else {
            return forbidden();
        };
        let Ok(clean) = clean_rel_path(rel) else {
            return forbidden();
        };
        let Some(bytes) = bundle.file_bytes(plugin, &clean) else {
            return not_found();
        };
        AssetResponse {
            status: 200,
            content_type: mime_for(&clean),
            body: bytes.to_vec(),
        }
    }
}

fn not_found() -> AssetResponse {
    AssetResponse { status: 404, content_type: "text/plain", body: b"not found".to_vec() }
}

fn forbidden() -> AssetResponse {
    AssetResponse { status: 403, content_type: "text/plain", body: b"forbidden".to_vec() }
}

/// Parses `nui://localhost/<plugin>/<path>`, `nui://<plugin>/<path>`, or
/// `http(s)://nui.localhost/<plugin>/<path>`, stripping query/fragment.
pub fn split_nui_uri(uri: &str) -> Option<(&str, &str)> {
    let rest = uri
        .strip_prefix("http://nui.localhost/")
        .or_else(|| uri.strip_prefix("https://nui.localhost/"))
        .or_else(|| uri.strip_prefix("nui://localhost/"))
        .or_else(|| uri.strip_prefix("nui://nui.localhost/"))
        .or_else(|| uri.strip_prefix("nui://"))?;
    let no_frag = rest.split('#').next().unwrap_or(rest);
    let no_query = no_frag.split('?').next().unwrap_or(no_frag);
    let (plugin, path) = no_query.split_once('/')?;
    if plugin.is_empty() || path.is_empty() {
        return None;
    }
    Some((plugin, path))
}

pub fn mime_for(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        _ => "application/octet-stream",
    }
}

/// Builds a safe JS snippet that dispatches a `MessageEvent` with validated JSON data.
/// Returns `None` if `json_bytes` is not valid JSON (prevents script injection).
pub fn build_dispatch_js(json_bytes: &[u8]) -> Option<String> {
    let val: serde_json::Value = serde_json::from_slice(json_bytes).ok()?;
    let canonical = serde_json::to_string(&val).ok()?;
    // Escape U+2028/U+2029 line separators and `</script>` just in case.
    let safe = canonical
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
        .replace("</", "<\\/");
    Some(format!("window.dispatchEvent(new MessageEvent('message', {{ data: {safe} }}));"))
}

/// Parses an incoming IPC JSON envelope from `window.revived.post(channel, data)`.
pub fn parse_ipc_envelope(raw: &str) -> Option<(String, Vec<u8>)> {
    if raw.len() > 64 * 1024 {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    let channel = val.get("channel")?.as_str()?.to_string();
    if channel.is_empty() || channel.len() > 64 {
        return None;
    }
    let data = val.get("data").cloned().unwrap_or(serde_json::Value::Null);
    let payload = serde_json::to_vec(&data).ok()?;
    Some((channel, payload))
}

#[cfg(test)]
mod tests {
    use super::*;
    use revived_resources::http::{sync_from_server, ResourceHttpServer};
    use revived_resources::{ClientCache, ResourceRegistry};
    use std::sync::Arc;

    #[test]
    fn router_serves_verified_assets_and_blocks_traversal_and_external_nav() {
        let tmp = tempfile::tempdir().unwrap();
        let plugins = tmp.path().join("plugins");
        let p = plugins.join("shop");
        std::fs::create_dir_all(p.join("ui")).unwrap();
        std::fs::write(
            p.join("plugin.toml"),
            "name = \"shop\"\nui_page = \"ui/index.html\"\nui_files = [\"ui/**\"]\n[capabilities]\nui = true\n",
        )
        .unwrap();
        std::fs::write(p.join("ui/index.html"), "<h1>Hi</h1>").unwrap();
        std::fs::write(p.join("ui/app.js"), "window.revived.post('ping', {ok:true});").unwrap();

        let reg = Arc::new(ResourceRegistry::load_dir(&plugins).unwrap());
        let token = [7; 16];
        let mut srv = ResourceHttpServer::start("127.0.0.1:0", Arc::clone(&reg), token).unwrap();
        let cache = ClientCache::open(tmp.path().join("cache")).unwrap();
        let bundle = sync_from_server(srv.local_addr(), token, reg.manifest_hash, &cache).unwrap();
        srv.stop();

        let router = NuiAssetRouter::new(Some(bundle));

        let html = router.resolve(&NuiAssetRouter::page_url("shop", "ui/index.html"));
        assert_eq!(html.status, 200);
        assert_eq!(html.content_type, "text/html; charset=utf-8");
        assert_eq!(html.body, b"<h1>Hi</h1>");

        // Windows wry reverts `http://nui.localhost/shop/ui/index.html` to `nui://localhost/shop/ui/index.html`
        let wry_win = router.resolve("nui://localhost/shop/ui/index.html");
        assert_eq!(wry_win.status, 200);
        assert_eq!(wry_win.body, b"<h1>Hi</h1>");

        let js = router.resolve("nui://shop/ui/app.js?v=1#top");
        assert_eq!(js.status, 200);
        assert_eq!(js.content_type, "application/javascript; charset=utf-8");

        // Traversal & missing files rejected
        assert_eq!(router.resolve("http://nui.localhost/shop/../secret.txt").status, 403);
        assert_eq!(router.resolve("http://nui.localhost/shop/ui/missing.css").status, 404);

        // External URLs blocked from navigation
        assert!(NuiAssetRouter::is_allowed_navigation("http://nui.localhost/shop/ui/index.html"));
        assert!(!NuiAssetRouter::is_allowed_navigation("https://evil.example.com/"));
        assert!(!NuiAssetRouter::is_allowed_navigation("file:///C:/Windows/win.ini"));
    }

    #[test]
    fn ipc_framing_and_dispatch_js_reject_invalid_json() {
        assert!(build_dispatch_js(b"not json; alert(1)").is_none());
        let js = build_dispatch_js(br#"{"type":"open","cash":500}"#).unwrap();
        assert!(js.contains("MessageEvent('message'"));
        assert!(js.contains("\"cash\":500"));

        let (ch, data) = parse_ipc_envelope(r#"{"channel":"buy","data":{"id":"medkit"}}"#).unwrap();
        assert_eq!(ch, "buy");
        assert_eq!(data, br#"{"id":"medkit"}"#);
        assert!(parse_ipc_envelope(r#"{"channel":"","data":1}"#).is_none());
    }
}
