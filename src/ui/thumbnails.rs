//! Bounded LRU GPU thumbnail cache with strict pre-upload CPU resizing.
//!
//! RAM discipline rules:
//! - Track cover thumbnails are resized to <= `128x128` BEFORE creating an `egui::TextureHandle`.
//! - Banner images are resized to <= `256x256` BEFORE creating an `egui::TextureHandle`.
//! - At most `100` textures live in the LRU cache; older textures are evicted and dropped automatically.
//! - [`ThumbnailCache::clear`] immediately drops every `TextureHandle` (ready for System Tray minimize in Phase 2).
//! - All HTTP downloads and image decodes run off the UI thread with bounded concurrency.

use egui::{ColorImage, Context, TextureHandle, TextureOptions};
use image::imageops::FilterType;
use lru::LruCache;
use reqwest::Client;
use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::sync::{Arc, mpsc};
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::sync::Semaphore;

/// Maximum width/height in pixels for track cover art textures.
pub const MAX_COVER_DIM: u32 = 128;
/// Maximum width/height in pixels for banner/header textures.
pub const MAX_BANNER_DIM: u32 = 256;
/// Hard cap on GPU textures retained in memory at once.
pub const MAX_TEXTURE_CACHE_ENTRIES: usize = 100;
/// Maximum compressed bytes fetched per thumbnail URL (guards against oversized responses).
const MAX_DOWNLOAD_BYTES: usize = 2 * 1024 * 1024;
const MAX_CONCURRENT_FETCHES: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageKind {
    Cover,
    Banner,
}

impl ImageKind {
    pub fn max_dim(self) -> u32 {
        match self {
            Self::Cover => MAX_COVER_DIM,
            Self::Banner => MAX_BANNER_DIM,
        }
    }
}

/// Decoded and resized RGBA8 image ready for GPU texture upload.
#[derive(Debug, Clone)]
pub struct DecodedThumb {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Decodes JPEG/PNG/WebP bytes and strictly downscales to `<= kind.max_dim()` (preserving aspect ratio)
/// BEFORE any GPU texture is allocated.
pub fn decode_and_resize_rgba(bytes: &[u8], kind: ImageKind) -> Option<DecodedThumb> {
    if bytes.is_empty() || bytes.len() > MAX_DOWNLOAD_BYTES {
        return None;
    }

    let img = image::load_from_memory(bytes).ok()?;
    let max_dim = kind.max_dim();
    let resized = if img.width() > max_dim || img.height() > max_dim {
        img.resize(max_dim, max_dim, FilterType::Triangle)
    } else {
        img
    };

    let rgba_img = resized.to_rgba8();
    let (width, height) = rgba_img.dimensions();
    if width == 0 || height == 0 {
        return None;
    }

    Some(DecodedThumb {
        width,
        height,
        rgba: rgba_img.into_raw(),
    })
}

/// Generic bounded LRU store (kept separate so eviction and `clear()` behavior are 100% unit-testable
/// without requiring an OpenGL window).
pub struct BoundedLruStore<V> {
    cap: usize,
    inner: LruCache<String, V>,
}

impl<V> BoundedLruStore<V> {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            cap,
            inner: LruCache::new(NonZeroUsize::new(cap).unwrap()),
        }
    }

    pub fn capacity(&self) -> usize {
        self.cap
    }

    pub fn len(&self) -> usize {
        self.inner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    pub fn contains(&self, key: &str) -> bool {
        self.inner.contains(key)
    }

    pub fn get(&mut self, key: &str) -> Option<&V> {
        self.inner.get(key)
    }

    /// Inserts `(key, value)` and returns any evicted `(old_key, old_value)` pair if over capacity.
    pub fn insert(&mut self, key: String, value: V) -> Option<(String, V)> {
        self.inner.push(key, value)
    }

    /// Drops every cached entry immediately.
    pub fn clear(&mut self) {
        self.inner.clear();
    }
}

struct ThumbJobResult {
    generation: u64,
    key: String,
    image: Option<ColorImage>,
}

/// Async thumbnail fetcher + bounded LRU GPU texture cache (`<= 100` textures).
pub struct ThumbnailCache {
    rt: Handle,
    http: Client,
    semaphore: Arc<Semaphore>,
    generation: u64,
    textures: BoundedLruStore<TextureHandle>,
    in_flight: HashSet<String>,
    failed: HashSet<String>,
    tx: mpsc::Sender<ThumbJobResult>,
    rx: mpsc::Receiver<ThumbJobResult>,
}

