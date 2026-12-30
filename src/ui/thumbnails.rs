//! Bounded LRU GPU thumbnail cache with strict pre-upload CPU resizing.
//!
//! RAM discipline rules:
//! - Track cover thumbnails are resized to <= `128x128` BEFORE creating an `egui::TextureHandle`.
//! - Banner images are resized to <= `256x256` BEFORE creating an `egui::TextureHandle`.
//! - At most `100` textures live in the LRU cache; older textures are evicted and dropped automatically.
//! - [`ThumbnailCache::clear`] immediately drops every `TextureHandle` (ready for System Tray minimize in Phase 2).
//! - All HTTP downloads and image decodes run off the UI thread with bounded concurrency.

use egui::{Color32, ColorImage, Context, TextureHandle, TextureOptions};
use image::imageops::FilterType;
use lru::LruCache;
use reqwest::Client;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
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
const MAX_CONCURRENT_FETCHES: usize = 8;
const MAX_RETRY_ATTEMPTS: u8 = 3;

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

/// Extracts a tasteful, dark-theme-safe ambient glow color from a decoded RGBA8 thumbnail.
/// Prefers saturated mid-tone pixels so black letterbox bars or white borders don't wash out
/// the album art's accent tint; falls back gracefully to a soft muted tone for grayscale covers.
pub fn extract_ambient_color(rgba: &[u8], width: u32, height: u32) -> Option<Color32> {
    let pixel_count = (width as usize).checked_mul(height as usize)?;
    if pixel_count == 0 || rgba.len() < pixel_count * 4 {
        return None;
    }

    let stride = (pixel_count / 256).max(1);
    let mut vivid_r = 0.0f64;
    let mut vivid_g = 0.0f64;
    let mut vivid_b = 0.0f64;
    let mut vivid_w = 0.0f64;

    let mut all_r = 0.0f64;
    let mut all_g = 0.0f64;
    let mut all_b = 0.0f64;
    let mut all_w = 0.0f64;

    let mut idx = 0usize;
    while idx < pixel_count {
        let base = idx * 4;
        let a = rgba[base + 3];
        if a >= 128 {
            let r = rgba[base] as f64 / 255.0;
            let g = rgba[base + 1] as f64 / 255.0;
            let b = rgba[base + 2] as f64 / 255.0;
            let max_c = r.max(g).max(b);
            let min_c = r.min(g).min(b);
            let sat = if max_c > 1e-4 {
                (max_c - min_c) / max_c
            } else {
                0.0
            };

            all_r += r;
            all_g += g;
            all_b += b;
            all_w += 1.0;

            if sat >= 0.18 && (0.14..=0.92).contains(&max_c) {
                // Favor richer saturation and pleasant mid-brightness
                let lum_weight = 1.0 - (max_c - 0.55).abs();
                let w = (sat * sat * 2.5 + 0.15) * lum_weight.max(0.2);
                vivid_r += r * w;
                vivid_g += g * w;
                vivid_b += b * w;
                vivid_w += w;
            }
        }
        idx += stride;
    }

    let (mut r, mut g, mut b) = if vivid_w > 0.05 {
        (vivid_r / vivid_w, vivid_g / vivid_w, vivid_b / vivid_w)
    } else if all_w > 0.0 {
        (all_r / all_w, all_g / all_w, all_b / all_w)
    } else {
        return None;
    };

    // Normalize brightness into a rich, non-glaring dark-theme accent window (`max_c` in 0.42..=0.72)
    let max_c = r.max(g).max(b);
    if max_c > 1e-4 {
        let target_max = max_c.clamp(0.42, 0.72);
        let scale = target_max / max_c;
        r = (r * scale).clamp(0.0, 1.0);
        g = (g * scale).clamp(0.0, 1.0);
        b = (b * scale).clamp(0.0, 1.0);
    } else {
        // Pure black cover -> subtle cool slate tint
        r = 0.28;
        g = 0.28;
        b = 0.34;
    }

    // Gently desaturate extreme neon colors so white text always stays crisp on top
    let avg = (r + g + b) / 3.0;
    r = r * 0.85 + avg * 0.15;
    g = g * 0.85 + avg * 0.15;
    b = b * 0.85 + avg * 0.15;

    Some(Color32::from_rgb(
        (r * 255.0).round() as u8,
        (g * 255.0).round() as u8,
        (b * 255.0).round() as u8,
    ))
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
    ambient: Option<Color32>,
}

