//! True streaming HTTP Range [`MediaSource`] with a small bounded LRU chunk cache.
//!
//! Never downloads an entire track into RAM: fetches fixed-size HTTP Range windows
//! (default 256 KB) and retains at most a small bounded LRU window in memory (default
//! 6 chunks = <= 1.5 MB), while pinning chunk 0 when possible so container headers
//! stay fast across seeks.

use lru::LruCache;
use reqwest::Client;
use std::io::{self, Read, Seek, SeekFrom};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::sync::Notify;

/// Default size of each HTTP Range window (256 KB).
pub const DEFAULT_CHUNK_SIZE: usize = 256 * 1024;
/// Default maximum cached chunks in RAM (6 * 256 KB = 1.5 MB max).
pub const DEFAULT_MAX_CACHED_CHUNKS: usize = 6;
/// Hard safety cap on a single HTTP chunk fetch (1 MB) so a misbehaving 200 OK server
/// can never cause unbounded memory growth.
const MAX_SINGLE_FETCH_BYTES: usize = 1024 * 1024;
const HTTP_TIMEOUT_SECS: u64 = 15;
const MAX_RETRIES: usize = 3;
/// Maximum number of stream URL / `visitorData` refreshes attempted on HTTP 403/410 per chunk.
/// Allows escaping YouTube's ~25% GVS A/B experiment bucket (`0.25^4 < 0.4%`) in-place without
/// interrupting playback.
const MAX_URL_REFRESHES: usize = 3;

/// Shared HTTP client for all [`HttpMediaSource`] instances so consecutive tracks reuse
/// keep-alive TCP/TLS connections instead of paying a fresh handshake on every track switch.
fn shared_http_client() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        Client::builder()
            .connect_timeout(Duration::from_secs(HTTP_TIMEOUT_SECS))
            .pool_max_idle_per_host(4)
            .build()
            .unwrap_or_else(|_| Client::new())
    })
}

/// Thread-safe, race-free cancellation token that wakes in-flight async HTTP requests immediately.
#[derive(Default)]
pub struct StreamCancel {
    cancelled: AtomicBool,
    notify: Notify,
}

impl StreamCancel {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub async fn wait_cancelled(&self) {
        loop {
            let notified = self.notify.notified();
            if self.cancelled.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }
}

/// Refreshed stream metadata returned after recovering from an expired URL (`403`/`410`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshedStream {
    pub url: String,
    pub user_agent: Option<String>,
    pub mime_type: String,
    pub content_length: Option<u64>,
}

/// Optional callback used to refresh an expired stream URL (e.g. YouTube HTTP 403/410).
/// Implementations should honor the stream's [`StreamCancel`] token so track switches never block.
pub type UrlRefreshFn = Arc<dyn Fn() -> Option<RefreshedStream> + Send + Sync>;

/// Extracts the normalized base MIME type (before any `; codecs=...` parameters).
pub fn base_mime_type(mime: &str) -> Option<String> {
    let base = mime.split(';').next()?.trim().to_ascii_lowercase();
    if base.is_empty() { None } else { Some(base) }
}

/// Validates that a refreshed stream URL points to a byte-compatible container/size so
/// mid-stream HTTP Range offsets will not decode corrupted audio.
pub fn is_compatible_refresh(
    expected_mime_base: Option<&str>,
    expected_total_len: Option<u64>,
    refreshed: &RefreshedStream,
) -> bool {
    if let (Some(expected), Some(actual)) =
        (expected_mime_base, base_mime_type(&refreshed.mime_type))
        && !expected.eq_ignore_ascii_case(&actual)
    {
        return false;
    }

    if let (Some(expected_len), Some(actual_len)) = (expected_total_len, refreshed.content_length)
        && expected_len != actual_len
    {
        return false;
    }

    !refreshed.url.trim().is_empty()
}

/// Streaming HTTP Range reader implementing Symphonia's [`symphonia::core::io::MediaSource`].
pub struct HttpMediaSource {
    rt: Handle,
    http: Client,
    url: String,
    user_agent: Option<String>,
    expected_mime_base: Option<String>,
    refresh_url: Option<UrlRefreshFn>,
    cancel: Arc<StreamCancel>,
    chunk_size: usize,
    max_cached_chunks: usize,
    total_len: Option<u64>,
    seekable: bool,
    pos: u64,
    cache: LruCache<u64, Vec<u8>>,
    /// Dedicated pinned copy of chunk 0 (container header / moov / cues) when `max_cached_chunks >= 2`.
    chunk_zero: Option<Vec<u8>>,
    /// Counter for diagnostics and unit testing (how many HTTP fetches were performed).
    fetch_count: u64,
}

