//! Plugin manifest parsing, content-addressed SHA-256 resource bundling, and verified client caching.
//!
//! A plugin lives in `<plugins_dir>/<name>/` and contains:
//! - `plugin.toml` (optional if `server.lua` exists — falls back to a server-only manifest)
//! - `config.json` (optional server-only JSON configuration, defaults to `{}`)
//! - `server.lua` (or any paths listed in `server_scripts`)
//! - `client/*.lua` / `ui/**` (hashed and indexed for Phase 2/3 client sync)

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};

pub mod http;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Maximum size of a single client script or UI asset (8 MiB).
pub const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// Maximum total size of all client/UI assets served by one server (64 MiB).
pub const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum length of a plugin name (matches `revived_proto::MAX_PLUGIN_NAME`).
pub const MAX_PLUGIN_NAME_LEN: usize = 32;

#[derive(Debug)]
pub enum ResourceError {
    Io(PathBuf, std::io::Error),
    Toml(PathBuf, String),
    Json(PathBuf, String),
    InvalidName(String),
    UnsafePath(String),
    DuplicatePlugin(String),
    MissingFile(PathBuf),
    TooBig { path: PathBuf, size: u64, limit: u64 },
    HashMismatch { expected: String, actual: String },
}

impl fmt::Display for ResourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(p, e) => write!(f, "{}: {e}", p.display()),
            Self::Toml(p, e) => write!(f, "{}: invalid plugin.toml: {e}", p.display()),
            Self::Json(p, e) => write!(f, "{}: invalid config.json: {e}", p.display()),
            Self::InvalidName(n) => write!(f, "invalid plugin name {n:?} (use 1..=32 of a-z, 0-9, '-', '_')"),
            Self::UnsafePath(p) => write!(f, "unsafe relative resource path {p:?}"),
            Self::DuplicatePlugin(n) => write!(f, "duplicate plugin name {n:?}"),
            Self::MissingFile(p) => write!(f, "missing resource file {}", p.display()),
            Self::TooBig { path, size, limit } => write!(f, "{}: {size} bytes exceeds limit {limit}", path.display()),
            Self::HashMismatch { expected, actual } => write!(f, "SHA-256 mismatch: expected {expected}, got {actual}"),
        }
    }
}

impl std::error::Error for ResourceError {}

pub type Result<T> = std::result::Result<T, ResourceError>;

fn default_api_version() -> u32 {
    1
}

fn default_version() -> String {
    "0.1.0".into()
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    #[serde(default)]
    pub natives: Vec<String>,
    #[serde(default)]
    pub ui: bool,
    #[serde(default)]
    pub keybinds: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub name: String,
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default = "default_api_version")]
    pub api_version: u32,
    #[serde(default)]
    pub server_scripts: Vec<String>,
    #[serde(default)]
    pub client_scripts: Vec<String>,
    #[serde(default)]
    pub ui_page: Option<String>,
    #[serde(default)]
    pub ui_files: Vec<String>,
    #[serde(default)]
    pub capabilities: Capabilities,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    ClientScript,
    UiAsset,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientFileEntry {
    pub path: String,
    pub sha256: String,
    pub size: u64,
    pub kind: FileKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WirePluginManifest {
    pub name: String,
    pub version: String,
    pub api_version: u32,
    pub client_scripts: Vec<String>,
    pub ui_page: Option<String>,
    pub capabilities: Capabilities,
    pub files: Vec<ClientFileEntry>,
}

/// Canonical manifest served to joining clients at `/manifest.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireManifest {
    pub api_version: u32,
    pub plugins: Vec<WirePluginManifest>,
}

#[derive(Clone, Debug)]
pub struct LoadedPlugin {
    pub manifest: PluginManifest,
    pub root: PathBuf,
    pub config: serde_json::Value,
    pub server_sources: Vec<(String, String)>,
    pub client_files: Vec<ClientFileEntry>,
}

