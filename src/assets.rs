//! Resources Odoo uploaded (stylesheets, fonts, images), stored by SHA-256.
//! A job names the URL of each and its hash; Chrome's requests are answered
//! from here. Content-addressed: an asset bundle or a font is sent once,
//! whatever the job, the record or the database.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use anyhow::Result;
use base64::Engine as _;
use sha2::{Digest, Sha256};
use tracing::{info, warn};

/// Base64 copies kept in memory: Chrome asks for the same stylesheet for
/// every record of a job.
const MEMORY_MAX: usize = 256 << 20;
const MEMORY_ITEM_MAX: usize = 24 << 20;

#[derive(Default)]
struct Memory {
    map: HashMap<String, Arc<str>>,
    bytes: usize,
}

pub struct AssetCache {
    dir: PathBuf,
    max_bytes: u64,
    total: AtomicU64,
    evicting: AtomicBool,
    memory: Mutex<Memory>,
    seq: AtomicU64,
}

pub enum PutError {
    Invalid,
    Mismatch(String),
    Io(std::io::Error),
}

pub fn valid(sha: &str) -> bool {
    sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

fn touch(path: &Path) -> bool {
    match std::fs::File::options().write(true).open(path) {
        Ok(file) => {
            let _ = file.set_modified(SystemTime::now());
            true
        }
        Err(_) => false,
    }
}

impl AssetCache {
    pub fn open(dir: &Path, max_bytes: u64) -> Result<Arc<AssetCache>> {
        std::fs::create_dir_all(dir)?;
        let cache = AssetCache {
            dir: dir.to_path_buf(),
            max_bytes: max_bytes.max(64 << 20),
            total: AtomicU64::new(0),
            evicting: AtomicBool::new(false),
            memory: Mutex::new(Memory::default()),
            seq: AtomicU64::new(0),
        };
        let files = cache.files();
        let total: u64 = files.iter().map(|f| f.1).sum();
        cache.total.store(total, Ordering::Relaxed);
        info!(dir = %dir.display(), files = files.len(), mb = total >> 20, "asset cache");
        Ok(Arc::new(cache))
    }

    fn path(&self, sha: &str) -> PathBuf {
        self.dir.join(&sha[..2]).join(sha)
    }

    pub fn bytes(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    /// Whether the asset is here (and keeps it from eviction a while longer).
    pub fn has(&self, sha: &str) -> bool {
        valid(sha) && touch(&self.path(sha))
    }

    pub async fn put(self: &Arc<Self>, sha: &str, data: &[u8]) -> Result<(), PutError> {
        if !valid(sha) {
            return Err(PutError::Invalid);
        }
        let actual = sha256_hex(data);
        if actual != sha {
            return Err(PutError::Mismatch(actual));
        }
        let path = self.path(sha);
        if touch(&path) {
            return Ok(());
        }
        let dir = path.parent().unwrap().to_path_buf();
        tokio::fs::create_dir_all(&dir).await.map_err(PutError::Io)?;
        let tmp = dir.join(format!(".{sha}.{}.{}", std::process::id(), self.seq.fetch_add(1, Ordering::Relaxed)));
        tokio::fs::write(&tmp, data).await.map_err(PutError::Io)?;
        tokio::fs::rename(&tmp, &path).await.map_err(PutError::Io)?;
        let total = self.total.fetch_add(data.len() as u64, Ordering::Relaxed) + data.len() as u64;
        if total > self.max_bytes && !self.evicting.swap(true, Ordering::SeqCst) {
            let cache = self.clone();
            tokio::task::spawn_blocking(move || cache.evict());
        }
        Ok(())
    }

    /// The asset, base64-encoded.
    pub async fn get_b64(&self, sha: &str) -> Option<Arc<str>> {
        if !valid(sha) {
            return None;
        }
        if let Some(found) = self.memory.lock().unwrap().map.get(sha).cloned() {
            return Some(found);
        }
        let data = tokio::fs::read(self.path(sha)).await.ok()?;
        let encoded: Arc<str> = base64::engine::general_purpose::STANDARD.encode(&data).into();
        if encoded.len() <= MEMORY_ITEM_MAX {
            let mut memory = self.memory.lock().unwrap();
            if memory.bytes + encoded.len() > MEMORY_MAX {
                memory.map.clear();
                memory.bytes = 0;
            }
            memory.bytes += encoded.len();
            memory.map.insert(sha.to_string(), encoded.clone());
        }
        Some(encoded)
    }

    fn files(&self) -> Vec<(PathBuf, u64, SystemTime)> {
        let mut out = Vec::new();
        let Ok(dirs) = std::fs::read_dir(&self.dir) else { return out };
        for dir in dirs.flatten() {
            let Ok(entries) = std::fs::read_dir(dir.path()) else { continue };
            for entry in entries.flatten() {
                if let Ok(meta) = entry.metadata() {
                    if meta.is_file() {
                        out.push((entry.path(), meta.len(), meta.modified().unwrap_or(SystemTime::UNIX_EPOCH)));
                    }
                }
            }
        }
        out
    }

    /// Oldest first until the cache is back under 90% of its size.
    fn evict(&self) {
        let mut files = self.files();
        files.sort_by_key(|f| f.2);
        let mut total: u64 = files.iter().map(|f| f.1).sum();
        let target = self.max_bytes / 10 * 9;
        let mut removed = 0;
        for (path, size, _) in files {
            if total <= target {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total -= size;
                removed += 1;
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    let mut memory = self.memory.lock().unwrap();
                    if let Some(gone) = memory.map.remove(name) {
                        memory.bytes -= gone.len();
                    }
                }
            } else {
                warn!(path = %path.display(), "cannot evict");
            }
        }
        self.total.store(total, Ordering::Relaxed);
        self.evicting.store(false, Ordering::SeqCst);
        info!(removed, mb = total >> 20, "asset cache evicted");
    }
}
