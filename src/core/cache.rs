use crate::core::{BitrateQuality, CompositeProvider, CoreError};
use reqwest::Client;
use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex as AsyncMutex, Notify, RwLock as AsyncRwLock};

/// Default rolling disk cache budget for normal tracks: 200 MB.
pub const DEFAULT_CACHE_LIMIT_BYTES: u64 = 200 * 1024 * 1024;
/// Tracks larger than 20 MB use On-Demand Windowed Buffering to save mobile data
/// and avoid evicting normal song caches.
pub const LONG_TRACK_SIZE_BYTES: u64 = 20 * 1024 * 1024;
/// Tracks longer than 15 minutes also use On-Demand Windowed Buffering.
pub const LONG_TRACK_DURATION_SECS: i64 = 15 * 60;

const INITIAL_PREBUFFER_BYTES: u64 = 256 * 1024; // 256 KB -> starts normal songs in ~0.3-0.5s
const DOWNLOAD_CHUNK_BYTES: u64 = 512 * 1024; // 512 KB Range chunks: faster recovery on mobile/car networks while bypassing YouTube throttling
const MAX_RANGE_SLICE_BYTES: u64 = 512 * 1024; // 512 KB per HTTP 206 response on Desktop WebView2
const STREAM_CHUNK_BYTES: u64 = 64 * 1024; // 64 KB TCP socket write chunks for Android streaming