/// All plugins discovered from a server's `plugins/` directory, plus a content-addressed blob map
/// for client scripts and UI files.
#[derive(Clone, Debug, Default)]
pub struct ResourceRegistry {
    pub plugins: Vec<LoadedPlugin>,
    pub wire_manifest: WireManifest,
    pub manifest_json: Vec<u8>,
    pub manifest_hash: [u8; 32],
    blobs: BTreeMap<[u8; 32], Vec<u8>>,
}

impl ResourceRegistry {
    /// Loads every plugin folder under `dir`. Returns an empty registry if `dir` does not exist.
    pub fn load_dir(dir: &Path) -> Result<Self> {
        if !dir.exists() {
            return Ok(Self::from_loaded(Vec::new(), BTreeMap::new()));
        }
        let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
            .map_err(|e| ResourceError::Io(dir.to_path_buf(), e))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_dir())
            .collect();
        entries.sort();

        let mut loaded = Vec::new();
        let mut seen = BTreeSet::new();
        let mut blobs = BTreeMap::new();
        let mut total_bytes: u64 = 0;

        for folder in entries {
            let Some(plugin) = load_plugin_folder(&folder, &mut blobs, &mut total_bytes)? else {
                continue;
            };
            if !seen.insert(plugin.manifest.name.clone()) {
                return Err(ResourceError::DuplicatePlugin(plugin.manifest.name));
            }
            loaded.push(plugin);
        }

        Ok(Self::from_loaded(loaded, blobs))
    }

    fn from_loaded(plugins: Vec<LoadedPlugin>, blobs: BTreeMap<[u8; 32], Vec<u8>>) -> Self {
        let wire_plugins = plugins
            .iter()
            .filter(|p| !p.client_files.is_empty())
            .map(|p| WirePluginManifest {
                name: p.manifest.name.clone(),
                version: p.manifest.version.clone(),
                api_version: p.manifest.api_version,
                client_scripts: p.manifest.client_scripts.clone(),
                ui_page: p.manifest.ui_page.clone(),
                capabilities: p.manifest.capabilities.clone(),
                files: p.client_files.clone(),
            })
            .collect();
        let wire_manifest = WireManifest { api_version: 1, plugins: wire_plugins };
        let manifest_json = serde_json::to_vec(&wire_manifest).unwrap_or_else(|_| b"{}".to_vec());
        let manifest_hash = sha256_bytes(&manifest_json);
        Self { plugins, wire_manifest, manifest_json, manifest_hash, blobs }
    }

    /// True if at least one plugin ships client scripts or UI files.
    pub fn has_client_assets(&self) -> bool {
        !self.blobs.is_empty()
    }

    /// Looks up a content-addressed client/UI blob by its SHA-256 digest.
    pub fn blob(&self, hash: &[u8; 32]) -> Option<&[u8]> {
        self.blobs.get(hash).map(Vec::as_slice)
    }

    /// Looks up a blob by lowercase hex SHA-256 string (used by HTTP `/blob/<hex>`).
    pub fn blob_hex(&self, hex: &str) -> Option<&[u8]> {
        let hash = parse_hex32(hex)?;
        self.blob(&hash)
    }

    pub fn blob_count(&self) -> usize {
        self.blobs.len()
    }
}