/// Async thumbnail fetcher + bounded LRU GPU texture cache (`<= 100` textures).
pub struct ThumbnailCache {
    rt: Handle,
    http: Client,
    semaphore: Arc<Semaphore>,
    generation: u64,
    textures: BoundedLruStore<TextureHandle>,
    ambient_colors: BoundedLruStore<Color32>,
    in_flight: HashSet<String>,
    /// Tracks `(last_failed_at, attempt_count)` so transient network hiccups retry with backoff
    /// instead of permanently banning thumbnails for the rest of the session.
    failed: HashMap<String, (Instant, u8)>,
    tx: mpsc::Sender<ThumbJobResult>,
    rx: mpsc::Receiver<ThumbJobResult>,
}

impl ThumbnailCache {
    pub fn new(rt: Handle) -> Self {
        Self::with_capacity(rt, MAX_TEXTURE_CACHE_ENTRIES)
    }

    pub fn with_capacity(rt: Handle, capacity: usize) -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(12))
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
            .build()
            .unwrap_or_else(|_| Client::new());
        let (tx, rx) = mpsc::channel();
        Self {
            rt,
            http,
            semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_FETCHES)),
            generation: 0,
            textures: BoundedLruStore::new(capacity),
            ambient_colors: BoundedLruStore::new(capacity),
            in_flight: HashSet::new(),
            failed: HashMap::new(),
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
                    self.failed.remove(&res.key);
                    if let Some(col) = res.ambient {
                        let _ = self.ambient_colors.insert(res.key.clone(), col);
                    }
                    let handle =
                        ctx.load_texture(res.key.clone(), color_img, TextureOptions::LINEAR);
                    // Evicted TextureHandle (if any) is dropped right here, freeing GPU memory.
                    let _evicted = self.textures.insert(res.key, handle);
                }
                None => {
                    if self.failed.len() > 256 {
                        self.failed.clear();
                    }
                    let attempts = self
                        .failed
                        .get(&res.key)
                        .map_or(1, |(_, n)| n.saturating_add(1));
                    self.failed.insert(res.key, (Instant::now(), attempts));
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
        self.get_or_request_with_fallback(url, None, kind, ctx)
    }

    /// Same as [`Self::get_or_request`], with an optional fallback URL (e.g. `i.ytimg.com/vi/{id}/hqdefault.jpg`)
    /// tried automatically if the primary thumbnail URL fails or is empty.
    pub fn get_or_request_with_fallback(
        &mut self,
        url: &str,
        fallback_url: Option<&str>,
        kind: ImageKind,
        ctx: &Context,
    ) -> Option<&TextureHandle> {
        let primary = url.trim();
        let fallback = fallback_url
            .map(str::trim)
            .filter(|u| u.starts_with("https://") || u.starts_with("http://"));
        let effective_primary = if primary.starts_with("https://") || primary.starts_with("http://")
        {
            Some(primary)
        } else {
            None
        };

        let key_source = effective_primary.or(fallback)?;
        let cache_key = make_cache_key(key_source, kind);
        if self.textures.contains(&cache_key) {
            return self.textures.get(&cache_key);
        }

        if let Some((last_fail, attempts)) = self.failed.get(&cache_key) {
            if *attempts >= MAX_RETRY_ATTEMPTS {
                return None;
            }
            let cooldown = Duration::from_secs(if *attempts == 1 { 4 } else { 12 });
            if last_fail.elapsed() < cooldown {
                return None;
            }
        }

        if !self.in_flight.contains(&cache_key) {
            self.in_flight.insert(cache_key.clone());
            let http = self.http.clone();
            let sem = Arc::clone(&self.semaphore);
            let tx = self.tx.clone();
            let ctx_clone = ctx.clone();
            let req_primary = effective_primary.map(|u| optimize_thumbnail_url(u, kind));
            let req_fallback = fallback.map(ToString::to_string);
            let generation = self.generation;

            self.rt.spawn(async move {
                let _permit = match sem.acquire_owned().await {
                    Ok(p) => p,
                    Err(_) => return,
                };

                let mut decoded = match req_primary {
                    Some(ref u) => fetch_and_decode(&http, u, kind).await,
                    None => None,
                };
                if decoded.is_none()
                    && let Some(ref fb) = req_fallback
                    && req_primary.as_deref() != Some(fb.as_str())
                {
                    decoded = fetch_and_decode(&http, fb, kind).await;
                }

                let (image, ambient) = match decoded {
                    Some((img, amb)) => (Some(img), amb),
                    None => (None, None),
                };

                let _ = tx.send(ThumbJobResult {
                    generation,
                    key: cache_key,
                    image,
                    ambient,
                });
                ctx_clone.request_repaint();
            });
        }

        None
    }

    /// Returns the precomputed dark-theme ambient glow color for a cached thumbnail, if loaded.
    pub fn ambient_color_for(
        &mut self,
        url: &str,
        fallback_url: Option<&str>,
        kind: ImageKind,
    ) -> Option<Color32> {
        let primary = url.trim();
        let fallback = fallback_url
            .map(str::trim)
            .filter(|u| u.starts_with("https://") || u.starts_with("http://"));
        let effective_primary = if primary.starts_with("https://") || primary.starts_with("http://")
        {
            Some(primary)
        } else {
            None
        };
        let key_source = effective_primary.or(fallback)?;
        let cache_key = make_cache_key(key_source, kind);
        self.ambient_colors.get(&cache_key).copied()
    }

    /// Immediately drops every cached GPU `TextureHandle`, invalidates in-flight jobs via
    /// generation bump, and resets pending queues. Ready for System Tray minimize in Phase 2.
    pub fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.textures.clear();
        self.ambient_colors.clear();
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