/// Windowed On-Demand streaming constants (for long podcasts / full concerts):
/// - 512 KB per chunk gives fast startup & instant seeks without downloading skipped regions.
/// - Max 10 chunks in RAM (~5 MB) keeps memory tiny and avoids touching the 200 MB song cache.
/// - Lookahead of 4 chunks (~2 MB, plus current chunk = ~2.5-3 MB ahead) saves mobile GB.
const ON_DEMAND_CHUNK_BYTES: u64 = 512 * 1024;
const ON_DEMAND_MAX_CHUNKS: usize = 10;
const ON_DEMAND_LOOKAHEAD_CHUNKS: u64 = 4;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheResult {
    pub key: String,
    pub size_bytes: u64,
    pub was_cached: bool,
    pub on_demand: bool,
    pub total_cache_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheStats {
    pub file_count: usize,
    pub total_bytes: u64,
    pub max_bytes: u64,
}

pub struct RangeSlice {
    pub data: Vec<u8>,
    pub start: u64,
    pub end: u64,
    pub total: u64,
    pub mime_type: String,
    pub is_partial: bool,
}

struct ActiveDownload {
    total_size: u64,
    mime_type: String,
    stream_url: String,
    user_agent: Option<String>,
    visitor_data: Option<String>,
    written_bytes: AtomicU64,
    finished: AtomicBool,
    failed: AtomicBool,
    cancelled: AtomicBool,
    notify: Notify,
}

struct WindowChunkStore {
    chunks: HashMap<u64, Vec<u8>>,
    lru: VecDeque<u64>,
    in_flight: HashSet<u64>,
}

impl WindowChunkStore {
    fn new() -> Self {
        Self {
            chunks: HashMap::new(),
            lru: VecDeque::new(),
            in_flight: HashSet::new(),
        }
    }

    fn touch_lru(&mut self, idx: u64) {
        if let Some(pos) = self.lru.iter().position(|&k| k == idx) {
            self.lru.remove(pos);
        }
        self.lru.push_back(idx);
    }

    fn insert(&mut self, idx: u64, data: Vec<u8>) {
        self.chunks.insert(idx, data);
        self.touch_lru(idx);
        while self.lru.len() > ON_DEMAND_MAX_CHUNKS {
            if let Some(oldest) = self.lru.pop_front() {
                // Keep chunk 0 (container header / moov box) when possible so seeks stay fast
                if oldest == 0 && !self.lru.is_empty() {
                    self.lru.push_back(0);
                    if let Some(next_oldest) = self.lru.pop_front() {
                        self.chunks.remove(&next_oldest);
                    }
                } else {
                    self.chunks.remove(&oldest);
                }
            }
        }
    }
}

struct OnDemandStream {
    video_id: String,
    quality: BitrateQuality,
    total_size: u64,
    mime_type: String,
    stream_url: AsyncRwLock<String>,
    user_agent: AsyncRwLock<Option<String>>,
    visitor_data: AsyncRwLock<Option<String>>,
    last_refresh: AsyncMutex<Option<Instant>>,
    cancelled: AtomicBool,
    last_read_chunk: AtomicU64,
    store: AsyncMutex<WindowChunkStore>,
    chunk_notify: Notify,
}

/// Progressive rolling disk cache + Data-Saver On-Demand Windowed streaming:
/// - Normal tracks (<= 20 MB & <= 15 min): Downloads initial 256 KB for instant playback,
///   then finishes caching to disk in 1 MB chunks. Cancels immediately if user switches track.
/// - Long tracks (> 20 MB or > 15 min, e.g. Podcasts & Full Concerts): Uses a ~5 MB
///   in-memory sliding window (512 KB chunks, 2-3 MB lookahead). Supports instant seeking
///   without downloading skipped regions, auto-refreshes expired YouTube URLs (HTTP 403),
///   and never evicts normal songs from the 200 MB disk cache.
pub struct RollingCache {
    dir: PathBuf,
    max_bytes: AtomicU64,
    http: Client,
    provider: Option<Arc<CompositeProvider>>,
    mime_types: RwLock<HashMap<String, String>>,
    active: RwLock<HashMap<String, Arc<ActiveDownload>>>,
    on_demand: RwLock<HashMap<String, Arc<OnDemandStream>>>,
}

impl RollingCache {
    pub fn new(dir: PathBuf, max_bytes: u64) -> Self {
        Self::with_provider(dir, max_bytes, None)
    }

    pub fn with_provider(
        dir: PathBuf,
        max_bytes: u64,
        provider: Option<Arc<CompositeProvider>>,
    ) -> Self {
        let _ = fs::create_dir_all(&dir);
        // Clean up stale partial/temp files left behind if a previous session was killed during update/download
        if let Ok(read_dir) = fs::read_dir(&dir) {
            for entry in read_dir.flatten() {
                let path = entry.path();
                if matches!(
                    path.extension().and_then(|e| e.to_str()),
                    Some("part") | Some("tmp")
                ) {
                    let _ = fs::remove_file(path);
                }
            }
        }
        let http = Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36")
            .build()
            .unwrap_or_else(|_| Client::new());

        Self {
            dir,
            max_bytes: AtomicU64::new(max_bytes.max(50 * 1024 * 1024)),
            http,
            provider,
            mime_types: RwLock::new(HashMap::new()),
            active: RwLock::new(HashMap::new()),
            on_demand: RwLock::new(HashMap::new()),
        }
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes.load(Ordering::Acquire)
    }

    /// Updates the disk cache budget live (e.g. 200 MB / 500 MB / 1 GB) and evicts oldest
    /// cached tracks immediately if usage exceeds the new limit.
    pub fn set_max_bytes(&self, new_max_bytes: u64) -> CacheStats {
        let clamped = new_max_bytes.max(50 * 1024 * 1024);
        self.max_bytes.store(clamped, Ordering::Release);
        self.evict_if_needed("");
        self.stats()
    }

    /// Returns `(audio_file_path, mime_type)` if the track is already fully cached on disk
    /// (enabling 0-network, 0-RAM file playback directly in Symphonia).
    pub fn cached_audio_file(
        &self,
        video_id: &str,
        quality: BitrateQuality,
    ) -> Option<(PathBuf, String)> {
        let key = Self::make_key(video_id, quality);
        let path = self.audio_path(&key);
        let meta = fs::metadata(&path).ok()?;
        if meta.len() < 4096 {
            return None;
        }
        let mime = detect_mime_from_file(&path)
            .map(|m| self.remember_mime(&key, m))
            .unwrap_or_else(|| self.lookup_mime(&key));
        Some((path, mime))
    }

    /// Quietly caches a normal track to disk in the background so future plays are instant &
    /// 0-network. Automatically skips podcasts and long tracks (> 15 min or > 20 MB).
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_background_cache(
        self: &Arc<Self>,
        rt: &tokio::runtime::Handle,
        video_id: String,
        quality: BitrateQuality,
        stream_url: String,
        mime_type: String,
        user_agent: Option<String>,
        visitor_data: Option<String>,
        content_length: Option<u64>,
        duration_secs: i64,
    ) {
        if Self::is_long_track(duration_secs, content_length) {
            return;
        }
        if self.cached_audio_file(&video_id, quality).is_some() {
            return;
        }
        let cache = Arc::clone(self);
        rt.spawn(async move {
            // Wait briefly so we don't fire a competing Range connection against YouTube CDN
            // right during initial playback startup or rapid seeking (avoids HTTP 403 throttling).
            tokio::time::sleep(Duration::from_secs(3)).await;
            if cache.cached_audio_file(&video_id, quality).is_some() {
                return;
            }
            let _ = cache
                .start_progressive(
                    &video_id,
                    quality,
                    &stream_url,
                    &mime_type,
                    user_agent.as_deref(),
                    visitor_data.as_deref(),
                    content_length,
                    duration_secs,
                    true,
                )
                .await;
        });
    }

    pub fn make_key(video_id: &str, quality: BitrateQuality) -> String {
        let safe_id: String = video_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        format!("{}_{}", safe_id, quality.as_str())
    }

    pub fn is_long_track(duration_secs: i64, content_length: Option<u64>) -> bool {
        duration_secs > LONG_TRACK_DURATION_SECS
            || content_length.unwrap_or(0) > LONG_TRACK_SIZE_BYTES
    }

    fn audio_path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.audio"))
    }

    fn part_path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.part"))
    }

    fn tmp_path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.tmp"))
    }

    fn remember_mime(&self, key: &str, mime_type: &str) -> String {
        let clean = mime_type
            .split(';')
            .next()
            .unwrap_or("audio/mp4")
            .trim()
            .to_string();
        if let Ok(mut guard) = self.mime_types.write() {
            guard.insert(key.to_string(), clean.clone());
        }
        clean
    }

    fn lookup_mime(&self, key: &str) -> String {
        if let Ok(guard) = self.mime_types.read()
            && let Some(m) = guard.get(key) {
                return m.clone();
            }
        if let Some(detected) = detect_mime_from_file(&self.audio_path(key)) {
            return self.remember_mime(key, detected);
        }
        "audio/mp4".to_string()
    }

    /// Cancels all in-progress background downloads and on-demand streams except `keep_key`.
    /// Prevents wasted mobile data whenever the user switches or skips tracks.
    pub fn cancel_other_downloads(&self, keep_key: &str) {
        if let Ok(guard) = self.active.read() {
            for (k, dl) in guard.iter() {
                if k != keep_key {
                    dl.cancelled.store(true, Ordering::Release);
                    dl.notify.notify_waiters();
                }
            }
        }
        if let Ok(mut guard) = self.on_demand.write() {
            guard.retain(|k, stream| {
                if k != keep_key {
                    stream.cancelled.store(true, Ordering::Release);
                    stream.chunk_notify.notify_waiters();
                    false
                } else {
                    true
                }
            });
        }
    }

    /// Starts playback streaming with Data-Saver awareness.
    /// - Normal songs use disk RollingCache (200 MB budget) for 0-network replays.
    /// - Long tracks (> 20 MB or > 15 min) use On-Demand Windowed Buffering (~5 MB RAM).
    #[allow(clippy::too_many_arguments)]
    pub async fn start_progressive(
        self: &Arc<Self>,
        video_id: &str,
        quality: BitrateQuality,
        stream_url: &str,
        mime_type: &str,
        user_agent: Option<&str>,
        visitor_data: Option<&str>,
        content_length: Option<u64>,
        duration_secs: i64,
        cancel_others: bool,
    ) -> Result<CacheResult, CoreError> {
        let key = Self::make_key(video_id, quality);
        let clean_mime = self.remember_mime(&key, mime_type);

        if cancel_others {
            self.cancel_other_downloads(&key);
        }

        // 1. Already completely cached on disk -> 0ms start!
        let final_path = self.audio_path(&key);
        if let Ok(meta) = fs::metadata(&final_path)
            && meta.len() > 0 {
                // Trust the real container header on disk so codec switches never break decoding
                if let Some(detected) = detect_mime_from_file(&final_path) {
                    self.remember_mime(&key, detected);
                }
                let total = self.stats().total_bytes;
                return Ok(CacheResult {
                    key,
                    size_bytes: meta.len(),
                    was_cached: true,
                    on_demand: false,
                    total_cache_bytes: total,
                });
            }

        // 2. Already active as an On-Demand stream -> refresh URL and reuse!
        let existing_on_demand = self
            .on_demand
            .read()
            .ok()
            .and_then(|guard| guard.get(&key).cloned());
        if let Some(existing) = existing_on_demand
            && !existing.cancelled.load(Ordering::Acquire) {
                *existing.stream_url.write().await = stream_url.to_string();
                *existing.user_agent.write().await = user_agent.map(ToString::to_string);
                *existing.visitor_data.write().await = visitor_data.map(ToString::to_string);
                let total = self.stats().total_bytes;
                return Ok(CacheResult {
                    key,
                    size_bytes: existing.total_size,
                    was_cached: false,
                    on_demand: true,
                    total_cache_bytes: total,
                });
            }

        // 3. Already downloading sequentially in background -> return immediately!
        if let Ok(guard) = self.active.read()
            && let Some(existing) = guard.get(&key)
                && !existing.failed.load(Ordering::Acquire)
                    && !existing.cancelled.load(Ordering::Acquire)
                {
                    let total = self.stats().total_bytes;
                    return Ok(CacheResult {
                        key,
                        size_bytes: existing.total_size,
                        was_cached: false,
                        on_demand: false,
                        total_cache_bytes: total,
                    });
                }

        let is_long_hint = Self::is_long_track(duration_secs, content_length);
        let initial_bytes_target = if is_long_hint {
            ON_DEMAND_CHUNK_BYTES
        } else {
            INITIAL_PREBUFFER_BYTES
        };

        let first_end = match content_length {
            Some(total) if total > 0 => (initial_bytes_target - 1).min(total - 1),
            _ => initial_bytes_target - 1,
        };

        let mut req = self
            .http
            .get(stream_url)
            .header("Range", format!("bytes=0-{first_end}"));
        if let Some(ua) = user_agent {
            req = req.header("User-Agent", ua);
        }

        let resp = req
            .send()
            .await
            .map_err(|e| CoreError::Network(format!("Initial buffer failed: {e}")))?;

        let status = resp.status();
        if !status.is_success() {
            return Err(CoreError::Network(format!("Stream HTTP {status}")));
        }

        let detected_total = resp
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range_total)
            .or(content_length);

        let first_bytes = resp
            .bytes()
            .await
            .map_err(|e| CoreError::Network(format!("Initial buffer read error: {e}")))?;

        if first_bytes.is_empty() {
            return Err(CoreError::Network("Received empty audio stream".into()));
        }

        let first_len = first_bytes.len() as u64;
        let total_size = detected_total.unwrap_or(first_len);

        // Re-evaluate long-track status with the real total_size from Content-Range.
        // Only use On-Demand when the upstream actually supports HTTP Range (206 Partial Content).
        let use_on_demand = status.as_u16() == 206
            && total_size > ON_DEMAND_CHUNK_BYTES
            && (is_long_hint || total_size > LONG_TRACK_SIZE_BYTES);

        if use_on_demand {
            let mut chunk0 = first_bytes.to_vec();
            let expected_chunk0_len = ON_DEMAND_CHUNK_BYTES.min(total_size) as usize;

            // If we originally fetched 256 KB (normal hint) and discovered total_size > 20 MB,
            // top up chunk 0 to 512 KB so every on-demand chunk stays aligned.
            if chunk0.len() < expected_chunk0_len {
                let start = chunk0.len() as u64;
                let end = (expected_chunk0_len as u64) - 1;
                let mut req2 = self
                    .http
                    .get(stream_url)
                    .header("Range", format!("bytes={start}-{end}"));
                if let Some(ua) = user_agent {
                    req2 = req2.header("User-Agent", ua);
                }
                if let Ok(r2) = req2.send().await
                    && r2.status().is_success()
                        && let Ok(more) = r2.bytes().await {
                            chunk0.extend_from_slice(&more);
                        }
            }

            let mut store = WindowChunkStore::new();
            if chunk0.len() >= expected_chunk0_len {
                chunk0.truncate(expected_chunk0_len);
                store.insert(0, chunk0);
            }

            let stream = Arc::new(OnDemandStream {
                video_id: video_id.to_string(),
                quality,
                total_size,
                mime_type: clean_mime,
                stream_url: AsyncRwLock::new(stream_url.to_string()),
                user_agent: AsyncRwLock::new(user_agent.map(ToString::to_string)),
                visitor_data: AsyncRwLock::new(visitor_data.map(ToString::to_string)),
                last_refresh: AsyncMutex::new(None),
                cancelled: AtomicBool::new(false),
                last_read_chunk: AtomicU64::new(0),
                store: AsyncMutex::new(store),
                chunk_notify: Notify::new(),
            });

            if let Ok(mut guard) = self.on_demand.write() {
                // Keep only the active long track in RAM to keep memory usage <= ~5 MB
                for (k, old) in guard.iter() {
                    if k != &key {
                        old.cancelled.store(true, Ordering::Release);
                        old.chunk_notify.notify_waiters();
                    }
                }
                guard.clear();
                guard.insert(key.clone(), Arc::clone(&stream));
            }

            // Pre-fetch only chunk 1 (next 512 KB) so start is smooth without wasting data
            let cache_ref = Arc::clone(self);
            let stream_ref = Arc::clone(&stream);
            tokio::spawn(async move {
                let _ = cache_ref.ensure_on_demand_chunk(&stream_ref, 1).await;
            });

            let total_cache = self.stats().total_bytes;
            return Ok(CacheResult {
                key,
                size_bytes: total_size,
                was_cached: false,
                on_demand: true,
                total_cache_bytes: total_cache,
            });
        }

        // Normal track path -> Rolling Disk Cache (unchanged 200 MB budget, now cancel-aware)
        let _ = fs::create_dir_all(&self.dir);
        let part_path = self.part_path(&key);

        let mut file = tokio::fs::File::create(&part_path)
            .await
            .map_err(|e| CoreError::Storage(e.to_string()))?;
        file.write_all(&first_bytes)
            .await
            .map_err(|e| CoreError::Storage(e.to_string()))?;
        file.flush()
            .await
            .map_err(|e| CoreError::Storage(e.to_string()))?;

        // If the entire file fit in the first response (e.g. 200 OK or tiny track)
        if status.as_u16() == 200 || first_len >= total_size {
            drop(file);
            fs::rename(&part_path, &final_path).map_err(|e| CoreError::Storage(e.to_string()))?;
            let total_cache = self.evict_if_needed(&key);
            return Ok(CacheResult {
                key,
                size_bytes: first_len,
                was_cached: true,
                on_demand: false,
                total_cache_bytes: total_cache,
            });
        }

        let active = Arc::new(ActiveDownload {
            total_size,
            mime_type: clean_mime,
            stream_url: stream_url.to_string(),
            user_agent: user_agent.map(ToString::to_string),
            visitor_data: visitor_data.map(ToString::to_string),
            written_bytes: AtomicU64::new(first_len),
            finished: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            notify: Notify::new(),
        });

        if let Ok(mut guard) = self.active.write() {
            guard.insert(key.clone(), active.clone());
        }

        let cache_ref = Arc::clone(self);
        let bg_key = key.clone();
        let bg_video_id = video_id.to_string();
        let bg_part = part_path;
        let bg_tmp = self.tmp_path(&key);
        let bg_final = final_path;

        tokio::spawn(async move {
            const RETRY_DELAYS_MS: [u64; 5] = [500, 1000, 2000, 3500, 5000];
            let mut cur_url = active.stream_url.clone();
            let mut cur_ua = active.user_agent.clone();
            let mut cur_vd = active.visitor_data.clone();
            let mut refresh_count: u8 = 0;
            let mut offset = first_len;
            let mut ok = true;

            while offset < total_size {
                if active.cancelled.load(Ordering::Acquire) {
                    ok = false;
                    break;
                }

                let end = (offset + DOWNLOAD_CHUNK_BYTES - 1).min(total_size - 1);
                let mut chunk_ok = false;
                let mut eof = false;

                for attempt in 0..6 {
                    if active.cancelled.load(Ordering::Acquire) {
                        ok = false;
                        break;
                    }

                    let mut req = cache_ref
                        .http
                        .get(&cur_url)
                        .header("Range", format!("bytes={offset}-{end}"));
                    if let Some(ua) = cur_ua.as_deref() {
                        req = req.header("User-Agent", ua);
                    }

                    let resp = match req.send().await {
                        Ok(r) if r.status().is_success() => r,
                        Ok(r) if r.status().as_u16() == 416 => {
                            eof = true;
                            chunk_ok = true;
                            break;
                        }
                        Ok(r) if matches!(r.status().as_u16(), 403 | 410) && refresh_count < 3 => {
                            refresh_count += 1;
                            if let Some(provider) = &cache_ref.provider
                                && let Ok(sel) = provider
                                    .refresh_audio_stream_after_403(
                                        &bg_video_id,
                                        quality,
                                        cur_vd.as_deref(),
                                    )
                                    .await
                                {
                                    let new_mime = sel
                                        .stream
                                        .mime_type
                                        .split(';')
                                        .next()
                                        .unwrap_or("")
                                        .trim();
                                    let mime_matches = new_mime.is_empty()
                                        || new_mime.eq_ignore_ascii_case(&active.mime_type);
                                    let size_matches = sel
                                        .stream
                                        .content_length
                                        .map(|len| len == total_size)
                                        .unwrap_or(true);
                                    if mime_matches && size_matches {
                                        cur_url = sel.stream.url;
                                        cur_ua = sel.stream.user_agent;
                                        cur_vd = sel.stream.visitor_data;
                                        continue;
                                    }
                                    // Refreshed stream uses a different format/size; abort cleanly so frontend restarts from byte 0
                                    break;
                                }
                            if let Some(&delay_ms) = RETRY_DELAYS_MS.get(attempt) {
                                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                            }
                            continue;
                        }
                        _ => {
                            if let Some(&delay_ms) = RETRY_DELAYS_MS.get(attempt) {
                                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                            }
                            continue;
                        }
                    };

                    if active.cancelled.load(Ordering::Acquire) {
                        ok = false;
                        break;
                    }

                    match resp.bytes().await {
                        Ok(bytes) if !bytes.is_empty() => {
                            if active.cancelled.load(Ordering::Acquire) {
                                ok = false;
                                break;
                            }
                            if file.write_all(&bytes).await.is_err() {
                                break;
                            }
                            let _ = file.flush().await;
                            offset += bytes.len() as u64;
                            active.written_bytes.store(offset, Ordering::Release);
                            active.notify.notify_waiters();
                            chunk_ok = true;
                            break;
                        }
                        _ => {
                            if let Some(&delay_ms) = RETRY_DELAYS_MS.get(attempt) {
                                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                            }
                        }
                    }
                }

                if eof {
                    break;
                }
                if !chunk_ok || active.cancelled.load(Ordering::Acquire) {
                    ok = false;
                    break;
                }
            }

            drop(file);

            if ok && offset > 0 && !active.cancelled.load(Ordering::Acquire) {
                let mut renamed = false;
                for _ in 0..8 {
                    if fs::rename(&bg_part, &bg_final).is_ok() {
                        renamed = true;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                if !renamed {
                    // Atomic copy via .tmp -> rename so concurrent readers never see a half-copied .audio file
                    if fs::copy(&bg_part, &bg_tmp).is_ok() {
                        if fs::rename(&bg_tmp, &bg_final).is_ok() {
                            let _ = fs::remove_file(&bg_part);
                            renamed = true;
                        } else {
                            let _ = fs::remove_file(&bg_tmp);
                        }
                    }
                }
                if renamed {
                    let _ = cache_ref.evict_if_needed(&bg_key);
                }
                active.finished.store(true, Ordering::Release);
            } else {
                let _ = fs::remove_file(&bg_part);
                let _ = fs::remove_file(&bg_tmp);
                active.failed.store(true, Ordering::Release);
            }

            active.notify.notify_waiters();

            if let Ok(mut guard) = cache_ref.active.write()
                && guard
                    .get(&bg_key)
                    .map(|cur| Arc::ptr_eq(cur, &active))
                    .unwrap_or(false)
                {
                    guard.remove(&bg_key);
                }
        });

        let total_cache = self.stats().total_bytes;
        Ok(CacheResult {
            key,
            size_bytes: total_size,
            was_cached: false,
            on_demand: false,
            total_cache_bytes: total_cache,
        })
    }

    async fn try_refresh_stream_url(&self, stream: &OnDemandStream, failed_url: &str) -> bool {
        let Some(provider) = &self.provider else {
            return false;
        };

        let mut last_guard = stream.last_refresh.lock().await;
        if stream.stream_url.read().await.as_str() != failed_url {
            // Another concurrent chunk task already rotated the URL for this stream.
            return true;
        }

        let failed_vd = stream.visitor_data.read().await.clone();
        match provider
            .refresh_audio_stream_after_403(&stream.video_id, stream.quality, failed_vd.as_deref())
            .await
        {
            Ok(selection) => {
                *stream.stream_url.write().await = selection.stream.url;
                *stream.user_agent.write().await = selection.stream.user_agent;
                *stream.visitor_data.write().await = selection.stream.visitor_data;
                *last_guard = Some(Instant::now());
                true
            }
            Err(_) => false,
        }
    }

    /// Single-flight fetch of a 512 KB chunk for an On-Demand long stream.
    /// Automatically retries transient errors and refreshes expired YouTube URLs on 403/410.
    async fn ensure_on_demand_chunk(
        &self,
        stream: &Arc<OnDemandStream>,
        chunk_idx: u64,
    ) -> Option<Vec<u8>> {
        let chunk_start = chunk_idx.checked_mul(ON_DEMAND_CHUNK_BYTES)?;
        if chunk_start >= stream.total_size || stream.cancelled.load(Ordering::Acquire) {
            return None;
        }
        let chunk_end = (chunk_start + ON_DEMAND_CHUNK_BYTES - 1).min(stream.total_size - 1);

        // Single-flight coordination: either return cached bytes, wait for in-flight fetch,
        // or claim responsibility for fetching this chunk.
        let wait_deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if stream.cancelled.load(Ordering::Acquire) {
                return None;
            }

            let notified = stream.chunk_notify.notified();
            {
                let mut store = stream.store.lock().await;
                if let Some(data) = store.chunks.get(&chunk_idx).cloned() {
                    store.touch_lru(chunk_idx);
                    return Some(data);
                }
                if !store.in_flight.contains(&chunk_idx) {
                    store.in_flight.insert(chunk_idx);
                    break;
                }
            }

            if Instant::now() >= wait_deadline {
                return None;
            }
            let _ = tokio::time::timeout(Duration::from_millis(250), notified).await;
        }

        // We own the fetch for `chunk_idx` — ensure `in_flight` is always cleared on exit.
        let mut refresh_count = 0usize;
        let mut fetched: Option<Vec<u8>> = None;

        for attempt in 0..5 {
            if stream.cancelled.load(Ordering::Acquire) {
                break;
            }

            let url = stream.stream_url.read().await.clone();
            let ua = stream.user_agent.read().await.clone();

            let mut req = self
                .http
                .get(&url)
                .header("Range", format!("bytes={chunk_start}-{chunk_end}"));
            if let Some(u) = ua.as_deref() {
                req = req.header("User-Agent", u);
            }

            match req.send().await {
                Ok(resp) if resp.status().as_u16() == 206 || (resp.status().is_success() && chunk_start == 0) => {
                    if let Ok(bytes) = resp.bytes().await
                        && !bytes.is_empty() {
                            let expected = (chunk_end - chunk_start + 1) as usize;
                            let mut v = bytes.to_vec();
                            if v.len() > expected {
                                v.truncate(expected);
                            }
                            fetched = Some(v);
                            break;
                        }
                }
                Ok(resp) if matches!(resp.status().as_u16(), 403 | 410) && refresh_count < 3 => {
                    refresh_count += 1;
                    if self.try_refresh_stream_url(stream, &url).await {
                        continue;
                    }
                    break;
                }
                _ => {
                    if attempt < 4 {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                }
            }
        }

        {
            let mut store = stream.store.lock().await;
            store.in_flight.remove(&chunk_idx);
            if let Some(ref data) = fetched {
                store.insert(chunk_idx, data.clone());
            }
        }
        stream.chunk_notify.notify_waiters();

        fetched
    }

    /// Triggers a gentle bounded lookahead (at most `ON_DEMAND_LOOKAHEAD_CHUNKS` = 2 MB ahead)
    /// when playback is advancing sequentially through a long track.
    fn schedule_on_demand_lookahead(self: &Arc<Self>, stream: &Arc<OnDemandStream>, chunk_idx: u64) {
        if stream.cancelled.load(Ordering::Acquire) {
            return;
        }
        let total_chunks = stream.total_size.div_ceil(ON_DEMAND_CHUNK_BYTES);
        // Ignore end-of-file metadata probes (e.g. reading moov/Cues at tail of file)
        if total_chunks > 6 && chunk_idx + 2 >= total_chunks {
            return;
        }

        stream.last_read_chunk.store(chunk_idx, Ordering::Release);
        let next_idx = chunk_idx + 1;
        if next_idx >= total_chunks {
            return;
        }

        let cache_ref = Arc::clone(self);
        let stream_ref = Arc::clone(stream);
        tokio::spawn(async move {
            // Prefetch up to 2 chunks ahead sequentially within the bounded lookahead window
            for step in 1..=2u64 {
                if stream_ref.cancelled.load(Ordering::Acquire) {
                    break;
                }
                let target = chunk_idx + step;
                let anchor = stream_ref.last_read_chunk.load(Ordering::Acquire);
                if target > anchor.saturating_add(ON_DEMAND_LOOKAHEAD_CHUNKS) {
                    break;
                }
                let already_have = {
                    let store = stream_ref.store.lock().await;
                    store.chunks.contains_key(&target) || store.in_flight.contains(&target)
                };
                if already_have {
                    continue;
                }
                if cache_ref
                    .ensure_on_demand_chunk(&stream_ref, target)
                    .await
                    .is_none()
                {
                    break;
                }
            }
        });
    }

    /// Returns `(total_size, mime_type)` for the local HTTP streaming server (Android).
    pub fn get_stream_meta(&self, raw_key: &str) -> Option<(u64, String)> {
        let safe_key: String = raw_key
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        if safe_key.is_empty() {
            return None;
        }

        if let Ok(meta) = fs::metadata(self.audio_path(&safe_key))
            && meta.len() > 0 {
                return Some((meta.len(), self.lookup_mime(&safe_key)));
            }

        if let Ok(guard) = self.on_demand.read()
            && let Some(stream) = guard.get(&safe_key)
                && stream.total_size > 0 && !stream.cancelled.load(Ordering::Acquire) {
                    return Some((stream.total_size, stream.mime_type.clone()));
                }

        if let Ok(guard) = self.active.read()
            && let Some(active) = guard.get(&safe_key)
                && active.total_size > 0
                    && !active.failed.load(Ordering::Acquire)
                    && !active.cancelled.load(Ordering::Acquire)
                {
                    return Some((active.total_size, active.mime_type.clone()));
                }

        if let Ok(meta) = fs::metadata(self.audio_path(&safe_key))
            && meta.len() > 0 {
                return Some((meta.len(), self.lookup_mime(&safe_key)));
            }

        None
    }

    /// Streams the next chunk (`<= 64 KB`) at `cursor..=end` for the local HTTP
    /// streaming server (Android), supporting disk cache, progressive download,
    /// and Data-Saver On-Demand windowed streams.
    pub async fn read_stream_chunk(
        self: &Arc<Self>,
        raw_key: &str,
        cursor: u64,
        end: u64,
    ) -> Option<Vec<u8>> {
        let safe_key: String = raw_key
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        if safe_key.is_empty() || cursor > end {
            return None;
        }

        let chunk_end = end.min(cursor.saturating_add(STREAM_CHUNK_BYTES - 1));

        // Fast path: fully cached on disk
        if let Some(bytes) = read_raw_bytes(&self.audio_path(&safe_key), cursor, chunk_end) {
            return Some(bytes);
        }

        // Data-Saver On-Demand path (long tracks / podcasts / full concerts)
        let on_demand = self.on_demand.read().ok()?.get(&safe_key).cloned();
        if let Some(stream) = on_demand {
            if stream.cancelled.load(Ordering::Acquire) || cursor >= stream.total_size {
                return None;
            }
            let chunk_idx = cursor / ON_DEMAND_CHUNK_BYTES;
            let chunk_base = chunk_idx * ON_DEMAND_CHUNK_BYTES;
            let chunk_data = self.ensure_on_demand_chunk(&stream, chunk_idx).await?;
            let rel_start = (cursor - chunk_base) as usize;
            if rel_start >= chunk_data.len() {
                return None;
            }
            let max_rel_end = ((chunk_end - chunk_base) as usize + 1).min(chunk_data.len());
            self.schedule_on_demand_lookahead(&stream, chunk_idx);
            return Some(chunk_data[rel_start..max_rel_end].to_vec());
        }

        // Progressive path: currently downloading normal song in background
        let active = self.active.read().ok()?.get(&safe_key).cloned();
        let Some(active) = active else {
            return read_raw_bytes(&self.audio_path(&safe_key), cursor, chunk_end);
        };

        let wait_start = Instant::now();
        let mut last_progress = wait_start;
        let mut last_written = active.written_bytes.load(Ordering::Acquire);
        loop {
            if active.cancelled.load(Ordering::Acquire) {
                return None;
            }
            let notified = active.notify.notified();
            let written = active.written_bytes.load(Ordering::Acquire);
            if written > last_written {
                last_written = written;
                last_progress = Instant::now();
            }

            if written > cursor {
                let avail_end = chunk_end.min(written - 1);
                if let Some(bytes) = read_raw_bytes(&self.part_path(&safe_key), cursor, avail_end) {
                    return Some(bytes);
                }
                if let Some(bytes) = read_raw_bytes(&self.audio_path(&safe_key), cursor, chunk_end) {
                    return Some(bytes);
                }
                // Brief pause if Windows is mid-rename/copy from .part -> .audio
                if !active.finished.load(Ordering::Acquire)
                    && !active.failed.load(Ordering::Acquire)
                    && last_progress.elapsed() < Duration::from_secs(20)
                    && wait_start.elapsed() < Duration::from_secs(45)
                {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            }

            if active.finished.load(Ordering::Acquire) {
                return read_raw_bytes(&self.audio_path(&safe_key), cursor, chunk_end);
            }

            if active.failed.load(Ordering::Acquire) {
                return None;
            }

            if last_progress.elapsed() >= Duration::from_secs(20)
                || wait_start.elapsed() >= Duration::from_secs(45)
            {
                return None;
            }

            let _ = tokio::time::timeout(Duration::from_millis(250), notified).await;
        }
    }

    /// Serves an HTTP byte range for Desktop WebView2 (`miotune://`) from completed disk cache,
    /// Data-Saver On-Demand window, or live progressive `.part` file.
    pub async fn read_range_async(
        self: &Arc<Self>,
        raw_key: &str,
        range_header: Option<&str>,
    ) -> Option<RangeSlice> {
        let safe_key: String = raw_key
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        if safe_key.is_empty() {
            return None;
        }

        // Fast path: fully cached on disk
        if let Some(slice) =
            self.read_from_file(&self.audio_path(&safe_key), &safe_key, range_header, None)
        {
            return Some(slice);
        }

        // Data-Saver On-Demand path (long tracks / podcasts / full concerts)
        let on_demand = self.on_demand.read().ok()?.get(&safe_key).cloned();
        if let Some(stream) = on_demand {
            let total = stream.total_size;
            if total == 0 || stream.cancelled.load(Ordering::Acquire) {
                return None;
            }
            let (start, req_end, _) = compute_range(range_header, total)?;
            let chunk_idx = start / ON_DEMAND_CHUNK_BYTES;
            let chunk_base = chunk_idx * ON_DEMAND_CHUNK_BYTES;
            let chunk_data = self.ensure_on_demand_chunk(&stream, chunk_idx).await?;
            let rel_start = (start - chunk_base) as usize;
            if rel_start >= chunk_data.len() {
                return None;
            }
            let chunk_limit_abs = chunk_base + (chunk_data.len() as u64) - 1;
            let actual_end = req_end.min(chunk_limit_abs);
            let rel_end_excl = (actual_end - chunk_base) as usize + 1;
            self.schedule_on_demand_lookahead(&stream, chunk_idx);

            return Some(RangeSlice {
                data: chunk_data[rel_start..rel_end_excl].to_vec(),
                start,
                end: actual_end,
                total,
                mime_type: stream.mime_type.clone(),
                is_partial: true,
            });
        }

        // Progressive path: currently downloading normal song in background
        let active = self.active.read().ok()?.get(&safe_key).cloned();
        let Some(active) = active else {
            return self.read_from_file(&self.audio_path(&safe_key), &safe_key, range_header, None);
        };

        let total = active.total_size;
        if total == 0 {
            return None;
        }

        let (start, end, is_partial) = compute_range(range_header, total)?;

        let wait_start = Instant::now();
        let mut last_progress = wait_start;
        let mut last_written = active.written_bytes.load(Ordering::Acquire);
        loop {
            if active.cancelled.load(Ordering::Acquire) {
                return None;
            }

            let notified = active.notify.notified();
            let written = active.written_bytes.load(Ordering::Acquire);
            if written > last_written {
                last_written = written;
                last_progress = Instant::now();
            }

            if written > start {
                let avail_end = end.min(written - 1);
                if let Some(slice) = read_exact_window(
                    &self.part_path(&safe_key),
                    start,
                    avail_end,
                    total,
                    &active.mime_type,
                    true,
                ) {
                    return Some(slice);
                }
                if let Some(slice) = read_exact_window(
                    &self.audio_path(&safe_key),
                    start,
                    end,
                    total,
                    &active.mime_type,
                    is_partial,
                ) {
                    return Some(slice);
                }
                if !active.finished.load(Ordering::Acquire)
                    && !active.failed.load(Ordering::Acquire)
                    && last_progress.elapsed() < Duration::from_secs(20)
                    && wait_start.elapsed() < Duration::from_secs(45)
                {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            }

            if active.finished.load(Ordering::Acquire) {
                return self.read_from_file(
                    &self.audio_path(&safe_key),
                    &safe_key,
                    range_header,
                    Some(&active.mime_type),
                );
            }

            if active.failed.load(Ordering::Acquire) {
                return None;
            }

            if last_progress.elapsed() >= Duration::from_secs(20)
                || wait_start.elapsed() >= Duration::from_secs(45)
            {
                return None;
            }

            let _ = tokio::time::timeout(Duration::from_millis(250), notified).await;
        }
    }

    fn read_from_file(
        &self,
        path: &PathBuf,
        safe_key: &str,
        range_header: Option<&str>,
        mime_override: Option<&str>,
    ) -> Option<RangeSlice> {
        let meta = fs::metadata(path).ok()?;
        let total = meta.len();
        if total == 0 {
            return None;
        }
        let (start, end, is_partial) = compute_range(range_header, total)?;
        let mime = mime_override
            .map(ToString::to_string)
            .or_else(|| detect_mime_from_file(path).map(|m| self.remember_mime(safe_key, m)))
            .unwrap_or_else(|| self.lookup_mime(safe_key));
        read_exact_window(path, start, end, total, &mime, is_partial)
    }

    pub fn stats(&self) -> CacheStats {
        let entries = self.list_audio_files();
        let total_bytes: u64 = entries.iter().map(|(_, size, _)| *size).sum();
        CacheStats {
            file_count: entries.len(),
            total_bytes,
            max_bytes: self.max_bytes(),
        }
    }

    pub fn clear(&self) -> CacheStats {
        self.cancel_other_downloads("");
        if let Ok(read_dir) = fs::read_dir(&self.dir) {
            for entry in read_dir.flatten() {
                let _ = fs::remove_file(entry.path());
            }
        }
        self.stats()
    }

    pub fn evict_key(&self, video_id: &str, quality: BitrateQuality) {
        let key = Self::make_key(video_id, quality);
        if let Ok(mut guard) = self.active.write()
            && let Some(dl) = guard.remove(&key) {
                dl.cancelled.store(true, Ordering::Release);
                dl.notify.notify_waiters();
            }
        if let Ok(mut guard) = self.on_demand.write()
            && let Some(stream) = guard.remove(&key) {
                stream.cancelled.store(true, Ordering::Release);
                stream.chunk_notify.notify_waiters();
            }
        let _ = fs::remove_file(self.audio_path(&key));
        let _ = fs::remove_file(self.part_path(&key));
        let _ = fs::remove_file(self.tmp_path(&key));
    }

    fn list_audio_files(&self) -> Vec<(PathBuf, u64, SystemTime)> {
        let mut items = Vec::new();
        let Ok(read_dir) = fs::read_dir(&self.dir) else {
            return items;
        };

        for entry in read_dir.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("audio") {
                continue;
            }
            if let Ok(meta) = entry.metadata() {
                let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                items.push((path, meta.len(), modified));
            }
        }
        items
    }

    fn evict_if_needed(&self, protect_key: &str) -> u64 {
        let mut items = self.list_audio_files();
        let mut total: u64 = items.iter().map(|(_, size, _)| *size).sum();
        let limit = self.max_bytes();
        if total <= limit {
            return total;
        }

        items.sort_by_key(|(_, _, modified)| *modified);
        let protect_name = format!("{protect_key}.audio");

        for (path, size, _) in items {
            if total <= limit {
                break;
            }
            if path.file_name().and_then(|n| n.to_str()) == Some(protect_name.as_str()) {
                continue;
            }
            if fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(size);
            }
        }
        total
    }
}

