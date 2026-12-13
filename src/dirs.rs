//! Cross-platform application data / cache directories.

use std::path::PathBuf;

/// Writable per-user cache directory (created on demand).
pub fn cache_dir() -> PathBuf {
    let base = cache_root();
    let dir = base.join("Qdit").join("cache");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Writable per-user config directory (created on demand).
pub fn config_dir() -> PathBuf {
    let base = config_root();
    let dir = base.join("Qdit");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

#[cfg(windows)]
fn cache_root() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("APPDATA"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

#[cfg(windows)]
fn config_root() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

#[cfg(target_os = "macos")]
fn cache_root() -> PathBuf {
    home().join("Library").join("Caches")
}

#[cfg(target_os = "macos")]
fn config_root() -> PathBuf {
    home().join("Library").join("Application Support")
}

#[cfg(all(unix, not(target_os = "macos")))]
fn cache_root() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".cache"))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn config_root() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"))
}

#[cfg(not(any(unix, windows)))]
fn cache_root() -> PathBuf {
    std::env::temp_dir()
}

#[cfg(not(any(unix, windows)))]
fn config_root() -> PathBuf {
    std::env::temp_dir()
}

#[cfg(unix)]
fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

/// A stable filesystem fingerprint for a file (size + modified time).
pub fn file_fingerprint(path: &std::path::Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some(format!("{}:{}:{}", meta.len(), modified, path.display()))
}

/// Small, fast, stable hash for cache keys.
pub fn hash_key(input: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    input.hash(&mut hasher);
    hasher.finish()
}
