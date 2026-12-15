//! Background HTTP resource synchronization worker for the client.
//!
//! Never runs on the game thread: when `Event::ResourceManifest` arrives, `request_sync` spawns a
//! short-lived worker thread to download/verify blobs into the SHA-256 cache and publishes the
//! ready [`SyncedBundle`] into a mailbox polled by the game thread.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use revived_resources::http::{sync_from_server, SyncedBundle};
use revived_resources::ClientCache;

pub struct ResourceSyncClient {
    cache_dir: PathBuf,
    last_requested: Option<[u8; 32]>,
    ready: Arc<Mutex<Option<Result<SyncedBundle, String>>>>,
}

impl ResourceSyncClient {
    pub fn new(cache_dir: PathBuf) -> Self {
        Self {
            cache_dir,
            last_requested: None,
            ready: Arc::new(Mutex::new(None)),
        }
    }

    /// Default client cache directory (`%LOCALAPPDATA%\MyVived\cache`, else temp dir).
    pub fn default_cache_dir() -> PathBuf {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("MyVived")
            .join("cache")
    }

    /// Starts an async background download for `(server_ip, http_port, token, hash)` if not already requested.
    pub fn request_sync(&mut self, server_ip: IpAddr, http_port: u16, token: [u8; 16], hash: [u8; 32]) {
        if http_port == 0 || self.last_requested == Some(hash) {
            return;
        }
        self.last_requested = Some(hash);
        let addr = SocketAddr::new(server_ip, http_port);
        let cache_dir = self.cache_dir.clone();
        let ready = Arc::clone(&self.ready);
        let _ = std::thread::Builder::new()
            .name("revived-res-sync".into())
            .spawn(move || {
                let outcome = ClientCache::open(cache_dir)
                    .and_then(|cache| sync_from_server(addr, token, hash, &cache))
                    .map_err(|e| e.to_string());
                if let Ok(mut slot) = ready.lock() {
                    *slot = Some(outcome);
                }
            });
    }

    /// Non-blocking poll from the game thread. Returns `Some(Ok(bundle))` once verified.
    pub fn take_ready(&self) -> Option<Result<SyncedBundle, String>> {
        self.ready.lock().ok().and_then(|mut s| s.take())
    }

    /// Resets state on disconnect so a reconnect to another server re-syncs cleanly.
    pub fn reset(&mut self) {
        self.last_requested = None;
        if let Ok(mut slot) = self.ready.lock() {
            *slot = None;
        }
    }
}