fn load_plugin_folder(
    folder: &Path,
    blobs: &mut BTreeMap<[u8; 32], Vec<u8>>,
    total_bytes: &mut u64,
) -> Result<Option<LoadedPlugin>> {
    let manifest_path = folder.join("plugin.toml");
    let default_server = folder.join("server.lua");
    let manifest = if manifest_path.is_file() {
        let raw = std::fs::read_to_string(&manifest_path).map_err(|e| ResourceError::Io(manifest_path.clone(), e))?;
        toml::from_str::<PluginManifest>(&raw).map_err(|e| ResourceError::Toml(manifest_path.clone(), e.to_string()))?
    } else if default_server.is_file() {
        // Ergonomic fallback: a folder containing `server.lua` (+ optional `config.json`) without `plugin.toml`.
        let name = folder
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        PluginManifest {
            name,
            version: default_version(),
            api_version: default_api_version(),
            server_scripts: vec!["server.lua".into()],
            client_scripts: Vec::new(),
            ui_page: None,
            ui_files: Vec::new(),
            capabilities: Capabilities::default(),
        }
    } else {
        return Ok(None);
    };

    validate_plugin_name(&manifest.name)?;

    let config_path = folder.join("config.json");
    let config = if config_path.is_file() {
        let raw = std::fs::read_to_string(&config_path).map_err(|e| ResourceError::Io(config_path.clone(), e))?;
        serde_json::from_str(&raw).map_err(|e| ResourceError::Json(config_path.clone(), e.to_string()))?
    } else {
        serde_json::json!({})
    };

    let mut server_sources = Vec::new();
    for rel in &manifest.server_scripts {
        let clean = clean_rel_path(rel)?;
        let full = folder.join(&clean);
        if !full.is_file() {
            return Err(ResourceError::MissingFile(full));
        }
        let src = std::fs::read_to_string(&full).map_err(|e| ResourceError::Io(full, e))?;
        server_sources.push((clean, src));
    }

    let mut client_files = Vec::new();
    let mut seen_paths = BTreeSet::new();

    for rel in &manifest.client_scripts {
        let clean = clean_rel_path(rel)?;
        if seen_paths.insert(clean.clone()) {
            let entry = index_blob(folder, &clean, FileKind::ClientScript, blobs, total_bytes)?;
            client_files.push(entry);
        }
    }

    if let Some(page) = &manifest.ui_page {
        let clean = clean_rel_path(page)?;
        if seen_paths.insert(clean.clone()) {
            let entry = index_blob(folder, &clean, FileKind::UiAsset, blobs, total_bytes)?;
            client_files.push(entry);
        }
    }

    for pattern in &manifest.ui_files {
        for rel in expand_pattern(folder, pattern)? {
            if seen_paths.insert(rel.clone()) {
                let entry = index_blob(folder, &rel, FileKind::UiAsset, blobs, total_bytes)?;
                client_files.push(entry);
            }
        }
    }

    Ok(Some(LoadedPlugin {
        manifest,
        root: folder.to_path_buf(),
        config,
        server_sources,
        client_files,
    }))
}

fn index_blob(
    folder: &Path,
    rel: &str,
    kind: FileKind,
    blobs: &mut BTreeMap<[u8; 32], Vec<u8>>,
    total_bytes: &mut u64,
) -> Result<ClientFileEntry> {
    let full = folder.join(rel);
    if !full.is_file() {
        return Err(ResourceError::MissingFile(full));
    }
    let meta = std::fs::metadata(&full).map_err(|e| ResourceError::Io(full.clone(), e))?;
    let size = meta.len();
    if size > MAX_FILE_BYTES {
        return Err(ResourceError::TooBig { path: full, size, limit: MAX_FILE_BYTES });
    }
    let data = std::fs::read(&full).map_err(|e| ResourceError::Io(full.clone(), e))?;
    let hash = sha256_bytes(&data);
    if !blobs.contains_key(&hash) {
        *total_bytes = total_bytes.saturating_add(size);
        if *total_bytes > MAX_TOTAL_BYTES {
            return Err(ResourceError::TooBig { path: full, size: *total_bytes, limit: MAX_TOTAL_BYTES });
        }
        blobs.insert(hash, data);
    }
    Ok(ClientFileEntry {
        path: rel.to_string(),
        sha256: hex32(&hash),
        size,
        kind,
    })
}

fn expand_pattern(folder: &Path, pattern: &str) -> Result<Vec<String>> {
    if let Some(prefix) = pattern.strip_suffix("/**") {
        let clean = clean_rel_path(prefix)?;
        let base = folder.join(&clean);
        if !base.is_dir() {
            return Err(ResourceError::MissingFile(base));
        }
        let mut out = Vec::new();
        walk_files(folder, &base, &mut out)?;
        out.sort();
        Ok(out)
    } else {
        Ok(vec![clean_rel_path(pattern)?])
    }
}