impl ThumbnailCache {
    pub fn new(rt: Handle) -> Self {
        Self::with_capacity(rt, MAX_TEXTURE_CACHE_ENTRIES)
    }

    pub fn with_capacity(rt: Handle, capacity: usize) -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(8))
            .user_agent("MioTune/0.1")
            .build()
            .unwrap_or_else(|_| Client::new());
        let (tx, rx) = mpsc::channel();
        Self {
            rt,
            http,
            semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_FETCHES)),
            generation: 0,
            textures: BoundedLruStore::new(capacity),
            in_flight: HashSet::new(),
            failed: HashSet::new(),
            tx,
            rx,
        }
    }

    pub fn len(&self) -> usize {
        self.textures.len()
    }

    pub fn is_empty(&self) -> bool {
        self.textures.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.textures.capacity()
    }

    /// Uploads any background-decoded thumbnails (already resized to <=128/256 px) onto the GPU.
    /// Drops stale results completed before the latest [`Self::clear`] call.
    pub fn poll_uploads(&mut self, ctx: &Context) {
        while let Ok(res) = self.rx.try_recv() {
            if res.generation != self.generation {
                continue;
            }
            self.in_flight.remove(&res.key);
            match res.image {
                Some(color_img) => {
                    let handle =
                        ctx.load_texture(res.key.clone(), color_img, TextureOptions::LINEAR);
                    // Evicted TextureHandle (if any) is dropped right here, freeing GPU memory.
                    let _evicted = self.textures.insert(res.key, handle);
                }
                None => {
                    if self.failed.len() > 256 {
                        self.failed.clear();
                    }
                    self.failed.insert(res.key);
                }
            }
        }
    }

    /// Returns a cached GPU `TextureHandle`, or queues a non-blocking background fetch+decode+resize.
    pub fn get_or_request(
        &mut self,
        url: &str,
        kind: ImageKind,
        ctx: &Context,
    ) -> Option<&TextureHandle> {
        let trimmed = url.trim();
        if trimmed.is_empty()
            || (!trimmed.starts_with("https://") && !trimmed.starts_with("http://"))
        {
            return None;
        }

        let cache_key = make_cache_key(trimmed, kind);
        if self.textures.contains(&cache_key) {
            return self.textures.get(&cache_key);
        }

        if !self.in_flight.contains(&cache_key) && !self.failed.contains(&cache_key) {
            self.in_flight.insert(cache_key.clone());
            let http = self.http.clone();
            let sem = Arc::clone(&self.semaphore);
            let tx = self.tx.clone();
            let ctx_clone = ctx.clone();
            let req_url = trimmed.to_string();
            let generation = self.generation;

            self.rt.spawn(async move {
                let _permit = match sem.acquire_owned().await {
                    Ok(p) => p,
                    Err(_) => return,
                };

                let image = fetch_and_decode(&http, &req_url, kind).await;
                let _ = tx.send(ThumbJobResult {
                    generation,
                    key: cache_key,
                    image,
                });
                ctx_clone.request_repaint();
            });
        }

        None
    }

    /// Immediately drops every cached GPU `TextureHandle`, invalidates in-flight jobs via
    /// generation bump, and resets pending queues. Ready for System Tray minimize in Phase 2.
    pub fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.textures.clear();
        self.in_flight.clear();
        self.failed.clear();
        while self.rx.try_recv().is_ok() {}
    }
}

fn make_cache_key(url: &str, kind: ImageKind) -> String {
    match kind {
        ImageKind::Cover => format!("c:{url}"),
        ImageKind::Banner => format!("b:{url}"),
    }
}

async fn fetch_and_decode(http: &Client, url: &str, kind: ImageKind) -> Option<ColorImage> {
    let mut resp = http.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    if resp.content_length().is_some_and(|n| n as usize > MAX_DOWNLOAD_BYTES) {
        return None;
    }

    let mut bytes = Vec::with_capacity(32 * 1024);
    while let Ok(Some(chunk)) = resp.chunk().await {
        if bytes.len().saturating_add(chunk.len()) > MAX_DOWNLOAD_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }

    // Offload CPU image decoding & downscaling to Tokio's blocking pool so async I/O stays snappy.
    let decoded = tokio::task::spawn_blocking(move || decode_and_resize_rgba(&bytes, kind))
        .await
        .ok()??;

    Some(ColorImage::from_rgba_unmultiplied(
        [decoded.width as usize, decoded.height as usize],
        &decoded.rgba,
    ))
}