impl HttpMediaSource {
    /// Opens a streaming HTTP Range source by fetching ONLY the initial chunk (chunk 0)
    /// to probe total length and Range capability without downloading the full track.
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        rt: Handle,
        url: String,
        user_agent: Option<String>,
        mime_type: Option<&str>,
        content_length_hint: Option<u64>,
        cancel: Arc<StreamCancel>,
        refresh_url: Option<UrlRefreshFn>,
    ) -> io::Result<Self> {
        Self::open_with_limits(
            rt,
            url,
            user_agent,
            mime_type,
            content_length_hint,
            cancel,
            refresh_url,
            DEFAULT_CHUNK_SIZE,
            DEFAULT_MAX_CACHED_CHUNKS,
        )
    }

    /// Opens a streaming HTTP Range source with custom chunk size and LRU chunk cap (useful for tests).
    #[allow(clippy::too_many_arguments)]
    pub fn open_with_limits(
        rt: Handle,
        url: String,
        user_agent: Option<String>,
        mime_type: Option<&str>,
        content_length_hint: Option<u64>,
        cancel: Arc<StreamCancel>,
        refresh_url: Option<UrlRefreshFn>,
        chunk_size: usize,
        max_cached_chunks: usize,
    ) -> io::Result<Self> {
        let chunk_size = chunk_size.clamp(4 * 1024, MAX_SINGLE_FETCH_BYTES);
        let max_cached_chunks = max_cached_chunks.max(1);
        // Reserve 1 slot for pinned chunk 0 when capacity >= 2 so total RAM never exceeds `max_cached_chunks * chunk_size`.
        let lru_cap = if max_cached_chunks >= 2 {
            max_cached_chunks - 1
        } else {
            1
        };

        let http = shared_http_client().clone();

        let mut source = Self {
            rt,
            http,
            url,
            user_agent,
            expected_mime_base: mime_type.and_then(base_mime_type),
            refresh_url,
            cancel,
            chunk_size,
            max_cached_chunks,
            total_len: content_length_hint.filter(|&n| n > 0),
            seekable: false,
            pos: 0,
            cache: LruCache::new(NonZeroUsize::new(lru_cap).unwrap()),
            chunk_zero: None,
            fetch_count: 0,
        };

        // Fetch only the first bounded chunk to learn Content-Range / total length.
        let (first_bytes, status_code, detected_total) = source.fetch_range_blocking(0)?;
        if let Some(total) = detected_total {
            source.total_len = Some(total);
        }

        if first_bytes.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Audio stream returned 0 bytes",
            ));
        }

        if status_code == 206 {
            source.seekable = true;
            if source.total_len.is_none() {
                source.total_len = Some(first_bytes.len() as u64);
            }
        } else if status_code == 200 {
            // Only mark seekable when the server declared Content-Length and the entire file fit
            // within chunk 0. Otherwise leave seekable=false and do NOT fabricate total_len.
            if let Some(total) = detected_total {
                source.total_len = Some(total);
                source.seekable = (first_bytes.len() as u64) >= total;
            } else {
                source.seekable = false;
            }
        }

        source.store_chunk(0, first_bytes);
        Ok(source)
    }

    pub fn cached_chunk_count(&self) -> usize {
        self.cache.len() + usize::from(self.chunk_zero.is_some())
    }

    pub fn cached_bytes(&self) -> usize {
        let lru_bytes: usize = self.cache.iter().map(|(_, v)| v.len()).sum();
        let zero_bytes = self.chunk_zero.as_ref().map_or(0, Vec::len);
        lru_bytes + zero_bytes
    }

    pub fn fetch_count(&self) -> u64 {
        self.fetch_count
    }

    fn store_chunk(&mut self, chunk_idx: u64, data: Vec<u8>) {
        if chunk_idx == 0 && self.max_cached_chunks >= 2 {
            self.chunk_zero = Some(data);
        } else {
            self.cache.put(chunk_idx, data);
        }
    }

    fn get_cached_chunk(&mut self, chunk_idx: u64) -> Option<&[u8]> {
        if chunk_idx == 0
            && let Some(ref z) = self.chunk_zero {
                return Some(z.as_slice());
            }
        self.cache.get(&chunk_idx).map(Vec::as_slice)
    }

    fn ensure_chunk(&mut self, chunk_idx: u64) -> io::Result<&[u8]> {
        if self.cancel.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Audio stream cancelled",
            ));
        }

        let has_chunk =
            (chunk_idx == 0 && self.chunk_zero.is_some()) || self.cache.contains(&chunk_idx);
        if !has_chunk {
            let chunk_start = chunk_idx.saturating_mul(self.chunk_size as u64);
            if let Some(total) = self.total_len
                && chunk_start >= total {
                    return Ok(&[]);
                }
            let (data, _status, detected_total) = self.fetch_range_blocking(chunk_idx)?;
            if self.total_len.is_none()
                && let Some(total) = detected_total {
                    self.total_len = Some(total);
                }
            if data.is_empty() {
                return Ok(&[]);
            }
            self.store_chunk(chunk_idx, data);
        }

        Ok(self.get_cached_chunk(chunk_idx).unwrap_or(&[]))
    }

    fn fetch_range_blocking(&mut self, chunk_idx: u64) -> io::Result<(Vec<u8>, u16, Option<u64>)> {
        let start = chunk_idx.saturating_mul(self.chunk_size as u64);
        let end = match self.total_len {
            Some(total) if total > 0 => {
                if start >= total {
                    return Ok((Vec::new(), 416, Some(total)));
                }
                (start + self.chunk_size as u64 - 1).min(total - 1)
            }
            _ => start + self.chunk_size as u64 - 1,
        };

        let max_expected = (end - start + 1).min(self.chunk_size as u64) as usize;
        let mut refresh_count = 0usize;
        let mut network_attempts = 0usize;
        let mut last_err: String;

        loop {
            if self.cancel.is_cancelled() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Audio stream cancelled",
                ));
            }

            let http = self.http.clone();
            let url = self.url.clone();
            let ua = self.user_agent.clone();
            let cancel = Arc::clone(&self.cancel);
            let range_header = format!("bytes={start}-{end}");

            self.fetch_count += 1;

            let fetch_result = self.rt.block_on(async move {
                let mut req = http
                    .get(&url)
                    .timeout(Duration::from_secs(HTTP_TIMEOUT_SECS))
                    .header("Range", &range_header);
                if let Some(ref ua_val) = ua {
                    req = req.header("User-Agent", ua_val);
                }

                let resp = tokio::select! {
                    biased;
                    _ = cancel.wait_cancelled() => {
                        return Err(FetchErr::Cancelled);
                    }
                    res = req.send() => {
                        res.map_err(|e| FetchErr::Network(e.to_string()))?
                    }
                };

                let status = resp.status().as_u16();
                if status == 416 {
                    return Ok((Vec::new(), 416, None));
                }
                if matches!(status, 403 | 410) {
                    return Err(FetchErr::ExpiredUrl(status));
                }
                if !resp.status().is_success() {
                    return Err(FetchErr::HttpStatus(status));
                }
                // For any non-zero byte offset, server MUST honor Range with 206 Partial Content;
                // accepting 200 OK here would silently treat bytes 0..chunk_size as chunk N!
                if chunk_idx > 0 && status != 206 {
                    return Err(FetchErr::RangeIgnored(status));
                }

                let detected_total = resp
                    .headers()
                    .get(reqwest::header::CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_content_range_total)
                    .or_else(|| {
                        if status == 200 {
                            resp.content_length()
                        } else {
                            None
                        }
                    });

                // Stream response incrementally and cap strictly at `max_expected` bytes so
                // even a misbehaving 200 OK server can never load the full track into RAM.
                let mut resp = resp;
                let mut buf = Vec::with_capacity(max_expected.min(64 * 1024));
                while buf.len() < max_expected {
                    let next_chunk = tokio::select! {
                        biased;
                        _ = cancel.wait_cancelled() => {
                            return Err(FetchErr::Cancelled);
                        }
                        chunk = resp.chunk() => {
                            chunk.map_err(|e| FetchErr::Network(e.to_string()))?
                        }
                    };
                    let Some(bytes) = next_chunk else {
                        break;
                    };
                    let remaining = max_expected - buf.len();
                    let take = bytes.len().min(remaining);
                    buf.extend_from_slice(&bytes[..take]);
                    if bytes.len() >= remaining {
                        break;
                    }
                }

                Ok((buf, status, detected_total))
            });

            match fetch_result {
                Ok(ok) => return Ok(ok),
                Err(FetchErr::Cancelled) => {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "Audio stream cancelled",
                    ));
                }
                Err(FetchErr::ExpiredUrl(code)) => {
                    last_err = format!("Stream HTTP {code}");
                    if refresh_count < MAX_URL_REFRESHES {
                        refresh_count += 1;
                        if let Some(ref refresh_cb) = self.refresh_url {
                            let refreshed_stream = refresh_cb();
                            if self.cancel.is_cancelled() {
                                return Err(io::Error::new(
                                    io::ErrorKind::Interrupted,
                                    "Audio stream cancelled",
                                ));
                            }
                            if let Some(new_stream) = refreshed_stream {
                                if is_compatible_refresh(
                                    self.expected_mime_base.as_deref(),
                                    self.total_len,
                                    &new_stream,
                                ) {
                                    self.url = new_stream.url;
                                    self.user_agent = new_stream.user_agent;
                                    continue;
                                }
                                last_err = format!(
                                    "Stream refresh format/length mismatch ({})",
                                    new_stream.mime_type
                                );
                            }
                        }
                    }
                    break;
                }
                Err(FetchErr::RangeIgnored(code)) => {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        format!("Server ignored HTTP Range for chunk {chunk_idx} (HTTP {code})"),
                    ));
                }
                Err(FetchErr::HttpStatus(code)) => {
                    last_err = format!("Stream HTTP {code}");
                    if (400..500).contains(&code) && code != 429 {
                        break;
                    }
                    network_attempts += 1;
                }
                Err(FetchErr::Network(msg)) => {
                    last_err = msg;
                    network_attempts += 1;
                }
            }

            if network_attempts >= MAX_RETRIES {
                break;
            }

            let backoff_ms = 200u64 * (network_attempts as u64);
            let cancel = Arc::clone(&self.cancel);
            let cancelled = self.rt.block_on(async move {
                tokio::select! {
                    biased;
                    _ = cancel.wait_cancelled() => true,
                    _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => false,
                }
            });
            if cancelled {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Audio stream cancelled",
                ));
            }
        }

        Err(io::Error::other(last_err))
    }
}

