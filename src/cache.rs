use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::normalize_runtime_path;

const CACHE_VERSION: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    pub modified_secs: u64,
    pub modified_nanos: u32,
}

#[derive(Debug)]
pub struct ScanCache {
    base_path: PathBuf,
    fingerprint_entries: HashMap<PathBuf, CacheEntry>,
    full_hash_entries: HashMap<PathBuf, CacheEntry>,
}

#[derive(Debug, Clone)]
struct CacheEntry {
    size: u64,
    stamp: FileStamp,
    value: [u8; 32],
}

#[derive(Debug, Serialize, Deserialize)]
struct CacheFile {
    version: u32,
    entries: Vec<CacheRecord>,
}

#[derive(Debug, Serialize, Deserialize)]
struct CacheRecord {
    path: String,
    size: u64,
    modified_secs: u64,
    modified_nanos: u32,
    value: [u8; 32],
}

#[derive(Debug, Serialize, Deserialize)]
struct LegacyCacheFile {
    version: u32,
    entries: Vec<LegacyCacheRecord>,
}

#[derive(Debug, Serialize, Deserialize)]
struct LegacyCacheRecord {
    path: String,
    size: u64,
    modified_secs: u64,
    modified_nanos: u32,
    fingerprint: Option<String>,
    full_hash: Option<String>,
}

impl ScanCache {
    pub fn load(base_path: PathBuf) -> Result<Self> {
        let (fingerprint_path, full_hash_path) = split_cache_paths(&base_path);
        let has_binary_cache = fingerprint_path.exists() || full_hash_path.exists();
        let fingerprint_entries = if fingerprint_path.exists() {
            load_cache_file(&fingerprint_path)?
        } else {
            HashMap::new()
        };
        let full_hash_entries = if full_hash_path.exists() {
            load_cache_file(&full_hash_path)?
        } else {
            HashMap::new()
        };

        if has_binary_cache {
            return Ok(Self {
                base_path,
                fingerprint_entries,
                full_hash_entries,
            });
        }

        let (legacy_fingerprint_entries, legacy_full_hash_entries) = load_legacy_cache(&base_path)?;
        Ok(Self {
            base_path,
            fingerprint_entries: legacy_fingerprint_entries,
            full_hash_entries: legacy_full_hash_entries,
        })
    }

    pub fn save(&self) -> Result<()> {
        let (fingerprint_path, full_hash_path) = split_cache_paths(&self.base_path);
        save_cache_file(&fingerprint_path, &self.fingerprint_entries)?;
        save_cache_file(&full_hash_path, &self.full_hash_entries)?;
        Ok(())
    }

    pub fn get_fingerprint(&self, path: &Path, size: u64, stamp: FileStamp) -> Option<[u8; 32]> {
        self.fingerprint_entries
            .get(&normalize_runtime_path(path))
            .filter(|entry| entry.matches(size, stamp))
            .map(|entry| entry.value)
    }

    pub fn set_fingerprint(
        &mut self,
        path: &Path,
        size: u64,
        stamp: FileStamp,
        fingerprint: [u8; 32],
    ) {
        set_entry(
            &mut self.fingerprint_entries,
            path,
            size,
            stamp,
            fingerprint,
        );
    }

    pub fn get_full_hash(&self, path: &Path, size: u64, stamp: FileStamp) -> Option<[u8; 32]> {
        self.full_hash_entries
            .get(&normalize_runtime_path(path))
            .filter(|entry| entry.matches(size, stamp))
            .map(|entry| entry.value)
    }

    pub fn set_full_hash(&mut self, path: &Path, size: u64, stamp: FileStamp, full_hash: [u8; 32]) {
        set_entry(&mut self.full_hash_entries, path, size, stamp, full_hash);
    }
}

impl CacheEntry {
    fn matches(&self, size: u64, stamp: FileStamp) -> bool {
        self.size == size && self.stamp == stamp
    }
}

fn set_entry(
    entries: &mut HashMap<PathBuf, CacheEntry>,
    path: &Path,
    size: u64,
    stamp: FileStamp,
    value: [u8; 32],
) {
    entries.insert(
        normalize_runtime_path(path),
        CacheEntry { size, stamp, value },
    );
}

fn split_cache_paths(base_path: &Path) -> (PathBuf, PathBuf) {
    let parent = base_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = base_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or("duplicate-remover-cache");

    (
        parent.join(format!("{stem}-fingerprint.bin")),
        parent.join(format!("{stem}-full-hash.bin")),
    )
}

fn load_cache_file(path: &Path) -> Result<HashMap<PathBuf, CacheEntry>> {
    let file = File::open(path)
        .with_context(|| format!("failed to open cache file {}", path.display()))?;
    let reader = BufReader::new(file);
    let parsed: CacheFile = bincode::deserialize_from(reader)
        .with_context(|| format!("failed to parse cache file {}", path.display()))?;

    if parsed.version != CACHE_VERSION {
        return Ok(HashMap::new());
    }

    let mut entries = HashMap::with_capacity(parsed.entries.len());
    for record in parsed.entries {
        entries.insert(
            normalize_runtime_path(Path::new(&record.path)),
            CacheEntry {
                size: record.size,
                stamp: FileStamp {
                    modified_secs: record.modified_secs,
                    modified_nanos: record.modified_nanos,
                },
                value: record.value,
            },
        );
    }
    Ok(entries)
}

