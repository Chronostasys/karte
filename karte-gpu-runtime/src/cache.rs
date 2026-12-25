//! Thread-safe compiled GPU module cache (in-memory LRU + optional disk cache).
//!
//! Keys are derived from the SHA-256 content hash of PTX/SPIR-V/OpenCL source,
//! the target backend, the module format, and the device identifier.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// GPU backend kind for cache key namespacing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BackendKind {
    Cuda,
    OpenCl,
}

impl BackendKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            BackendKind::Cuda => "cuda",
            BackendKind::OpenCl => "opencl",
        }
    }
}

/// Source/IR format of a GPU module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModuleFormat {
    Ptx,
    SpirV,
    OpenClSource,
}

impl ModuleFormat {
    pub fn as_str(&self) -> &'static str {
        match self {
            ModuleFormat::Ptx => "ptx",
            ModuleFormat::SpirV => "spirv",
            ModuleFormat::OpenClSource => "oclc",
        }
    }
}

/// Content-addressed key for a compiled GPU module.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModuleCacheKey {
    pub backend: BackendKind,
    pub format: ModuleFormat,
    pub device_id: String,
    pub content_hash: [u8; 32],
}

impl ModuleCacheKey {
    /// Create a cache key by hashing `content` with SHA-256.
    pub fn from_bytes(
        backend: BackendKind,
        format: ModuleFormat,
        device_id: impl Into<String>,
        content: &[u8],
    ) -> Self {
        Self {
            backend,
            format,
            device_id: device_id.into(),
            content_hash: sha256(content),
        }
    }

    /// Lowercase hexadecimal representation of the 32-byte SHA-256 digest.
    pub fn hash_hex(&self) -> String {
        let mut s = String::with_capacity(64);
        for b in &self.content_hash {
            use std::fmt::Write;
            let _ = write!(&mut s, "{b:02x}");
        }
        s
    }

    /// Deterministic filename used when persisting cached artifacts to disk.
    pub fn disk_filename(&self) -> String {
        let sanitized_device: String = self
            .device_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let dev = if sanitized_device.is_empty() {
            "default".to_string()
        } else {
            sanitized_device
        };
        format!(
            "{}_{}_{}_{}.bin",
            self.backend.as_str(),
            self.format.as_str(),
            dev,
            self.hash_hex()
        )
    }
}

/// Snapshot of cache hit/miss/eviction metrics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub entries: usize,
    pub max_entries: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub disk_hits: u64,
    pub disk_writes: u64,
}

struct LruInner<V> {
    map: HashMap<ModuleCacheKey, V>,
    /// Front = least recently used, Back = most recently used.
    order: VecDeque<ModuleCacheKey>,
    max_entries: usize,
    hits: u64,
    misses: u64,
    evictions: u64,
    disk_hits: u64,
    disk_writes: u64,
    disk_dir: Option<PathBuf>,
}

/// Default maximum in-memory cached modules per runtime.
pub const DEFAULT_CACHE_CAPACITY: usize = 256;

/// Thread-safe LRU module cache with optional persistent disk backing directory.
pub struct ModuleCache<V> {
    inner: Mutex<LruInner<V>>,
}

impl<V: Clone> ModuleCache<V> {
    /// Create a new in-memory cache with the given capacity (`max_entries`).
    ///
    /// A `max_entries` of 0 disables in-memory retention (every lookup misses).
    pub fn new(max_entries: usize) -> Self {
        Self {
            inner: Mutex::new(LruInner {
                map: HashMap::new(),
                order: VecDeque::new(),
                max_entries,
                hits: 0,
                misses: 0,
                evictions: 0,
                disk_hits: 0,
                disk_writes: 0,
                disk_dir: None,
            }),
        }
    }

    /// Create a cache with both in-memory capacity and an on-disk cache directory.
    pub fn with_disk_dir(max_entries: usize, dir: PathBuf) -> Self {
        let cache = Self::new(max_entries);
        cache.set_disk_dir(Some(dir));
        cache
    }

    /// Configure or clear the optional disk cache directory.
    pub fn set_disk_dir(&self, dir: Option<PathBuf>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.disk_dir = dir;
    }