fn walk_files(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<()> {
    for entry in std::fs::read_dir(dir).map_err(|e| ResourceError::Io(dir.to_path_buf(), e))? {
        let entry = entry.map_err(|e| ResourceError::Io(dir.to_path_buf(), e))?;
        let path = entry.path();
        if path.is_dir() {
            walk_files(root, &path, out)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|_| ResourceError::UnsafePath(path.display().to_string()))?;
            let normalized = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            out.push(clean_rel_path(&normalized)?);
        }
    }
    Ok(())
}

/// Validates a plugin name: 1..=32 ASCII lowercase letters, digits, `-` or `_`, starting with alnum.
pub fn validate_plugin_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= MAX_PLUGIN_NAME_LEN
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    if ok {
        Ok(())
    } else {
        Err(ResourceError::InvalidName(name.to_string()))
    }
}

/// Normalizes a relative resource path with `/` separators and rejects traversal or absolute paths.
pub fn clean_rel_path(raw: &str) -> Result<String> {
    if raw.is_empty() || raw.contains('\0') || raw.contains('\\') || raw.contains(':') {
        return Err(ResourceError::UnsafePath(raw.to_string()));
    }
    let mut parts = Vec::new();
    for comp in Path::new(raw).components() {
        match comp {
            Component::Normal(s) => {
                let s = s.to_str().ok_or_else(|| ResourceError::UnsafePath(raw.to_string()))?;
                if s.is_empty() {
                    return Err(ResourceError::UnsafePath(raw.to_string()));
                }
                parts.push(s);
            }
            _ => return Err(ResourceError::UnsafePath(raw.to_string())),
        }
    }
    if parts.is_empty() {
        return Err(ResourceError::UnsafePath(raw.to_string()));
    }
    Ok(parts.join("/"))
}

/// Content-addressed local cache for client-downloaded resource blobs.
pub struct ClientCache {
    dir: PathBuf,
}

impl ClientCache {
    pub fn open(dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&dir).map_err(|e| ResourceError::Io(dir.clone(), e))?;
        Ok(Self { dir })
    }

    fn path_for(&self, hash: &[u8; 32]) -> PathBuf {
        self.dir.join(hex32(hash))
    }

    pub fn has(&self, hash: &[u8; 32]) -> bool {
        self.path_for(hash).is_file()
    }

    /// Verifies `data` matches `expected` before writing atomically to cache.
    pub fn put(&self, expected: &[u8; 32], data: &[u8]) -> Result<()> {
        if data.len() as u64 > MAX_FILE_BYTES {
            return Err(ResourceError::TooBig {
                path: self.path_for(expected),
                size: data.len() as u64,
                limit: MAX_FILE_BYTES,
            });
        }
        let actual = sha256_bytes(data);
        if &actual != expected {
            return Err(ResourceError::HashMismatch {
                expected: hex32(expected),
                actual: hex32(&actual),
            });
        }
        let dest = self.path_for(expected);
        let tmp = self.dir.join(format!("{}.tmp", hex32(expected)));
        std::fs::write(&tmp, data).map_err(|e| ResourceError::Io(tmp.clone(), e))?;
        std::fs::rename(&tmp, &dest).map_err(|e| ResourceError::Io(dest, e))?;
        Ok(())
    }

    /// Reads and re-verifies a cached blob. Returns `Err(HashMismatch)` if tampered on disk.
    pub fn get(&self, expected: &[u8; 32]) -> Result<Vec<u8>> {
        let p = self.path_for(expected);
        let data = std::fs::read(&p).map_err(|e| ResourceError::Io(p, e))?;
        let actual = sha256_bytes(&data);
        if &actual != expected {
            return Err(ResourceError::HashMismatch {
                expected: hex32(expected),
                actual: hex32(&actual),
            });
        }
        Ok(data)
    }
}

pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

pub fn hex32(bytes: &[u8; 32]) -> String {
    let mut s = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

pub fn parse_hex32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_manifest_and_bare_server_lua_plugins() {
        let tmp = tempfile::tempdir().unwrap();
        // Plugin 1: full plugin.toml + server + client + UI glob
        let p1 = tmp.path().join("shop");
        std::fs::create_dir_all(p1.join("client")).unwrap();
        std::fs::create_dir_all(p1.join("ui")).unwrap();
        std::fs::write(
            p1.join("plugin.toml"),
            r#"
name = "shop"
version = "1.0.0"
server_scripts = ["server.lua"]
client_scripts = ["client/main.lua"]
ui_page = "ui/index.html"
ui_files = ["ui/**"]
[capabilities]
ui = true
keybinds = true
"#,
        )
        .unwrap();
        std::fs::write(p1.join("config.json"), r#"{"currency":"$"}"#).unwrap();
        std::fs::write(p1.join("server.lua"), "-- server").unwrap();
        std::fs::write(p1.join("client/main.lua"), "-- client").unwrap();
        std::fs::write(p1.join("ui/index.html"), "<h1>Shop</h1>").unwrap();
        std::fs::write(p1.join("ui/app.js"), "console.log('hi')").unwrap();

        // Plugin 2: bare folder with server.lua + config.json only
        let p2 = tmp.path().join("welcome");
        std::fs::create_dir_all(&p2).unwrap();
        std::fs::write(p2.join("server.lua"), "-- welcome").unwrap();

        let reg = ResourceRegistry::load_dir(tmp.path()).unwrap();
        assert_eq!(reg.plugins.len(), 2);
        assert_eq!(reg.plugins[0].manifest.name, "shop");
        assert_eq!(reg.plugins[0].config["currency"], "$");
        assert_eq!(reg.plugins[0].client_files.len(), 3);
        assert_eq!(reg.plugins[1].manifest.name, "welcome");
        assert_eq!(reg.plugins[1].server_sources.len(), 1);
        assert!(reg.has_client_assets());
        assert_eq!(reg.wire_manifest.plugins.len(), 1);
        assert_eq!(reg.blob_count(), 3);

        // Verify blob lookup by hex hash
        let entry = &reg.plugins[0].client_files[0];
        assert!(reg.blob_hex(&entry.sha256).is_some());
    }

    #[test]
    fn rejects_path_traversal_and_bad_names() {
        assert!(clean_rel_path("../secret.lua").is_err());
        assert!(clean_rel_path("/etc/passwd").is_err());
        assert!(clean_rel_path("a\\b.lua").is_err());
        assert!(clean_rel_path("C:foo.lua").is_err());
        assert_eq!(clean_rel_path("client/main.lua").unwrap(), "client/main.lua");

        assert!(validate_plugin_name("my-shop_1").is_ok());
        assert!(validate_plugin_name("BadCaps").is_err());
        assert!(validate_plugin_name("-leading").is_err());
        assert!(validate_plugin_name("").is_err());
    }

    #[test]
    fn client_cache_verifies_sha256_on_write_and_read() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = ClientCache::open(tmp.path().join("cache")).unwrap();
        let payload = b"print('hello client')";
        let hash = sha256_bytes(payload);
        let wrong = sha256_bytes(b"tampered");

        assert!(matches!(cache.put(&wrong, payload), Err(ResourceError::HashMismatch { .. })));
        cache.put(&hash, payload).unwrap();
        assert!(cache.has(&hash));
        assert_eq!(cache.get(&hash).unwrap(), payload);

        // Corrupt on disk -> detected on read
        std::fs::write(tmp.path().join("cache").join(hex32(&hash)), b"corrupted").unwrap();
        assert!(matches!(cache.get(&hash), Err(ResourceError::HashMismatch { .. })));
    }
}