fn save_cache_file(path: &Path, entries: &HashMap<PathBuf, CacheEntry>) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create cache directory {}", parent.display()))?;
    }

    let mut records = entries
        .iter()
        .map(|(path, entry)| CacheRecord {
            path: path.to_string_lossy().into_owned(),
            size: entry.size,
            modified_secs: entry.stamp.modified_secs,
            modified_nanos: entry.stamp.modified_nanos,
            value: entry.value,
        })
        .collect::<Vec<_>>();
    records.sort_by(|left, right| left.path.cmp(&right.path));

    let file = File::create(path)
        .with_context(|| format!("failed to create cache file {}", path.display()))?;
    let writer = BufWriter::new(file);
    bincode::serialize_into(
        writer,
        &CacheFile {
            version: CACHE_VERSION,
            entries: records,
        },
    )
    .with_context(|| format!("failed to write cache file {}", path.display()))
}

fn load_legacy_cache(
    base_path: &Path,
) -> Result<(HashMap<PathBuf, CacheEntry>, HashMap<PathBuf, CacheEntry>)> {
    if !base_path.exists() {
        return Ok((HashMap::new(), HashMap::new()));
    }

    let content = fs::read_to_string(base_path)
        .with_context(|| format!("failed to read cache file {}", base_path.display()))?;
    let parsed: LegacyCacheFile = toml::from_str(&content)
        .with_context(|| format!("failed to parse cache file {}", base_path.display()))?;

    let mut fingerprint_entries = HashMap::new();
    let mut full_hash_entries = HashMap::new();
    for record in parsed.entries {
        let stamp = FileStamp {
            modified_secs: record.modified_secs,
            modified_nanos: record.modified_nanos,
        };
        let normalized_path = normalize_runtime_path(Path::new(&record.path));

        if let Some(fingerprint) = record.fingerprint.as_deref().and_then(from_hex) {
            fingerprint_entries.insert(
                normalized_path.clone(),
                CacheEntry {
                    size: record.size,
                    stamp,
                    value: fingerprint,
                },
            );
        }
        if let Some(full_hash) = record.full_hash.as_deref().and_then(from_hex) {
            full_hash_entries.insert(
                normalized_path,
                CacheEntry {
                    size: record.size,
                    stamp,
                    value: full_hash,
                },
            );
        }
    }

    Ok((fingerprint_entries, full_hash_entries))
}

fn from_hex(input: &str) -> Option<[u8; 32]> {
    if input.len() != 64 {
        return None;
    }

    let mut output = [0u8; 32];
    let bytes = input.as_bytes();
    for (index, chunk) in bytes.chunks_exact(2).enumerate() {
        let high = from_hex_digit(chunk[0])?;
        let low = from_hex_digit(chunk[1])?;
        output[index] = (high << 4) | low;
    }
    Some(output)
}

fn from_hex_digit(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        b'A'..=b'F' => Some(value - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn cache_roundtrips_saved_hashes() {
        let temp = tempdir().unwrap();
        let cache_path = temp.path().join("cache.toml");
        let path = Path::new(r"C:\photos\image.jpg");
        let stamp = FileStamp {
            modified_secs: 123,
            modified_nanos: 456,
        };
        let fingerprint = [1u8; 32];
        let full_hash = [2u8; 32];

        let mut cache = ScanCache::load(cache_path.clone()).unwrap();
        cache.set_fingerprint(path, 42, stamp, fingerprint);
        cache.set_full_hash(path, 42, stamp, full_hash);
        cache.save().unwrap();

        let cache = ScanCache::load(cache_path).unwrap();
        assert_eq!(cache.get_fingerprint(path, 42, stamp), Some(fingerprint));
        assert_eq!(cache.get_full_hash(path, 42, stamp), Some(full_hash));
    }

    #[test]
    fn stale_entries_are_not_reused() {
        let temp = tempdir().unwrap();
        let cache_path = temp.path().join("cache.toml");
        let path = Path::new(r"C:\photos\image.jpg");
        let old_stamp = FileStamp {
            modified_secs: 1,
            modified_nanos: 0,
        };
        let new_stamp = FileStamp {
            modified_secs: 2,
            modified_nanos: 0,
        };

        let mut cache = ScanCache::load(cache_path).unwrap();
        cache.set_full_hash(path, 42, old_stamp, [7u8; 32]);

        assert_eq!(cache.get_full_hash(path, 42, new_stamp), None);
    }

    #[test]
    fn loads_legacy_toml_cache() {
        let temp = tempdir().unwrap();
        let cache_path = temp.path().join("cache.toml");
        fs::write(
            &cache_path,
            r#"
version = 1

[[entries]]
path = "C:\\photos\\image.jpg"
size = 42
modified_secs = 123
modified_nanos = 456
fingerprint = "0101010101010101010101010101010101010101010101010101010101010101"
full_hash = "0202020202020202020202020202020202020202020202020202020202020202"
"#,
        )
        .unwrap();

        let cache = ScanCache::load(cache_path).unwrap();
        let path = Path::new(r"C:\photos\image.jpg");
        let stamp = FileStamp {
            modified_secs: 123,
            modified_nanos: 456,
        };

        assert_eq!(cache.get_fingerprint(path, 42, stamp), Some([1u8; 32]));
        assert_eq!(cache.get_full_hash(path, 42, stamp), Some([2u8; 32]));
    }
}
