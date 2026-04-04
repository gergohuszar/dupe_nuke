use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result, anyhow, bail};
use crossbeam_channel::Sender;
use ignore::{WalkBuilder, WalkState};
use rayon::ThreadPoolBuilder;
use rayon::prelude::*;

use crate::cache::{FileStamp, ScanCache};
use crate::config::ResolvedConfig;

const HASH_BUFFER_SIZE: usize = 1024 * 128;
const COMPARE_BUFFER_SIZE: usize = 1024 * 128;
const FINGERPRINT_WINDOW_SIZE: usize = 1024 * 64;
const THREAD_BUFFER_SIZE: usize = 2 * 1024 * 1024;
const MIN_FINGERPRINT_CACHE_SIZE: u64 = 256 * 1024;
const MIN_FULL_HASH_CACHE_SIZE: u64 = 256 * 1024;
const IMAGE_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "bmp", "webp", "tif", "tiff", "heic", "heif", "avif",
];

thread_local! {
    static THREAD_BUFFER: RefCell<Vec<u8>> = RefCell::new(vec![0u8; THREAD_BUFFER_SIZE]);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateFile {
    pub path: PathBuf,
    pub size: u64,
    pub preferred: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateGroup {
    pub files: Vec<DuplicateFile>,
    pub keep_index: usize,
    pub needs_user_choice: bool,
    pub user_confirmed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanReport {
    pub scanned_images: usize,
    pub hashed_candidates: usize,
    pub duplicate_groups: usize,
    pub duplicate_files: usize,
    pub reclaimable_bytes: u64,
    pub groups: Vec<DuplicateGroup>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteReport {
    pub deleted_files: usize,
    pub reclaimed_bytes: u64,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteMode {
    Delete,
    DryRun,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanPhase {
    Discovering,
    Fingerprinting,
    Hashing,
    Verifying,
    Finished,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanProgress {
    pub phase: ScanPhase,
    pub discovered_images: usize,
    pub hashed_files: usize,
    pub hash_total: usize,
    pub verified_groups: usize,
    pub verify_total: usize,
    pub message: String,
}

#[derive(Debug, Clone)]
struct CandidateFile {
    path: PathBuf,
    size: u64,
    stamp: FileStamp,
}

#[derive(Debug, Clone)]
struct FingerprintedFile {
    path: PathBuf,
    size: u64,
    stamp: FileStamp,
    fingerprint: [u8; 32],
}

#[derive(Debug, Clone)]
struct HashedFile {
    path: PathBuf,
    size: u64,
    stamp: FileStamp,
    hash: [u8; 32],
}

impl DuplicateGroup {
    pub fn delete_count(&self) -> usize {
        self.files.len().saturating_sub(1)
    }

    pub fn reclaimable_bytes(&self) -> u64 {
        self.files
            .first()
            .map(|file| file.size.saturating_mul(self.delete_count() as u64))
            .unwrap_or(0)
    }

    pub fn unresolved(&self) -> bool {
        self.needs_user_choice && !self.user_confirmed
    }

    pub fn set_keep_index(&mut self, index: usize) {
        self.keep_index = index;
        if self.needs_user_choice {
            self.user_confirmed = true;
        }
    }
}

impl ScanReport {
    pub fn unresolved_groups(&self) -> usize {
        self.groups
            .iter()
            .filter(|group| group.unresolved())
            .count()
    }
}

impl ScanProgress {
    pub fn ratio(&self) -> f64 {
        match self.phase {
            ScanPhase::Discovering => {
                let discovered = self.discovered_images as f64;
                let ramp = 1.0 - (1.0 / (1.0 + discovered / 100.0));
                (ramp * 0.10).clamp(0.0, 0.10)
            }
            ScanPhase::Fingerprinting => {
                0.10 + (fraction(self.hashed_files, self.hash_total) * 0.30)
            }
            ScanPhase::Hashing => 0.40 + (fraction(self.hashed_files, self.hash_total) * 0.40),
            ScanPhase::Verifying => {
                0.80 + (fraction(self.verified_groups, self.verify_total) * 0.20)
            }
            ScanPhase::Finished => 1.0,
        }
    }
}

pub fn scan_for_duplicates(
    roots: &[PathBuf],
    config: &ResolvedConfig,
    progress_tx: &Sender<ScanProgress>,
    cache: Option<&Arc<Mutex<ScanCache>>>,
) -> Result<ScanReport> {
    progress_tx
        .send(ScanProgress {
            phase: ScanPhase::Discovering,
            discovered_images: 0,
            hashed_files: 0,
            hash_total: 0,
            verified_groups: 0,
            verify_total: 0,
            message: "Discovering image files".to_string(),
        })
        .ok();

    let discovered_paths = discover_image_files(roots, progress_tx)?;
    let scanned_images = discovered_paths.len();
    let candidates = load_candidates(&discovered_paths)?;

    let mut by_size: HashMap<u64, Vec<CandidateFile>> = HashMap::new();
    for candidate in candidates {
        by_size.entry(candidate.size).or_default().push(candidate);
    }

    let hash_candidates = by_size
        .into_values()
        .filter(|group| group.len() > 1)
        .flatten()
        .collect::<Vec<_>>();

    let fingerprint_candidates = hash_candidates.len();
    progress_tx
        .send(ScanProgress {
            phase: ScanPhase::Fingerprinting,
            discovered_images: scanned_images,
            hashed_files: 0,
            hash_total: fingerprint_candidates,
            verified_groups: 0,
            verify_total: 0,
            message: if fingerprint_candidates == 0 {
                "No same-size candidates required fingerprinting".to_string()
            } else {
                format!("Fingerprinting {fingerprint_candidates} same-size candidates")
            },
        })
        .ok();

    let fingerprinted =
        fingerprint_candidates_in_parallel(hash_candidates, scanned_images, progress_tx, cache)?;

    let mut by_fingerprint: HashMap<(u64, [u8; 32]), Vec<FingerprintedFile>> = HashMap::new();
    for file in fingerprinted {
        by_fingerprint
            .entry((file.size, file.fingerprint))
            .or_default()
            .push(file);
    }

    let full_hash_candidates = by_fingerprint
        .into_values()
        .filter(|group| group.len() > 1)
        .flatten()
        .map(|file| CandidateFile {
            path: file.path,
            size: file.size,
            stamp: file.stamp,
        })
        .collect::<Vec<_>>();

    let hashed_candidates = full_hash_candidates.len();
    progress_tx
        .send(ScanProgress {
            phase: ScanPhase::Hashing,
            discovered_images: scanned_images,
            hashed_files: 0,
            hash_total: hashed_candidates,
            verified_groups: 0,
            verify_total: 0,
            message: if hashed_candidates == 0 {
                "No fingerprint matches required full hashing".to_string()
            } else {
                format!("Hashing {hashed_candidates} likely duplicate files")
            },
        })
        .ok();

    let hashed =
        hash_candidates_in_parallel(full_hash_candidates, scanned_images, progress_tx, cache)?;

    let mut by_hash: HashMap<(u64, [u8; 32]), Vec<HashedFile>> = HashMap::new();
    for file in hashed {
        by_hash
            .entry((file.size, file.hash))
            .or_default()
            .push(file);
    }

    let hash_groups = by_hash
        .into_values()
        .filter(|group| group.len() > 1)
        .collect::<Vec<_>>();

    let groups = if config.byte_by_byte() {
        progress_tx
            .send(ScanProgress {
                phase: ScanPhase::Verifying,
                discovered_images: scanned_images,
                hashed_files: hashed_candidates,
                hash_total: hashed_candidates,
                verified_groups: 0,
                verify_total: hash_groups.len(),
                message: if hash_groups.is_empty() {
                    "No duplicate hashes required byte-for-byte verification".to_string()
                } else {
                    format!(
                        "Verifying {} hash matches byte-for-byte",
                        hash_groups.len()
                    )
                },
            })
            .ok();

        verify_exact_groups(
            hash_groups,
            config,
            scanned_images,
            hashed_candidates,
            progress_tx,
        )?
    } else {
        progress_tx
            .send(ScanProgress {
                phase: ScanPhase::Verifying,
                discovered_images: scanned_images,
                hashed_files: hashed_candidates,
                hash_total: hashed_candidates,
                verified_groups: hash_groups.len(),
                verify_total: hash_groups.len(),
                message: "Hash-only mode: skipping byte-for-byte verification".to_string(),
            })
            .ok();

        hash_groups
            .into_iter()
            .map(|group| build_duplicate_group(group, config))
            .collect()
    };

    let duplicate_groups = groups.len();
    let duplicate_files = groups.iter().map(DuplicateGroup::delete_count).sum();
    let reclaimable_bytes = groups.iter().map(DuplicateGroup::reclaimable_bytes).sum();

    progress_tx
        .send(ScanProgress {
            phase: ScanPhase::Finished,
            discovered_images: scanned_images,
            hashed_files: hashed_candidates,
            hash_total: hashed_candidates,
            verified_groups: duplicate_groups,
            verify_total: duplicate_groups,
            message: format!(
                "Found {duplicate_groups} duplicate groups and {duplicate_files} removable files"
            ),
        })
        .ok();

    Ok(ScanReport {
        scanned_images,
        hashed_candidates,
        duplicate_groups,
        duplicate_files,
        reclaimable_bytes,
        groups,
    })
}

pub fn apply_deletions(groups: &[DuplicateGroup], mode: DeleteMode) -> Result<DeleteReport> {
    if groups.iter().any(DuplicateGroup::unresolved) {
        bail!("cannot delete files while duplicate groups still require a choice");
    }

    let mut deleted_files = 0usize;
    let mut reclaimed_bytes = 0u64;

    for group in groups {
        for (index, file) in group.files.iter().enumerate() {
            if index == group.keep_index {
                continue;
            }

            if mode == DeleteMode::Delete {
                fs::remove_file(&file.path)
                    .with_context(|| format!("failed to delete {}", file.path.display()))?;
            }
            deleted_files += 1;
            reclaimed_bytes = reclaimed_bytes.saturating_add(file.size);
        }
    }

    Ok(DeleteReport {
        deleted_files,
        reclaimed_bytes,
        dry_run: mode == DeleteMode::DryRun,
    })
}

fn discover_image_files(
    roots: &[PathBuf],
    progress_tx: &Sender<ScanProgress>,
) -> Result<Vec<PathBuf>> {
    let paths = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
    let first_error = Arc::new(Mutex::new(None::<String>));
    let discovered = Arc::new(AtomicUsize::new(0));

    for root in roots {
        let paths = Arc::clone(&paths);
        let first_error = Arc::clone(&first_error);
        let discovered = Arc::clone(&discovered);
        let progress_tx = progress_tx.clone();

        let mut builder = WalkBuilder::new(root);
        builder.hidden(false);
        builder.git_ignore(false);
        builder.git_global(false);
        builder.git_exclude(false);
        builder.ignore(false);

        builder.build_parallel().run(|| {
            let paths = Arc::clone(&paths);
            let first_error = Arc::clone(&first_error);
            let discovered = Arc::clone(&discovered);
            let progress_tx = progress_tx.clone();

            Box::new(move |entry| {
                match entry {
                    Ok(entry) => {
                        if entry
                            .file_type()
                            .map(|file_type| file_type.is_file())
                            .unwrap_or(false)
                            && is_supported_image(entry.path())
                        {
                            if let Ok(mut locked) = paths.lock() {
                                locked.push(entry.path().to_path_buf());
                            }

                            let count = discovered.fetch_add(1, Ordering::Relaxed) + 1;
                            if count == 1 || count % 25 == 0 {
                                progress_tx
                                    .send(ScanProgress {
                                        phase: ScanPhase::Discovering,
                                        discovered_images: count,
                                        hashed_files: 0,
                                        hash_total: 0,
                                        verified_groups: 0,
                                        verify_total: 0,
                                        message: format!("Discovered {count} image files"),
                                    })
                                    .ok();
                            }
                        }
                    }
                    Err(error) => {
                        if let Ok(mut locked) = first_error.lock() {
                            if locked.is_none() {
                                *locked = Some(error.to_string());
                            }
                        }
                    }
                }

                WalkState::Continue
            })
        });
    }

    if let Some(message) = first_error.lock().ok().and_then(|guard| guard.clone()) {
        return Err(anyhow!(message));
    }

    let mut discovered_paths = paths
        .lock()
        .map_err(|_| anyhow!("failed to collect discovered paths"))?
        .clone();
    discovered_paths.sort();
    discovered_paths.dedup();
    Ok(discovered_paths)
}

fn load_candidates(paths: &[PathBuf]) -> Result<Vec<CandidateFile>> {
    let pool = io_thread_pool()?;
    let results = pool.install(|| {
        paths
            .par_iter()
            .map(|path| -> Result<CandidateFile> {
                let metadata = fs::metadata(path)
                    .with_context(|| format!("failed to read metadata for {}", path.display()))?;
                Ok(CandidateFile {
                    path: path.clone(),
                    size: metadata.len(),
                    stamp: modified_stamp(&metadata)?,
                })
            })
            .collect::<Vec<_>>()
    });

    let mut candidates = Vec::with_capacity(results.len());
    for result in results {
        candidates.push(result?);
    }
    Ok(candidates)
}

fn split_fingerprint_cache_hits(
    candidates: Vec<CandidateFile>,
    cache: Option<&Arc<Mutex<ScanCache>>>,
) -> (Vec<FingerprintedFile>, Vec<CandidateFile>) {
    let Some(cache) = cache else {
        return (Vec::new(), candidates);
    };
    let Ok(cache) = cache.lock() else {
        return (Vec::new(), candidates);
    };

    let mut cached = Vec::new();
    let mut pending = Vec::new();
    for candidate in candidates {
        if candidate.size >= MIN_FINGERPRINT_CACHE_SIZE {
            if let Some(fingerprint) =
                cache.get_fingerprint(&candidate.path, candidate.size, candidate.stamp)
            {
                cached.push(FingerprintedFile {
                    path: candidate.path,
                    size: candidate.size,
                    stamp: candidate.stamp,
                    fingerprint,
                });
                continue;
            }
        }
        pending.push(candidate);
    }

    (cached, pending)
}

fn split_full_hash_cache_hits(
    candidates: Vec<CandidateFile>,
    cache: Option<&Arc<Mutex<ScanCache>>>,
) -> (Vec<HashedFile>, Vec<CandidateFile>) {
    let Some(cache) = cache else {
        return (Vec::new(), candidates);
    };
    let Ok(cache) = cache.lock() else {
        return (Vec::new(), candidates);
    };

    let mut cached = Vec::new();
    let mut pending = Vec::new();
    for candidate in candidates {
        if candidate.size >= MIN_FULL_HASH_CACHE_SIZE {
            if let Some(hash) =
                cache.get_full_hash(&candidate.path, candidate.size, candidate.stamp)
            {
                cached.push(HashedFile {
                    path: candidate.path,
                    size: candidate.size,
                    stamp: candidate.stamp,
                    hash,
                });
                continue;
            }
        }
        pending.push(candidate);
    }

    (cached, pending)
}

fn store_fingerprint_batch(cache: Option<&Arc<Mutex<ScanCache>>>, files: &[FingerprintedFile]) {
    let Some(cache) = cache else {
        return;
    };
    let Ok(mut cache) = cache.lock() else {
        return;
    };

    for file in files {
        if file.size >= MIN_FINGERPRINT_CACHE_SIZE {
            cache.set_fingerprint(&file.path, file.size, file.stamp, file.fingerprint);
        }
    }
}

fn store_full_hash_batch(cache: Option<&Arc<Mutex<ScanCache>>>, files: &[HashedFile]) {
    let Some(cache) = cache else {
        return;
    };
    let Ok(mut cache) = cache.lock() else {
        return;
    };

    for file in files {
        if file.size >= MIN_FULL_HASH_CACHE_SIZE {
            cache.set_full_hash(&file.path, file.size, file.stamp, file.hash);
        }
    }
}

fn hash_candidates_in_parallel(
    candidates: Vec<CandidateFile>,
    scanned_images: usize,
    progress_tx: &Sender<ScanProgress>,
    cache: Option<&Arc<Mutex<ScanCache>>>,
) -> Result<Vec<HashedFile>> {
    let (mut cached, pending) = split_full_hash_cache_hits(candidates, cache);
    let total = cached.len() + pending.len();
    if total == 0 {
        return Ok(Vec::new());
    }

    if pending.is_empty() {
        progress_tx
            .send(ScanProgress {
                phase: ScanPhase::Hashing,
                discovered_images: scanned_images,
                hashed_files: total,
                hash_total: total,
                verified_groups: 0,
                verify_total: 0,
                message: format!("Hashed {total} / {total} candidate files"),
            })
            .ok();
        return Ok(cached);
    }

    let completed = AtomicUsize::new(cached.len());
    let pool = io_thread_pool()?;
    let results = pool.install(|| {
        pending
            .into_par_iter()
            .with_max_len(3)
            .map_with(
                progress_tx.clone(),
                |progress_tx, candidate| -> Result<HashedFile> {
                    let hash = hash_file(&candidate.path)?;
                    let count = completed.fetch_add(1, Ordering::Relaxed) + 1;
                    if count == total || count % 10 == 0 {
                        progress_tx
                            .send(ScanProgress {
                                phase: ScanPhase::Hashing,
                                discovered_images: scanned_images,
                                hashed_files: count,
                                hash_total: total,
                                verified_groups: 0,
                                verify_total: 0,
                                message: format!("Hashed {count} / {total} candidate files"),
                            })
                            .ok();
                    }

                    Ok(HashedFile {
                        path: candidate.path,
                        size: candidate.size,
                        stamp: candidate.stamp,
                        hash,
                    })
                },
            )
            .collect::<Vec<_>>()
    });

    let mut hashed = Vec::with_capacity(cached.len() + results.len());
    for result in results {
        hashed.push(result?);
    }
    store_full_hash_batch(cache, &hashed);
    cached.extend(hashed);
    Ok(cached)
}

fn fingerprint_candidates_in_parallel(
    candidates: Vec<CandidateFile>,
    scanned_images: usize,
    progress_tx: &Sender<ScanProgress>,
    cache: Option<&Arc<Mutex<ScanCache>>>,
) -> Result<Vec<FingerprintedFile>> {
    let (mut cached, pending) = split_fingerprint_cache_hits(candidates, cache);
    let total = cached.len() + pending.len();
    if total == 0 {
        return Ok(Vec::new());
    }

    if pending.is_empty() {
        progress_tx
            .send(ScanProgress {
                phase: ScanPhase::Fingerprinting,
                discovered_images: scanned_images,
                hashed_files: total,
                hash_total: total,
                verified_groups: 0,
                verify_total: 0,
                message: format!("Fingerprinted {total} / {total} candidate files"),
            })
            .ok();
        return Ok(cached);
    }

    let completed = AtomicUsize::new(cached.len());
    let pool = io_thread_pool()?;
    let results = pool.install(|| {
        pending
            .into_par_iter()
            .with_max_len(3)
            .map_with(
                progress_tx.clone(),
                |progress_tx, candidate| -> Result<FingerprintedFile> {
                    let fingerprint = fingerprint_file(&candidate.path, candidate.size)?;
                    let count = completed.fetch_add(1, Ordering::Relaxed) + 1;
                    if count == total || count % 25 == 0 {
                        progress_tx
                            .send(ScanProgress {
                                phase: ScanPhase::Fingerprinting,
                                discovered_images: scanned_images,
                                hashed_files: count,
                                hash_total: total,
                                verified_groups: 0,
                                verify_total: 0,
                                message: format!("Fingerprinted {count} / {total} candidate files"),
                            })
                            .ok();
                    }

                    Ok(FingerprintedFile {
                        path: candidate.path,
                        size: candidate.size,
                        stamp: candidate.stamp,
                        fingerprint,
                    })
                },
            )
            .collect::<Vec<_>>()
    });

    let mut fingerprinted = Vec::with_capacity(cached.len() + results.len());
    for result in results {
        fingerprinted.push(result?);
    }
    store_fingerprint_batch(cache, &fingerprinted);
    cached.extend(fingerprinted);
    Ok(cached)
}

fn verify_exact_groups(
    hash_groups: Vec<Vec<HashedFile>>,
    config: &ResolvedConfig,
    scanned_images: usize,
    hashed_candidates: usize,
    progress_tx: &Sender<ScanProgress>,
) -> Result<Vec<DuplicateGroup>> {
    if hash_groups.is_empty() {
        return Ok(Vec::new());
    }

    let total_groups = hash_groups.len();
    let completed = AtomicUsize::new(0);
    let pool = io_thread_pool()?;
    let results = pool.install(|| {
        hash_groups
            .into_par_iter()
            .with_max_len(3)
            .map_with(
                progress_tx.clone(),
                |progress_tx, group| -> Result<Vec<DuplicateGroup>> {
                    let clustered = cluster_exact_matches(group, config)?;
                    let count = completed.fetch_add(1, Ordering::Relaxed) + 1;
                    if count == total_groups || count % 5 == 0 {
                        progress_tx
                            .send(ScanProgress {
                                phase: ScanPhase::Verifying,
                                discovered_images: scanned_images,
                                hashed_files: hashed_candidates,
                                hash_total: hashed_candidates,
                                verified_groups: count,
                                verify_total: total_groups,
                                message: format!(
                                    "Verified {count} / {total_groups} duplicate groups"
                                ),
                            })
                            .ok();
                    }
                    Ok(clustered)
                },
            )
            .collect::<Vec<_>>()
    });

    let mut groups = Vec::new();
    for result in results {
        groups.extend(result?);
    }
    groups.sort_by(|left, right| left.files[0].path.cmp(&right.files[0].path));
    Ok(groups)
}

fn cluster_exact_matches(
    mut files: Vec<HashedFile>,
    config: &ResolvedConfig,
) -> Result<Vec<DuplicateGroup>> {
    files.sort_by(|left, right| left.path.cmp(&right.path));

    let mut clusters: Vec<Vec<HashedFile>> = Vec::new();
    'outer: for file in files {
        for cluster in &mut clusters {
            if files_are_identical(&cluster[0].path, &file.path)? {
                cluster.push(file);
                continue 'outer;
            }
        }
        clusters.push(vec![file]);
    }

    let mut groups = Vec::new();
    for mut cluster in clusters {
        if cluster.len() < 2 {
            continue;
        }

        cluster.sort_by(|left, right| left.path.cmp(&right.path));
        let files = cluster
            .into_iter()
            .map(|file| DuplicateFile {
                preferred: config.is_preferred(&file.path),
                path: file.path,
                size: file.size,
            })
            .collect::<Vec<_>>();

        groups.push(build_group(files));
    }
    Ok(groups)
}

fn build_duplicate_group(mut files: Vec<HashedFile>, config: &ResolvedConfig) -> DuplicateGroup {
    files.sort_by(|left, right| left.path.cmp(&right.path));
    let files = files
        .into_iter()
        .map(|file| DuplicateFile {
            preferred: config.is_preferred(&file.path),
            path: file.path,
            size: file.size,
        })
        .collect::<Vec<_>>();
    build_group(files)
}

fn build_group(files: Vec<DuplicateFile>) -> DuplicateGroup {
    let preferred = files
        .iter()
        .enumerate()
        .filter_map(|(index, file)| file.preferred.then_some(index))
        .collect::<Vec<_>>();

    let (keep_index, needs_user_choice, user_confirmed) = match preferred.as_slice() {
        [] => (0, false, true),
        [index] => (*index, false, true),
        _ => (preferred[0], true, false),
    };

    DuplicateGroup {
        files,
        keep_index,
        needs_user_choice,
        user_confirmed,
    }
}

fn hash_file(path: &Path) -> Result<[u8; 32]> {
    let file = File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut hasher = blake3::Hasher::new();
    THREAD_BUFFER.with(|buffer| -> Result<[u8; 32]> {
        let mut buffer = buffer.borrow_mut();
        let chunk_len = HASH_BUFFER_SIZE.min(buffer.len());

        loop {
            let read = reader
                .read(&mut buffer[..chunk_len])
                .with_context(|| format!("failed to read {}", path.display()))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }

        Ok(*hasher.finalize().as_bytes())
    })
}

fn fingerprint_file(path: &Path, size: u64) -> Result<[u8; 32]> {
    let mut file =
        File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(&size.to_le_bytes());
    THREAD_BUFFER.with(|buffer| -> Result<[u8; 32]> {
        let mut buffer = buffer.borrow_mut();
        let window_len = FINGERPRINT_WINDOW_SIZE.min(buffer.len());
        let window = &mut buffer[..window_len];

        let head_read = file
            .read(window)
            .with_context(|| format!("failed to read {}", path.display()))?;
        hasher.update(&window[..head_read]);

        if size as usize > window_len {
            let tail_offset = size.saturating_sub(window_len as u64);
            file.seek(SeekFrom::Start(tail_offset))
                .with_context(|| format!("failed to seek {}", path.display()))?;
            let tail_read = file
                .read(window)
                .with_context(|| format!("failed to read {}", path.display()))?;
            hasher.update(&window[..tail_read]);
        }

        Ok(*hasher.finalize().as_bytes())
    })
}

fn modified_stamp(metadata: &fs::Metadata) -> Result<FileStamp> {
    let modified = metadata
        .modified()
        .context("failed to read file modification time")?;
    let duration = modified.duration_since(UNIX_EPOCH).unwrap_or_default();
    Ok(FileStamp {
        modified_secs: duration.as_secs(),
        modified_nanos: duration.subsec_nanos(),
    })
}

fn io_thread_pool() -> Result<rayon::ThreadPool> {
    ThreadPoolBuilder::new()
        .num_threads(io_parallelism())
        .build()
        .context("failed to create I/O thread pool")
}

fn io_parallelism() -> usize {
    std::thread::available_parallelism()
        .map(|threads| threads.get().clamp(1, 4))
        .unwrap_or(4)
}

fn files_are_identical(left: &Path, right: &Path) -> Result<bool> {
    let left_metadata = fs::metadata(left)
        .with_context(|| format!("failed to read metadata for {}", left.display()))?;
    let right_metadata = fs::metadata(right)
        .with_context(|| format!("failed to read metadata for {}", right.display()))?;

    if left_metadata.len() != right_metadata.len() {
        return Ok(false);
    }

    let left_file =
        File::open(left).with_context(|| format!("failed to open {}", left.display()))?;
    let right_file =
        File::open(right).with_context(|| format!("failed to open {}", right.display()))?;

    let mut left_reader = BufReader::new(left_file);
    let mut right_reader = BufReader::new(right_file);
    let mut left_buffer = [0u8; COMPARE_BUFFER_SIZE];
    let mut right_buffer = [0u8; COMPARE_BUFFER_SIZE];

    loop {
        let left_read = left_reader
            .read(&mut left_buffer)
            .with_context(|| format!("failed to read {}", left.display()))?;
        let right_read = right_reader
            .read(&mut right_buffer)
            .with_context(|| format!("failed to read {}", right.display()))?;

        if left_read != right_read {
            return Ok(false);
        }
        if left_read == 0 {
            return Ok(true);
        }
        if left_buffer[..left_read] != right_buffer[..right_read] {
            return Ok(false);
        }
    }
}

fn fraction(done: usize, total: usize) -> f64 {
    if total == 0 {
        1.0
    } else {
        (done as f64 / total as f64).clamp(0.0, 1.0)
    }
}

fn is_supported_image(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| {
            IMAGE_EXTENSIONS
                .iter()
                .any(|candidate| extension.eq_ignore_ascii_case(candidate))
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use crossbeam_channel::unbounded;
    use tempfile::tempdir;

    fn write_file(path: &Path, bytes: &[u8]) {
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn prefers_configured_folder_without_prompting() {
        let temp = tempdir().unwrap();
        let preferred_dir = temp.path().join("preferred");
        let other_dir = temp.path().join("other");
        fs::create_dir_all(&preferred_dir).unwrap();
        fs::create_dir_all(&other_dir).unwrap();

        let preferred_file = preferred_dir.join("a.jpg");
        let other_file = other_dir.join("b.jpg");
        write_file(&preferred_file, b"same-image-bytes");
        write_file(&other_file, b"same-image-bytes");

        let config = ResolvedConfig::new(Vec::new(), vec![preferred_dir.clone()], false);
        let (tx, _rx) = unbounded();

        let report = scan_for_duplicates(&[temp.path().to_path_buf()], &config, &tx, None).unwrap();

        assert_eq!(report.duplicate_groups, 1);
        assert_eq!(report.groups[0].files.len(), 2);
        assert!(!report.groups[0].needs_user_choice);
        assert!(report.groups[0].user_confirmed);
        assert_eq!(
            report.groups[0].files[report.groups[0].keep_index].path,
            preferred_file
        );
    }

    #[test]
    fn prompts_when_multiple_preferred_files_match() {
        let temp = tempdir().unwrap();
        let preferred_a = temp.path().join("preferred_a");
        let preferred_b = temp.path().join("preferred_b");
        fs::create_dir_all(&preferred_a).unwrap();
        fs::create_dir_all(&preferred_b).unwrap();

        write_file(&preferred_a.join("a.jpg"), b"duplicate-bytes");
        write_file(&preferred_b.join("b.jpg"), b"duplicate-bytes");

        let config = ResolvedConfig::new(
            Vec::new(),
            vec![preferred_a.clone(), preferred_b.clone()],
            false,
        );
        let (tx, _rx) = unbounded();

        let report = scan_for_duplicates(&[temp.path().to_path_buf()], &config, &tx, None).unwrap();

        assert_eq!(report.duplicate_groups, 1);
        assert!(report.groups[0].needs_user_choice);
        assert!(!report.groups[0].user_confirmed);
        assert_eq!(report.unresolved_groups(), 1);
    }

    #[test]
    fn ignores_same_size_files_with_different_content() {
        let temp = tempdir().unwrap();
        write_file(&temp.path().join("a.jpg"), b"abc123");
        write_file(&temp.path().join("b.jpg"), b"xyz789");

        let (tx, _rx) = unbounded();
        let report = scan_for_duplicates(
            &[temp.path().to_path_buf()],
            &ResolvedConfig::default(),
            &tx,
            None,
        )
        .unwrap();

        assert_eq!(report.duplicate_groups, 0);
        assert_eq!(report.duplicate_files, 0);
    }

    #[test]
    fn deletes_only_non_kept_files() {
        let temp = tempdir().unwrap();
        let keep = temp.path().join("keep.jpg");
        let delete = temp.path().join("delete.jpg");
        write_file(&keep, b"same");
        write_file(&delete, b"same");

        let group = DuplicateGroup {
            files: vec![
                DuplicateFile {
                    path: keep.clone(),
                    size: 4,
                    preferred: false,
                },
                DuplicateFile {
                    path: delete.clone(),
                    size: 4,
                    preferred: false,
                },
            ],
            keep_index: 0,
            needs_user_choice: false,
            user_confirmed: true,
        };

        let report = apply_deletions(&[group], DeleteMode::Delete).unwrap();

        assert_eq!(report.deleted_files, 1);
        assert_eq!(report.reclaimed_bytes, 4);
        assert!(!report.dry_run);
        assert!(keep.exists());
        assert!(!delete.exists());
    }

    #[test]
    fn dry_run_reports_deletions_without_removing_files() {
        let temp = tempdir().unwrap();
        let keep = temp.path().join("keep.jpg");
        let delete = temp.path().join("delete.jpg");
        write_file(&keep, b"same");
        write_file(&delete, b"same");

        let group = DuplicateGroup {
            files: vec![
                DuplicateFile {
                    path: keep.clone(),
                    size: 4,
                    preferred: false,
                },
                DuplicateFile {
                    path: delete.clone(),
                    size: 4,
                    preferred: false,
                },
            ],
            keep_index: 0,
            needs_user_choice: false,
            user_confirmed: true,
        };

        let report = apply_deletions(&[group], DeleteMode::DryRun).unwrap();

        assert_eq!(report.deleted_files, 1);
        assert_eq!(report.reclaimed_bytes, 4);
        assert!(report.dry_run);
        assert!(keep.exists());
        assert!(delete.exists());
    }

    #[test]
    fn fingerprint_cache_hits_are_resolved_before_parallel_work() {
        let temp = tempdir().unwrap();
        let cache_path = temp.path().join("cache.toml");
        let image_path = temp.path().join("cached.jpg");
        let stamp = FileStamp {
            modified_secs: 10,
            modified_nanos: 20,
        };
        let candidate = CandidateFile {
            path: image_path.clone(),
            size: MIN_FINGERPRINT_CACHE_SIZE,
            stamp,
        };

        let mut cache = ScanCache::load(cache_path).unwrap();
        cache.set_fingerprint(&image_path, candidate.size, stamp, [3u8; 32]);
        let cache = Arc::new(Mutex::new(cache));

        let (cached, pending) = split_fingerprint_cache_hits(vec![candidate], Some(&cache));

        assert_eq!(cached.len(), 1);
        assert!(pending.is_empty());
        assert_eq!(cached[0].fingerprint, [3u8; 32]);
    }

    #[test]
    fn small_files_skip_full_hash_cache_reuse() {
        let temp = tempdir().unwrap();
        let cache_path = temp.path().join("cache.toml");
        let image_path = temp.path().join("small.jpg");
        let stamp = FileStamp {
            modified_secs: 30,
            modified_nanos: 40,
        };
        let candidate = CandidateFile {
            path: image_path.clone(),
            size: MIN_FULL_HASH_CACHE_SIZE - 1,
            stamp,
        };

        let mut cache = ScanCache::load(cache_path).unwrap();
        cache.set_full_hash(&image_path, candidate.size, stamp, [4u8; 32]);
        let cache = Arc::new(Mutex::new(cache));

        let (cached, pending) = split_full_hash_cache_hits(vec![candidate.clone()], Some(&cache));

        assert!(cached.is_empty());
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].path, candidate.path);
    }
}