enum FetchErr {
    Cancelled,
    ExpiredUrl(u16),
    RangeIgnored(u16),
    HttpStatus(u16),
    Network(String),
}

impl Read for HttpMediaSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.cancel.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Audio stream cancelled",
            ));
        }
        if let Some(total) = self.total_len
            && self.pos >= total {
                return Ok(0);
            }

        let chunk_size_u64 = self.chunk_size as u64;
        let chunk_idx = self.pos / chunk_size_u64;
        let offset_in_chunk = (self.pos % chunk_size_u64) as usize;

        let chunk = self.ensure_chunk(chunk_idx)?;
        if offset_in_chunk >= chunk.len() {
            return Ok(0);
        }

        let avail = &chunk[offset_in_chunk..];
        let to_copy = avail.len().min(buf.len());
        buf[..to_copy].copy_from_slice(&avail[..to_copy]);
        self.pos = self.pos.saturating_add(to_copy as u64);
        Ok(to_copy)
    }
}

impl Seek for HttpMediaSource {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        if !self.seekable {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "HTTP audio stream does not support Range seeking",
            ));
        }

        let target: i128 = match style {
            SeekFrom::Start(off) => i128::from(off),
            SeekFrom::Current(delta) => i128::from(self.pos) + i128::from(delta),
            SeekFrom::End(delta) => {
                let total = self.total_len.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::Unsupported,
                        "Cannot seek from end without known content length",
                    )
                })?;
                i128::from(total) + i128::from(delta)
            }
        };

        if target < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Seek before start of stream",
            ));
        }

        let new_pos = target as u64;
        self.pos = new_pos;
        Ok(self.pos)
    }
}

impl symphonia::core::io::MediaSource for HttpMediaSource {
    fn is_seekable(&self) -> bool {
        self.seekable
    }

    fn byte_len(&self) -> Option<u64> {
        self.total_len
    }
}

/// Parses the total byte length from an HTTP `Content-Range` header (e.g. `bytes 0-262143/4194304`).
pub fn parse_content_range_total(header: &str) -> Option<u64> {
    let (_, total_str) = header.trim().rsplit_once('/')?;
    let trimmed = total_str.trim();
    if trimmed == "*" {
        return None;
    }
    trimmed.parse::<u64>().ok()
}