/// Requests a right-sized JPEG from Google's thumbnail CDN (`yt3`/`lh3.googleusercontent.com`)
/// instead of downloading oversized `=w544-h544` (140 KB+) assets only to downscale them to 128px.
fn optimize_thumbnail_url(url: &str, kind: ImageKind) -> String {
    if !url.contains("googleusercontent.com/") {
        return url.to_string();
    }
    if let Some(eq_idx) = url.rfind("=w") {
        let target = match kind {
            ImageKind::Cover => "=w160-h160-l90-rj",
            ImageKind::Banner => "=w320-h320-l90-rj",
        };
        return format!("{}{}", &url[..eq_idx], target);
    }
    url.to_string()
}

async fn fetch_and_decode(
    http: &Client,
    url: &str,
    kind: ImageKind,
) -> Option<(ColorImage, Option<Color32>)> {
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

    // Offload CPU image decoding, downscaling & dominant color extraction to Tokio's blocking pool.
    let (decoded, ambient) = tokio::task::spawn_blocking(move || {
        let thumb = decode_and_resize_rgba(&bytes, kind)?;
        let ambient = extract_ambient_color(&thumb.rgba, thumb.width, thumb.height);
        Some((thumb, ambient))
    })
    .await
    .ok()??;

    Some((
        ColorImage::from_rgba_unmultiplied(
            [decoded.width as usize, decoded.height as usize],
            &decoded.rgba,
        ),
        ambient,
    ))
}