fn detect_mime_from_file(path: &PathBuf) -> Option<&'static str> {
    let mut file = File::open(path).ok()?;
    let mut header = [0u8; 12];
    let n = file.read(&mut header).ok()?;
    if n >= 4 && header[0..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        return Some("audio/webm");
    }
    if n >= 8 && &header[4..8] == b"ftyp" {
        return Some("audio/mp4");
    }
    if n >= 4 && &header[0..4] == b"OggS" {
        return Some("audio/ogg");
    }
    if n >= 4 && &header[0..4] == b"fLaC" {
        return Some("audio/flac");
    }
    if (n >= 3 && &header[0..3] == b"ID3")
        || (n >= 2 && header[0] == 0xFF && (header[1] & 0xE0) == 0xE0)
    {
        return Some("audio/mpeg");
    }
    None
}

fn read_raw_bytes(path: &PathBuf, start: u64, max_end: u64) -> Option<Vec<u8>> {
    if max_end < start {
        return None;
    }
    let meta = fs::metadata(path).ok()?;
    let file_len = meta.len();
    if start >= file_len {
        return None;
    }
    let actual_end = max_end.min(file_len - 1);
    let len = (actual_end - start + 1) as usize;
    let mut file = File::open(path).ok()?;
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

fn read_exact_window(
    path: &PathBuf,
    start: u64,
    end: u64,
    total: u64,
    mime_type: &str,
    is_partial: bool,
) -> Option<RangeSlice> {
    if end < start {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let len = (end - start + 1) as usize;
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).ok()?;

    Some(RangeSlice {
        data: buf,
        start,
        end,
        total,
        mime_type: mime_type.to_string(),
        is_partial,
    })
}

fn compute_range(range_header: Option<&str>, total: u64) -> Option<(u64, u64, bool)> {
    match range_header.and_then(|h| parse_range(h, total)) {
        Some((s, e)) => Some((s, e, true)),
        None => Some((0, total - 1, false)),
    }
}

fn parse_content_range_total(header: &str) -> Option<u64> {
    let (_, total_str) = header.trim().rsplit_once('/')?;
    total_str.trim().parse::<u64>().ok()
}

fn parse_range(header: &str, total: u64) -> Option<(u64, u64)> {
    let spec = header.trim().strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (start_str, end_str) = first.split_once('-')?;

    let start_s = start_str.trim();
    let end_s = end_str.trim();

    if start_s.is_empty() {
        let suffix = end_s.parse::<u64>().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total.saturating_sub(suffix);
        return Some((start, total - 1));
    }

    let start = start_s.parse::<u64>().ok()?;
    if start >= total {
        return None;
    }

    let requested_end = if end_s.is_empty() {
        (start + MAX_RANGE_SLICE_BYTES - 1).min(total - 1)
    } else {
        end_str.trim().parse::<u64>().ok()?.min(total - 1)
    };

    if requested_end < start {
        return None;
    }

    Some((start, requested_end))
}