    /// Return the currently configured disk cache directory, if any.
    pub fn disk_dir(&self) -> Option<PathBuf> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.disk_dir.clone()
    }

    /// Look up a cached module by key, promoting it to most-recently-used on hit.
    pub fn get(&self, key: &ModuleCacheKey) -> Option<V> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(val) = inner.map.get(key).cloned() {
            touch_lru(&mut inner.order, key);
            inner.hits += 1;
            Some(val)
        } else {
            inner.misses += 1;
            None
        }
    }

    /// Check whether `key` is present without modifying LRU order or stats.
    pub fn contains(&self, key: &ModuleCacheKey) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.map.contains_key(key)
    }

    /// Insert a compiled module into the cache, evicting the least-recently-used entry if full.
    ///
    /// Returns any evicted value if capacity was exceeded.
    pub fn insert(&self, key: ModuleCacheKey, value: V) -> Option<V> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.max_entries == 0 {
            return None;
        }

        if inner.map.contains_key(&key) {
            inner.map.insert(key.clone(), value);
            touch_lru(&mut inner.order, &key);
            return None;
        }

        let mut evicted = None;
        if inner.map.len() >= inner.max_entries {
            if let Some(oldest_key) = inner.order.pop_front() {
                evicted = inner.map.remove(&oldest_key);
                inner.evictions += 1;
            }
        }

        inner.order.push_back(key.clone());
        inner.map.insert(key, value);
        evicted
    }

    /// Fetch from cache or build via `loader` if absent.
    ///
    /// Note: `loader` runs outside the cache lock so concurrent loads of different modules
    /// do not block cache lookups.
    pub fn get_or_try_insert_with<E, F>(&self, key: ModuleCacheKey, loader: F) -> Result<V, E>
    where
        F: FnOnce() -> Result<V, E>,
    {
        if let Some(cached) = self.get(&key) {
            return Ok(cached);
        }
        let built = loader()?;
        let _ = self.insert(key, built.clone());
        Ok(built)
    }

    /// Remove a specific key from the in-memory cache.
    pub fn remove(&self, key: &ModuleCacheKey) -> Option<V> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(val) = inner.map.remove(key) {
            if let Some(pos) = inner.order.iter().position(|k| k == key) {
                inner.order.remove(pos);
            }
            Some(val)
        } else {
            None
        }
    }

    /// Clear all in-memory entries (does not delete disk cache files).
    pub fn clear(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.map.clear();
        inner.order.clear();
    }

    /// Current number of cached in-memory entries.
    pub fn len(&self) -> usize {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.map.len()
    }

    /// Returns true if no in-memory entries are stored.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Current cache statistics.
    pub fn stats(&self) -> CacheStats {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        CacheStats {
            entries: inner.map.len(),
            max_entries: inner.max_entries,
            hits: inner.hits,
            misses: inner.misses,
            evictions: inner.evictions,
            disk_hits: inner.disk_hits,
            disk_writes: inner.disk_writes,
        }
    }

    /// Read cached compiled binary bytes from the configured disk cache directory (if any).
    pub fn disk_get(&self, key: &ModuleCacheKey) -> Option<Vec<u8>> {
        let dir = self.disk_dir()?;
        let path = dir.join(key.disk_filename());
        match fs::read(&path) {
            Ok(bytes) => {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner.disk_hits += 1;
                Some(bytes)
            }
            Err(_) => None,
        }
    }

    /// Atomically write compiled binary bytes into the configured disk cache directory.
    ///
    /// No-op (`Ok(false)`) if no disk directory is configured.
    pub fn disk_put(&self, key: &ModuleCacheKey, bytes: &[u8]) -> io::Result<bool> {
        let Some(dir) = self.disk_dir() else {
            return Ok(false);
        };
        write_atomic_file(&dir, &key.disk_filename(), bytes)?;
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.disk_writes += 1;
        Ok(true)
    }

    /// Remove a cached artifact file from disk if present.
    pub fn disk_remove(&self, key: &ModuleCacheKey) -> io::Result<bool> {
        let Some(dir) = self.disk_dir() else {
            return Ok(false);
        };
        let path = dir.join(key.disk_filename());
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
}

impl<V: Clone> Default for ModuleCache<V> {
    fn default() -> Self {
        Self::new(DEFAULT_CACHE_CAPACITY)
    }
}

fn touch_lru(order: &mut VecDeque<ModuleCacheKey>, key: &ModuleCacheKey) {
    if let Some(pos) = order.iter().position(|k| k == key) {
        if let Some(k) = order.remove(pos) {
            order.push_back(k);
        }
    }
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn write_atomic_file(dir: &Path, filename: &str, bytes: &[u8]) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_path = dir.join(format!(".{filename}.tmp.{pid}.{seq}"));
    let final_path = dir.join(filename);
    fs::write(&tmp_path, bytes)?;
    if let Err(err) = fs::rename(&tmp_path, &final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Pure-Rust FIPS 180-4 SHA-256 implementation (zero external dependencies).
pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(((data.len() + 9 + 63) / 64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0x00);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}
