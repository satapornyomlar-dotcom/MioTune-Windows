use crate::core::{
    AlbumPage, AlbumSummary, ArtistPage, ArtistSummary, AudioStreamInfo, BitrateQuality,
    CoreError, HomeCatalog, HomePlaylistCard, HomeShelf, ImportedPlaylist, MusicProvider,
    RadioChip, RadioResponse, SearchResponse, StreamSelection, Track,
};
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, RwLock};

const YOUTUBE_API_BASE: &str = "https://www.youtube.com/youtubei/v1";
const YTM_API_BASE: &str = "https://music.youtube.com/youtubei/v1";
const WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const VISIONOS_UA: &str = "com.google.ios.youtube/1.02 (RealityDevice17,1; U; CPU OS 26_5 like Mac OS X;)";
const REQUEST_TIMEOUT_SECS: u64 = 10;
const DEFAULT_GL: &str = "TH";

/// Direct YouTube / YouTube Music InnerTube API client.
/// Uses WEB_REMIX (gl=TH) for music search, Artist/Album pages, Radio tuner chips,
/// Home Trending & Lyrics, and VISIONOS for direct non-403 audio-only streams.
pub struct InnerTubeClient {
    http: Client,
    visitor_data: RwLock<Option<String>>,
    /// Single-flight guard so concurrent 403 handlers (`HttpMediaSource`, `RollingCache`,
    /// `AudioEngine`) never stampede `sw.js_data` or clobber a freshly rotated clean token.
    visitor_refresh_lock: AsyncMutex<()>,
}

impl Default for InnerTubeClient {
    fn default() -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
            .build()
            .unwrap_or_else(|_| Client::new());

        Self {
            http,
            visitor_data: RwLock::new(None),
            visitor_refresh_lock: AsyncMutex::new(()),
        }
    }
}

impl InnerTubeClient {
    fn web_context() -> Value {
        json!({
            "client": {
                "clientName": "WEB",
                "clientVersion": "2.20250201.00.00",
                "hl": "en",
                "gl": DEFAULT_GL
            }
        })
    }

    fn ytm_context() -> Value {
        json!({
            "client": {
                "clientName": "WEB_REMIX",
                "clientVersion": "1.20250201.01.00",
                "hl": "en",
                "gl": DEFAULT_GL
            }
        })
    }

    fn visionos_context(visitor_data: Option<&str>) -> Value {
        let mut client = json!({
            "clientName": "VISIONOS",
            "clientVersion": "1.02",
            "deviceMake": "Apple",
            "deviceModel": "RealityDevice17,1",
            "osName": "visionOS",
            "osVersion": "26.5",
            "hl": "en",
            "gl": DEFAULT_GL
        });
        if let Some(vd) = visitor_data {
            client["visitorData"] = Value::String(vd.to_string());
        }
        json!({ "client": client })
    }

    async fn fetch_fresh_visitor_data(&self) -> Option<String> {
        let resp = self
            .http
            .get("https://www.youtube.com/sw.js_data")
            .header("User-Agent", WEB_UA)
            .send()
            .await
            .ok()?;

        let text = resp.text().await.ok()?;
        let found = extract_visitor_data(&text)?;
        *self.visitor_data.write().await = Some(found.clone());
        Some(found)
    }

    async fn get_visitor_data(&self) -> Option<String> {
        if let Some(cached) = self.visitor_data.read().await.clone() {
            return Some(cached);
        }
        let _guard = self.visitor_refresh_lock.lock().await;
        if let Some(cached) = self.visitor_data.read().await.clone() {
            return Some(cached);
        }
        self.fetch_fresh_visitor_data().await
    }

    async fn refresh_visitor_data(&self) -> Option<String> {
        *self.visitor_data.write().await = None;
        self.fetch_fresh_visitor_data().await
    }

    /// Compare-And-Swap + single-flight `visitorData` rotation triggered when `googlevideo.com`
    /// rejects mid-stream Range chunks with HTTP 403/410 (e.g. YouTube GVS A/B experiment buckets
    /// like `fexp=...,52227522`). If another concurrent task already rotated away from `failed_vd`,
    /// this reuses the newly rotated token instead of fetching `sw.js_data` again or clobbering it.
    pub async fn rotate_visitor_data_if_matches(&self, failed_vd: Option<&str>) -> Option<String> {
        let _guard = self.visitor_refresh_lock.lock().await;
        let current = self.visitor_data.read().await.clone();
        let should_rotate = match (failed_vd, current.as_deref()) {
            (Some(failed), Some(cur)) => failed == cur,
            (None, _) => true,
            (Some(_), None) => true,
        };
        if !should_rotate {
            return current;
        }
        self.refresh_visitor_data().await
    }

    /// Test-friendly helper to inspect the currently cached `visitorData` token.
    pub async fn current_visitor_data(&self) -> Option<String> {
        self.visitor_data.read().await.clone()
    }

    /// Test-friendly helper to seed or perform CAS rotation against a custom provider closure
    /// without hitting the network.
    pub async fn rotate_visitor_data_with<F, Fut>(
        &self,
        failed_vd: Option<&str>,
        fetcher: F,
    ) -> Option<String>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Option<String>>,
    {
        let _guard = self.visitor_refresh_lock.lock().await;
        let current = self.visitor_data.read().await.clone();
        let should_rotate = match (failed_vd, current.as_deref()) {
            (Some(failed), Some(cur)) => failed == cur,
            (None, _) => true,
            (Some(_), None) => true,
        };
        if !should_rotate {
            return current;
        }
        let fresh = fetcher().await;
        *self.visitor_data.write().await = fresh.clone();
        fresh
    }

    async fn post_json(
        &self,
        base: &str,
        endpoint: &str,
        body: Value,
        user_agent: &str,
        visitor_data: Option<&str>,
        ytm_headers: bool,
    ) -> Result<Value, CoreError> {
        let url = format!("{base}/{endpoint}?prettyPrint=false");
        let mut req = self
            .http
            .post(&url)
            .header("User-Agent", user_agent)
            .header("Content-Type", "application/json");

        if let Some(vd) = visitor_data {
            req = req.header("X-Goog-Visitor-Id", vd);
        }
        if ytm_headers {
            req = req
                .header("Origin", "https://music.youtube.com")
                .header("Referer", "https://music.youtube.com/");
        }

        let resp = req
            .json(&body)
            .send()
            .await
            .map_err(|e| CoreError::Network(e.to_string()))?;

        let status = resp.status();
        if !status.is_success() {
            return Err(CoreError::Network(format!("InnerTube HTTP {status}")));
        }

        let parsed: Value = resp
            .json()
            .await
            .map_err(|e| CoreError::Network(format!("InnerTube JSON error: {e}")))?;

        Ok(parsed)
    }

    /// Pre-warms visitorData in the background on app startup.
    pub async fn warm_up(&self) {
        let _ = self.get_visitor_data().await;
    }

    /// Real-time YouTube Music search autocomplete suggestions.
    pub async fn suggest(&self, input: &str) -> Vec<String> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }

        let body = json!({
            "context": Self::ytm_context(),
            "input": trimmed
        });

        let Ok(val) = self
            .post_json(
                YTM_API_BASE,
                "music/get_search_suggestions",
                body,
                WEB_UA,
                None,
                true,
            )
            .await
        else {
            return Vec::new();
        };

        let mut suggestions = Vec::new();
        let mut seen = HashSet::new();
        collect_suggestions(&val, &mut suggestions, &mut seen, 8);
        suggestions
    }

    /// Rich search returning Top matching Artist + matching Artists + pure Songs in parallel.
    pub async fn search_rich(&self, query: &str) -> Result<SearchResponse, CoreError> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(SearchResponse {
                top_artist: None,
                artists: Vec::new(),
                songs: Vec::new(),
            });
        }

        let all_body = json!({
            "context": Self::ytm_context(),
            "query": trimmed
        });
        let songs_fut = self.search_ytm_songs(trimmed);
        let all_fut = self.post_json(YTM_API_BASE, "search", all_body, WEB_UA, None, true);

        let (songs_res, all_res) = tokio::join!(songs_fut, all_fut);

        let mut songs = songs_res.unwrap_or_default();
        let mut top_artist: Option<ArtistSummary> = None;
        let mut artists: Vec<ArtistSummary> = Vec::new();

        if let Ok(all_val) = all_res {
            let mut seen_artists = HashSet::new();
            collect_search_artists(&all_val, &mut top_artist, &mut artists, &mut seen_artists, 6);
            if songs.is_empty() {
                let mut seen_songs = HashSet::new();
                collect_ytm_songs(&all_val, &mut songs, &mut seen_songs, 25);
            }
        }

        if songs.is_empty() {
            songs = self.search_youtube_fallback(trimmed).await.unwrap_or_default();
        }

        Ok(SearchResponse {
            top_artist,
            artists,
            songs,
        })
    }

    /// Browses a YouTube Music Artist profile (`UC...`) for Top Songs, Albums & Related Artists.
    pub async fn get_artist_page(&self, artist_id: &str) -> Result<ArtistPage, CoreError> {
        let trimmed = artist_id.trim();
        if trimmed.is_empty() {
            return Err(CoreError::InvalidInput("Artist ID cannot be empty".into()));
        }

        let body = json!({
            "context": Self::ytm_context(),
            "browseId": trimmed
        });
        let val = self
            .post_json(YTM_API_BASE, "browse", body, WEB_UA, None, true)
            .await?;

        let header = val
            .pointer("/header/musicImmersiveHeaderRenderer")
            .or_else(|| val.pointer("/header/musicVisualHeaderRenderer"))
            .or_else(|| val.pointer("/header/musicDetailHeaderRenderer"));

        let name = header
            .and_then(|h| extract_text(h.get("title")))
            .unwrap_or_else(|| "Artist".to_string());

        let subscribers = header
            .and_then(|h| {
                extract_text(h.pointer("/subscriptionButton/subscribeButtonRenderer/subscriberCountText"))
                    .or_else(|| {
                        extract_text(h.pointer("/subscriptionButton/subscribeButtonRenderer/longSubscriberCountText"))
                    })
                    .or_else(|| extract_text(h.get("monthlyListenerCount")))
            })
            .unwrap_or_default();

        let thumbnail = header
            .and_then(|h| {
                h.pointer("/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails")
                    .or_else(|| h.pointer("/foregroundThumbnail/musicThumbnailRenderer/thumbnail/thumbnails"))
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.last())
                    .and_then(|t| t.get("url"))
                    .and_then(Value::as_str)
            })
            .unwrap_or_default()
            .to_string();

        let shuffle_playlist_id = header
            .and_then(|h| {
                h.pointer("/playButton/buttonRenderer/navigationEndpoint/watchEndpoint/playlistId")
                    .and_then(Value::as_str)
            })
            .map(ToString::to_string);

        let radio_playlist_id = header
            .and_then(|h| {
                h.pointer("/startRadioButton/buttonRenderer/navigationEndpoint/watchEndpoint/playlistId")
                    .and_then(Value::as_str)
            })
            .map(ToString::to_string);

        let mut top_songs = Vec::new();
        let mut seen_songs = HashSet::new();
        let mut top_songs_playlist_id: Option<String> = None;
        let mut albums = Vec::new();
        let mut seen_albums = HashSet::new();
        let mut related_artists = Vec::new();
        let mut seen_related = HashSet::new();
        seen_related.insert(trimmed.to_string());

        collect_artist_page_sections(
            &val,
            &name,
            trimmed,
            &mut top_songs,
            &mut seen_songs,
            &mut top_songs_playlist_id,
            &mut albums,
            &mut seen_albums,
            &mut related_artists,
            &mut seen_related,
        );

        Ok(ArtistPage {
            id: trimmed.to_string(),
            name,
            subscribers,
            thumbnail,
            shuffle_playlist_id,
            radio_playlist_id,
            top_songs_playlist_id,
            top_songs,
            albums,
            related_artists,
        })
    }

    /// Browses a YouTube Music Album or Single (`MPREb_...`) for its full tracklist.
    pub async fn get_album_page(&self, album_id: &str) -> Result<AlbumPage, CoreError> {
        let trimmed = album_id.trim();
        if trimmed.is_empty() {
            return Err(CoreError::InvalidInput("Album ID cannot be empty".into()));
        }

        let body = json!({
            "context": Self::ytm_context(),
            "browseId": trimmed
        });
        let val = self
            .post_json(YTM_API_BASE, "browse", body, WEB_UA, None, true)
            .await?;

        let mut title = "Album".to_string();
        let mut artist = "Unknown Artist".to_string();
        let mut year = String::new();
        let mut thumbnail = String::new();

        extract_album_header(&val, &mut title, &mut artist, &mut year, &mut thumbnail);

        let mut tracks = Vec::new();
        let mut seen = HashSet::new();
        collect_album_tracks(&val, &artist, &thumbnail, &mut tracks, &mut seen, 100);

        Ok(AlbumPage {
            id: trimmed.to_string(),
            title,
            artist,
            year,
            thumbnail,
            tracks,
        })
    }

    /// Fetches YouTube Music Radio queue + interactive tuner chips (`Popular`, `J-pop`, etc.).
    pub async fn get_radio(
        &self,
        video_id: Option<&str>,
        playlist_id: Option<&str>,
        chip_params: Option<&str>,
    ) -> RadioResponse {
        let vid = video_id.map(str::trim).filter(|s| !s.is_empty());
        let pid = playlist_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| vid.map(|v| format!("RDAMVM{v}")));

        let mut body = json!({
            "context": Self::ytm_context(),
            "isAudioOnly": true
        });
        if let Some(v) = vid {
            body["videoId"] = Value::String(v.to_string());
        }
        if let Some(p) = pid {
            body["playlistId"] = Value::String(p);
        }
        if let Some(params) = chip_params.map(str::trim).filter(|s| !s.is_empty()) {
            body["params"] = Value::String(params.to_string());
        }

        if let Ok(val) = self
            .post_json(YTM_API_BASE, "next", body, WEB_UA, None, true)
            .await
        {
            let mut tracks = Vec::new();
            let mut seen = HashSet::new();
            if let Some(v) = vid {
                seen.insert(v.to_string());
            }
            collect_ytm_radio_tracks(&val, &mut tracks, &mut seen, 40);

            let mut chips = Vec::new();
            let mut seen_chips = HashSet::new();
            collect_radio_chips(&val, &mut chips, &mut seen_chips, 12);

            if !tracks.is_empty() {
                return RadioResponse { tracks, chips };
            }
        }

        // Fallback to standard YouTube /next if YTM Radio returned empty
        if let Some(v) = vid {
            let fallback_body = json!({
                "context": Self::web_context(),
                "videoId": v
            });
            if let Ok(val) = self
                .post_json(YOUTUBE_API_BASE, "next", fallback_body, WEB_UA, None, false)
                .await
            {
                let mut tracks = Vec::new();
                let mut seen = HashSet::new();
                seen.insert(v.to_string());
                collect_tracks_from_value(&val, &mut tracks, &mut seen, 20);
                return RadioResponse {
                    tracks,
                    chips: Vec::new(),
                };
            }
        }

        RadioResponse {
            tracks: Vec::new(),
            chips: Vec::new(),
        }
    }

    pub async fn fetch_related(&self, video_id: &str) -> Vec<Track> {
        self.get_radio(Some(video_id), None, None).await.tracks
    }

    /// Fetches plain-text lyrics for `video_id` directly from YouTube Music's Lyrics tab
    /// (`/next` -> locate `MPLYt_...` lyrics browseId -> `/browse`), used as fallback when
    /// LRCLIB does not have synced lyrics.
    pub async fn get_lyrics(&self, video_id: &str) -> Option<String> {
        let vid = video_id.trim();
        if vid.is_empty() {
            return None;
        }
        let next_body = json!({
            "context": Self::ytm_context(),
            "videoId": vid,
            "isAudioOnly": true
        });
        let next_val = self
            .post_json(YTM_API_BASE, "next", next_body, WEB_UA, None, true)
            .await
            .ok()?;
        let lyrics_browse_id = find_lyrics_browse_id(&next_val)?;

        let browse_body = json!({
            "context": Self::ytm_context(),
            "browseId": lyrics_browse_id
        });
        let browse_val = self
            .post_json(YTM_API_BASE, "browse", browse_body, WEB_UA, None, true)
            .await
            .ok()?;
        find_lyrics_description(&browse_val)
    }

    /// Fetches Trending / Popular songs in Thailand from YouTube Music Home (`FEmusic_home`).
    pub async fn get_home_trending(&self) -> Vec<Track> {
        self.get_home_catalog().await.trending
    }

    /// Fetches real-time YouTube Music Home curated playlist shelves (e.g. "This year in music",
    /// "All Time Hits", "Featured playlists for you", "New releases") plus trending songs by
    /// browsing `FEmusic_home` and following up to 2 continuation pages.
    pub async fn get_home_catalog(&self) -> HomeCatalog {
        let mut catalog = HomeCatalog::default();
        let mut seen_shelves: HashSet<String> = HashSet::new();
        let mut seen_tracks: HashSet<String> = HashSet::new();

        let body = json!({
            "context": Self::ytm_context(),
            "browseId": "FEmusic_home"
        });

        let Ok(first_val) = self
            .post_json(YTM_API_BASE, "browse", body, WEB_UA, None, true)
            .await
        else {
            return catalog;
        };

        let session_vd = first_val
            .pointer("/responseContext/visitorData")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        collect_home_shelves(&first_val, &mut catalog.shelves, &mut seen_shelves, 6);
        collect_ytm_songs(&first_val, &mut catalog.trending, &mut seen_tracks, 20);

        let mut next_token = extract_home_continuation(&first_val);
        let mut pages_followed = 0usize;
        while let Some(token) = next_token {
            if pages_followed >= 3 || catalog.shelves.len() >= 6 {
                break;
            }
            pages_followed += 1;
            let cont_body = json!({
                "context": Self::ytm_context(),
                "continuation": token
            });
            let Ok(page_val) = self
                .post_json(
                    YTM_API_BASE,
                    "browse",
                    cont_body,
                    WEB_UA,
                    session_vd.as_deref(),
                    true,
                )
                .await
            else {
                break;
            };
            collect_home_shelves(&page_val, &mut catalog.shelves, &mut seen_shelves, 6);
            if catalog.trending.len() < 20 {
                collect_ytm_songs(&page_val, &mut catalog.trending, &mut seen_tracks, 20);
            }
            next_token = extract_home_continuation(&page_val);
        }

        // Prioritize flagship editorial shelves (like "This year in music", "All Time Hits",
        // "Featured playlists", "New releases") near the top while keeping live order otherwise.
        catalog.shelves.sort_by_key(|s| {
            let t = s.title.to_ascii_lowercase();
            if t.contains("this year") || t.contains("hits of") {
                0
            } else if t.contains("featured") || t.contains("all time") || t.contains("top") {
                1
            } else if t.contains("new release") || t.contains("chart") || t.contains("mood") {
                2
            } else {
                3
            }
        });

        catalog
    }

    /// Official YouTube Music search restricted to Live / Acoustic / Concert videos.
    pub async fn search_live(&self, query: &str) -> Result<SearchResponse, CoreError> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(SearchResponse {
                top_artist: None,
                artists: Vec::new(),
                songs: Vec::new(),
            });
        }

        let has_live_hint = is_live_acoustic_text(trimmed);
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();

        if has_live_hint {
            if let Ok(items) = self.search_ytm_videos(trimmed, 30).await {
                for mut t in items {
                    if seen.insert(t.id.clone()) {
                        t.media_type = Some("live".to_string());
                        candidates.push(t);
                    }
                }
            }
        } else {
            let live_query = format!("{trimmed} live acoustic");
            let (live_res, raw_res) = tokio::join!(
                self.search_ytm_videos(&live_query, 24),
                self.search_ytm_videos(trimmed, 18),
            );
            for list in [live_res.unwrap_or_default(), raw_res.unwrap_or_default()] {
                for mut t in list {
                    if seen.insert(t.id.clone()) {
                        t.media_type = Some("live".to_string());
                        candidates.push(t);
                    }
                }
            }
        }

        // Prioritize genuine Live / Concert / Acoustic / Session recordings on top
        let mut scored: Vec<(i32, usize, Track)> = candidates
            .into_iter()
            .enumerate()
            .map(|(idx, t)| (live_acoustic_score(&t.title, &t.artist), idx, t))
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

        let strong_count = scored.iter().filter(|(s, _, _)| *s > 0).count();
        let songs: Vec<Track> = if strong_count >= 6 {
            scored
                .into_iter()
                .filter(|(s, _, _)| *s > 0)
                .map(|(_, _, t)| t)
                .take(25)
                .collect()
        } else {
            scored.into_iter().map(|(_, _, t)| t).take(25).collect()
        };

        Ok(SearchResponse {
            top_artist: None,
            artists: Vec::new(),
            songs,
        })
    }

    /// Official YouTube Music search restricted to Podcasts / Episodes.
    pub async fn search_podcasts(&self, query: &str) -> Result<SearchResponse, CoreError> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(SearchResponse {
                top_artist: None,
                artists: Vec::new(),
                songs: Vec::new(),
            });
        }

        let (ep_res, show_res) = tokio::join!(
            self.search_ytm_episodes(trimmed, 25),
            self.search_ytm_podcast_shows(trimmed, 4),
        );

        let mut episodes = Vec::new();
        let mut seen = HashSet::new();

        for mut t in ep_res.unwrap_or_default() {
            if seen.insert(t.id.clone()) {
                t.media_type = Some("podcast".to_string());
                episodes.push(t);
            }
        }

        // If the query matches a podcast show name (e.g. "The Standard", "The Ghost Radio")
        // and direct episode results are sparse, browse the top matching YTM show(s).
        if episodes.len() < 8 {
            let show_ids = show_res.unwrap_or_default();
            for (show_id, show_name) in show_ids.into_iter().take(2) {
                if let Ok(show_eps) = self.browse_ytm_podcast_show(&show_id, &show_name, 15).await {
                    for mut t in show_eps {
                        if seen.insert(t.id.clone()) {
                            t.media_type = Some("podcast".to_string());
                            episodes.push(t);
                            if episodes.len() >= 25 {
                                break;
                            }
                        }
                    }
                }
                if episodes.len() >= 25 {
                    break;
                }
            }
        }

        // Official YTM fallback: unfiltered YTM search with "podcast" hint if still sparse
        if episodes.len() < 5 {
            let q = if trimmed.to_ascii_lowercase().contains("podcast") {
                trimmed.to_string()
            } else {
                format!("{trimmed} podcast")
            };
            let body = json!({
                "context": Self::ytm_context(),
                "query": q
            });
            if let Ok(val) = self
                .post_json(YTM_API_BASE, "search", body, WEB_UA, None, true)
                .await
            {
                let mut extra = Vec::new();
                let mut extra_seen = HashSet::new();
                collect_ytm_podcast_episodes(&val, &mut extra, &mut extra_seen, 20);
                for mut t in extra {
                    if (t.duration_secs >= 480 || is_podcast_text(&t.title, &t.artist))
                        && seen.insert(t.id.clone())
                    {
                        t.media_type = Some("podcast".to_string());
                        episodes.push(t);
                        if episodes.len() >= 25 {
                            break;
                        }
                    }
                }
            }
        }

        Ok(SearchResponse {
            top_artist: None,
            artists: Vec::new(),
            songs: episodes,
        })
    }

    /// Dedicated recommendation feed for the Live / Acoustic tab (Official YTM Videos only).
    pub async fn get_live_feed(&self, top_artists: &[String]) -> Vec<Track> {
        let mut queries: Vec<String> = Vec::new();
        for artist in top_artists.iter().take(2) {
            let clean = artist.trim();
            if !clean.is_empty() && clean != "Unknown Artist" {
                queries.push(format!("{clean} live acoustic"));
            }
        }
        queries.push("live session acoustic concert".to_string());
        queries.push("บันทึกการแสดงสด acoustic live".to_string());
        queries.truncate(3);

        let mut tracks = Vec::new();
        let mut seen = HashSet::new();

        let q0 = queries.first().cloned().unwrap_or_default();
        let q1 = queries.get(1).cloned().unwrap_or_default();
        let q2 = queries.get(2).cloned().unwrap_or_default();

        let f0 = async {
            if q0.is_empty() {
                Vec::new()
            } else {
                self.search_ytm_videos(&q0, 14).await.unwrap_or_default()
            }
        };
        let f1 = async {
            if q1.is_empty() {
                Vec::new()
            } else {
                self.search_ytm_videos(&q1, 14).await.unwrap_or_default()
            }
        };
        let f2 = async {
            if q2.is_empty() {
                Vec::new()
            } else {
                self.search_ytm_videos(&q2, 14).await.unwrap_or_default()
            }
        };

        let (r0, r1, r2) = tokio::join!(f0, f1, f2);
        let mut pool = Vec::new();
        for list in [r0, r1, r2] {
            for mut t in list {
                if seen.insert(t.id.clone()) {
                    t.media_type = Some("live".to_string());
                    pool.push(t);
                }
            }
        }

        let mut scored: Vec<(i32, usize, Track)> = pool
            .into_iter()
            .enumerate()
            .map(|(i, t)| (live_acoustic_score(&t.title, &t.artist), i, t))
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

        let strong = scored.iter().filter(|(s, _, _)| *s > 0).count();
        for (score, _, t) in scored {
            if strong >= 8 && score <= 0 {
                continue;
            }
            tracks.push(t);
            if tracks.len() >= 20 {
                break;
            }
        }
        tracks
    }

    /// Dedicated recommendation feed for the Podcast tab (Official YTM Podcasts only).
    pub async fn get_podcast_feed(&self) -> Vec<Track> {
        let mut episodes = Vec::new();
        let mut seen = HashSet::new();

        // 1. Official YouTube Music Podcasts browse hub (region-aware gl=TH)
        let body = json!({
            "context": Self::ytm_context(),
            "browseId": "FEmusic_podcasts"
        });
        if let Ok(val) = self
            .post_json(YTM_API_BASE, "browse", body, WEB_UA, None, true)
            .await
        {
            collect_ytm_podcast_episodes(&val, &mut episodes, &mut seen, 20);

            if episodes.len() < 10 {
                let mut shows = Vec::new();
                let mut seen_shows = HashSet::new();
                collect_ytm_podcast_shows(&val, &mut shows, &mut seen_shows, 3);
                for (show_id, show_name) in shows {
                    if let Ok(show_eps) = self.browse_ytm_podcast_show(&show_id, &show_name, 8).await {
                        for t in show_eps {
                            if seen.insert(t.id.clone()) {
                                episodes.push(t);
                                if episodes.len() >= 20 {
                                    break;
                                }
                            }
                        }
                    }
                    if episodes.len() >= 20 {
                        break;
                    }
                }
            }
        }

        // 2. Supplement via YTM Episodes search if the browse page returned few direct episodes
        if episodes.len() < 10
            && let Ok(extra) = self.search_ytm_episodes("podcast thailand", 16).await {
                for t in extra {
                    if seen.insert(t.id.clone()) {
                        episodes.push(t);
                        if episodes.len() >= 20 {
                            break;
                        }
                    }
                }
            }

        for t in &mut episodes {
            t.media_type = Some("podcast".to_string());
        }
        episodes
    }

    /// Up Next queue strictly filtered to Live / Acoustic videos.
    pub async fn get_live_up_next(&self, video_id: &str, title: &str, artist: &str) -> Vec<Track> {
        let radio_fut = self.get_radio(Some(video_id), None, None);
        let search_q = if !artist.trim().is_empty() && artist != "Unknown Artist" {
            format!("{} live acoustic", artist.trim())
        } else {
            format!("{} live acoustic", title.trim())
        };
        let search_fut = self.search_ytm_videos(&search_q, 20);

        let (radio, search_res) = tokio::join!(radio_fut, search_fut);

        let mut seen = HashSet::new();
        seen.insert(video_id.to_string());

        let mut candidates = Vec::new();
        for mut t in radio.tracks {
            if seen.insert(t.id.clone()) {
                t.media_type = Some("live".to_string());
                candidates.push(t);
            }
        }
        for mut t in search_res.unwrap_or_default() {
            if seen.insert(t.id.clone()) {
                t.media_type = Some("live".to_string());
                candidates.push(t);
            }
        }

        let mut scored: Vec<(i32, usize, Track)> = candidates
            .into_iter()
            .enumerate()
            .map(|(i, t)| (live_acoustic_score(&t.title, &t.artist), i, t))
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

        let strong = scored.iter().filter(|(s, _, _)| *s > 0).count();
        if strong >= 5 {
            scored
                .into_iter()
                .filter(|(s, _, _)| *s > 0)
                .map(|(_, _, t)| t)
                .take(18)
                .collect()
        } else {
            scored.into_iter().map(|(_, _, t)| t).take(15).collect()
        }
    }

    /// Smart Podcast Up Next queue (capped at 8 items):
    /// 1. Detects multi-part / episodic numbering (Part 1 -> Part 2, EP.12 -> EP.13, ตอนที่ 1 -> 2)
    ///    and promotes the immediate next part (N+1) from the same creator to #1.
    /// 2. Prioritizes other episodes from the same podcast channel/show.
    /// 3. Falls back to related podcast episodes from YTM without mixing short music tracks.
    pub async fn get_podcast_up_next(
        &self,
        video_id: &str,
        title: &str,
        artist: &str,
    ) -> Vec<Track> {
        let parsed_ep = parse_episode_number(title);
        let clean_artist = artist.trim();
        let has_artist = !clean_artist.is_empty() && clean_artist != "Unknown Artist";

        let next_ep_query = match (&parsed_ep, has_artist) {
            (Some((base, num)), true) if !base.is_empty() => {
                format!("{clean_artist} {base} {}", num + 1)
            }
            (Some((base, num)), false) if !base.is_empty() => format!("{base} {}", num + 1),
            (_, true) => clean_artist.to_string(),
            _ => title.trim().to_string(),
        };

        let radio_fut = self.get_radio(Some(video_id), None, None);
        let ep_search_fut = self.search_ytm_episodes(&next_ep_query, 15);
        let channel_search_fut = async {
            if has_artist && parsed_ep.is_some() {
                self.search_ytm_episodes(clean_artist, 12)
                    .await
                    .unwrap_or_default()
            } else {
                Vec::new()
            }
        };

        let (radio, ep_search, channel_eps) =
            tokio::join!(radio_fut, ep_search_fut, channel_search_fut);

        let mut seen = HashSet::new();
        seen.insert(video_id.to_string());

        let mut candidates = Vec::new();
        for list in [
            ep_search.unwrap_or_default(),
            channel_eps,
            radio.tracks,
        ] {
            for mut t in list {
                if seen.insert(t.id.clone()) {
                    t.media_type = Some("podcast".to_string());
                    candidates.push(t);
                }
            }
        }

        let norm_artist = normalize_compare_text(clean_artist);
        let current_base = parsed_ep
            .as_ref()
            .map(|(b, _)| normalize_compare_text(b))
            .unwrap_or_default();

        let mut ranked: Vec<(i32, usize, Track)> = candidates
            .into_iter()
            .enumerate()
            .filter_map(|(idx, t)| {
                let mut score: i32 = 0;
                let cand_artist = normalize_compare_text(&t.artist);
                let same_artist = !norm_artist.is_empty()
                    && !cand_artist.is_empty()
                    && (cand_artist == norm_artist
                        || cand_artist.contains(&norm_artist)
                        || norm_artist.contains(&cand_artist));

                if same_artist {
                    score += 40;
                }

                // Filter out short unrelated music songs from radio fallback
                if !same_artist && t.duration_secs > 0 && t.duration_secs < 420 && !is_podcast_text(&t.title, &t.artist) {
                    return None;
                }

                if let (Some((_, cur_num)), Some((cand_base_raw, cand_num))) =
                    (&parsed_ep, parse_episode_number(&t.title))
                {
                    let cand_base = normalize_compare_text(&cand_base_raw);
                    let series_match = !current_base.is_empty()
                        && !cand_base.is_empty()
                        && (cand_base == current_base
                            || cand_base.contains(&current_base)
                            || current_base.contains(&cand_base)
                            || token_overlap_ratio(&current_base, &cand_base) >= 0.45);

                    if same_artist || series_match {
                        let diff = cand_num - cur_num;
                        if diff == 1 {
                            // Immediate next part (Part 1 -> Part 2 / EP.N -> EP.N+1)!
                            score += if series_match { 250 } else { 150 };
                        } else if diff == 2 {
                            score += if series_match { 140 } else { 85 };
                        } else if diff > 2 && diff <= 5 {
                            score += if series_match { 90 - diff * 5 } else { 50 };
                        } else if diff < 0 {
                            // Penalize previous episodes so we never go backwards (EP.10 -> EP.9)
                            score -= 60;
                        }
                    }
                } else if !current_base.is_empty() {
                    let cand_title_norm = normalize_compare_text(&t.title);
                    if token_overlap_ratio(&current_base, &cand_title_norm) >= 0.5 {
                        score += 35;
                    }
                }

                if is_podcast_text(&t.title, &t.artist) || t.duration_secs >= 600 {
                    score += 10;
                }

                Some((score, idx, t))
            })
            .collect();

        ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        ranked.into_iter().map(|(_, _, t)| t).take(8).collect()
    }

    async fn search_ytm_videos(&self, query: &str, limit: usize) -> Result<Vec<Track>, CoreError> {
        let body = json!({
            "context": Self::ytm_context(),
            "query": query,
            // Official YouTube Music "Videos" filter
            "params": "EgWKAQIQAWoKEAkQBRAKEAMQBA%3D%3D"
        });
        let val = self
            .post_json(YTM_API_BASE, "search", body, WEB_UA, None, true)
            .await?;

        let mut tracks = Vec::new();
        let mut seen = HashSet::new();
        collect_ytm_songs(&val, &mut tracks, &mut seen, limit);
        if tracks.len() < limit {
            collect_ytm_two_row_videos(&val, &mut tracks, &mut seen, limit);
        }
        Ok(tracks)
    }

    async fn search_ytm_episodes(&self, query: &str, limit: usize) -> Result<Vec<Track>, CoreError> {
        let body = json!({
            "context": Self::ytm_context(),
            "query": query,
            // Official YouTube Music "Episodes" filter
            "params": "EgWKAQJIAWoKEAkQBRAKEAMQBA%3D%3D"
        });
        let val = self
            .post_json(YTM_API_BASE, "search", body, WEB_UA, None, true)
            .await?;

        let mut tracks = Vec::new();
        let mut seen = HashSet::new();
        collect_ytm_podcast_episodes(&val, &mut tracks, &mut seen, limit);
        Ok(tracks)
    }

    async fn search_ytm_podcast_shows(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<(String, String)>, CoreError> {
        let body = json!({
            "context": Self::ytm_context(),
            "query": query,
            // Official YouTube Music "Podcasts" (Shows) filter
            "params": "EgWKAQJQAWoKEAkQBRAKEAMQBA%3D%3D"
        });
        let val = self
            .post_json(YTM_API_BASE, "search", body, WEB_UA, None, true)
            .await?;

        let mut shows = Vec::new();
        let mut seen = HashSet::new();
        collect_ytm_podcast_shows(&val, &mut shows, &mut seen, limit);
        Ok(shows)
    }

    async fn browse_ytm_podcast_show(
        &self,
        browse_id: &str,
        default_show_name: &str,
        limit: usize,
    ) -> Result<Vec<Track>, CoreError> {
        let body = json!({
            "context": Self::ytm_context(),
            "browseId": browse_id
        });
        let val = self
            .post_json(YTM_API_BASE, "browse", body, WEB_UA, None, true)
            .await?;

        let mut episodes = Vec::new();
        let mut seen = HashSet::new();
        collect_ytm_podcast_episodes(&val, &mut episodes, &mut seen, limit);
        for ep in &mut episodes {
            if (ep.artist.is_empty() || ep.artist == "Unknown Artist") && !default_show_name.is_empty()
            {
                ep.artist = default_show_name.to_string();
            }
            ep.media_type = Some("podcast".to_string());
        }
        Ok(episodes)
    }

    pub(crate) async fn search_ytm_songs(&self, query: &str) -> Result<Vec<Track>, CoreError> {
        let body = json!({
            "context": Self::ytm_context(),
            "query": query,
            // YouTube Music "Songs" filter
            "params": "EgWKAQIIAWoKEAkQBRAKEAMQBA%3D%3D"
        });
        let val = self
            .post_json(YTM_API_BASE, "search", body, WEB_UA, None, true)
            .await?;

        let mut tracks = Vec::new();
        let mut seen = HashSet::new();
        collect_ytm_songs(&val, &mut tracks, &mut seen, 25);
        Ok(tracks)
    }

    pub(crate) async fn search_youtube_fallback(
        &self,
        query: &str,
    ) -> Result<Vec<Track>, CoreError> {
        let body = json!({
            "context": Self::web_context(),
            "query": query,
            "params": "EgIQAQ%3D%3D"
        });
        let val = self
            .post_json(YOUTUBE_API_BASE, "search", body, WEB_UA, None, false)
            .await?;

        let mut tracks = Vec::new();
        let mut seen = HashSet::new();
        collect_tracks_from_value(&val, &mut tracks, &mut seen, 25);
        Ok(tracks)
    }
}

impl MusicProvider for InnerTubeClient {
    async fn search(&self, query: &str) -> Result<Vec<Track>, CoreError> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }

        match self.search_ytm_songs(trimmed).await {
            Ok(tracks) if !tracks.is_empty() => Ok(tracks),
            _ => self.search_youtube_fallback(trimmed).await,
        }
    }

    async fn get_audio_stream(
        &self,
        video_id: &str,
        quality: BitrateQuality,
    ) -> Result<StreamSelection, CoreError> {
        let trimmed = video_id.trim();
        if trimmed.is_empty() {
            return Err(CoreError::InvalidInput("Video ID cannot be empty".into()));
        }

        let mut vd = self.get_visitor_data().await;
        let mut last_reason = String::new();
        let mut resolved_val: Option<Value> = None;

        for attempt in 0..2 {
            let body = json!({
                "context": Self::visionos_context(vd.as_deref()),
                "videoId": trimmed,
                "contentCheckOk": true,
                "racyCheckOk": true
            });

            match self
                .post_json(
                    YOUTUBE_API_BASE,
                    "player",
                    body,
                    VISIONOS_UA,
                    vd.as_deref(),
                    false,
                )
                .await
            {
                Ok(val) => {
                    if extract_best_audio_stream(&val, quality, VISIONOS_UA).is_some() {
                        resolved_val = Some(val);
                        break;
                    }

                    let status = val
                        .pointer("/playabilityStatus/status")
                        .and_then(Value::as_str)
                        .unwrap_or("UNKNOWN");
                    let reason = val
                        .pointer("/playabilityStatus/reason")
                        .and_then(Value::as_str)
                        .unwrap_or("No audio stream returned");
                    last_reason = format!("{status}: {reason}");

                    if reason.to_ascii_lowercase().contains("confirm your age")
                        || reason.to_ascii_lowercase().contains("age-restricted")
                    {
                        return Err(CoreError::InvalidInput(format!(
                            "Age-restricted track ({reason})"
                        )));
                    }

                    if attempt == 0 {
                        let _guard = self.visitor_refresh_lock.lock().await;
                        vd = self.refresh_visitor_data().await;
                    }
                }
                Err(err) => {
                    last_reason = err.to_string();
                    if attempt == 0 {
                        let _guard = self.visitor_refresh_lock.lock().await;
                        vd = self.refresh_visitor_data().await;
                    }
                }
            }
        }

        let player_val = resolved_val.ok_or({
            if last_reason.is_empty() {
                CoreError::NoAudioStream
            } else {
                CoreError::Network(last_reason)
            }
        })?;

        let mut stream = extract_best_audio_stream(&player_val, quality, VISIONOS_UA)
            .ok_or(CoreError::NoAudioStream)?;
        stream.visitor_data = vd;

        let details = player_val.get("videoDetails");
        let title = details
            .and_then(|d| d.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("Unknown Title")
            .to_string();
        let artist = details
            .and_then(|d| d.get("author"))
            .and_then(Value::as_str)
            .unwrap_or("Unknown Artist")
            .to_string();
        let artist_id = details
            .and_then(|d| d.get("channelId"))
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let duration_secs = details
            .and_then(|d| d.get("lengthSeconds"))
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let thumbnail = details
            .and_then(|d| d.get("thumbnail"))
            .and_then(|t| t.get("thumbnails"))
            .and_then(Value::as_array)
            .and_then(|arr| arr.last())
            .and_then(|t| t.get("url"))
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{trimmed}/hqdefault.jpg"));

        let track = Track {
            id: trimmed.to_string(),
            title,
            artist,
            artist_id,
            thumbnail,
            duration_secs,
            plays: None,
            media_type: None,
        };

        Ok(StreamSelection {
            track,
            stream,
            related: Vec::new(),
            instance_used: "InnerTube (visionOS)".to_string(),
        })
    }

    async fn get_playlist(&self, playlist_id: &str) -> Result<ImportedPlaylist, CoreError> {
        let browse_id = if playlist_id.starts_with("VL") {
            playlist_id.to_string()
        } else {
            format!("VL{playlist_id}")
        };

        // Try YTM browse first (supports OLAK5uy_ artist Top Songs playlists too!)
        let ytm_body = json!({
            "context": Self::ytm_context(),
            "browseId": browse_id
        });
        if let Ok(val) = self
            .post_json(YTM_API_BASE, "browse", ytm_body, WEB_UA, None, true)
            .await
        {
            let mut tracks = Vec::new();
            let mut seen = HashSet::new();
            collect_ytm_songs(&val, &mut tracks, &mut seen, 100);
            if !tracks.is_empty() {
                let name = extract_playlist_title(&val).unwrap_or_else(|| "Playlist".to_string());
                return Ok(ImportedPlaylist {
                    id: playlist_id.to_string(),
                    name,
                    tracks,
                });
            }
        }

        let body = json!({
            "context": Self::web_context(),
            "browseId": browse_id
        });
        let val = self
            .post_json(YOUTUBE_API_BASE, "browse", body, WEB_UA, None, false)
            .await?;

        let name = val
            .pointer("/metadata/playlistMetadataRenderer/title")
            .and_then(Value::as_str)
            .unwrap_or("Imported Playlist")
            .to_string();

        let mut tracks = Vec::new();
        let mut seen = HashSet::new();
        collect_tracks_from_value(&val, &mut tracks, &mut seen, 100);

        Ok(ImportedPlaylist {
            id: playlist_id.to_string(),
            name,
            tracks,
        })
    }
}

pub(crate) fn extract_visitor_data(raw: &str) -> Option<String> {
    let mut rest = raw;
    while let Some(pos) = rest.find("\"Cg") {
        let after = &rest[pos + 1..];
        if let Some(end) = after.find('"') {
            let candidate = &after[..end];
            if candidate.len() >= 16
                && candidate.len() <= 1024
                && !candidate.contains(' ')
                && !candidate.contains('\n')
            {
                return Some(candidate.to_string());
            }
        }
        rest = &rest[pos + 3..];
    }
    None
}

pub(crate) fn extract_best_audio_stream(
    player_val: &Value,
    quality: BitrateQuality,
    user_agent: &str,
) -> Option<AudioStreamInfo> {
    let formats = player_val
        .pointer("/streamingData/adaptiveFormats")
        .and_then(Value::as_array)?;

    let audio_candidates: Vec<&Value> = formats
        .iter()
        .filter(|f| {
            let mime = f.get("mimeType").and_then(Value::as_str).unwrap_or("");
            let url = f.get("url").and_then(Value::as_str).unwrap_or("");
            mime.starts_with("audio/") && !url.is_empty()
        })
        .collect();

    if audio_candidates.is_empty() {
        return None;
    }

    let target_bps: u64 = match quality {
        BitrateQuality::Low => 56_000,
        BitrateQuality::Normal => 128_000,
    };

    let chosen = audio_candidates.into_iter().min_by_key(|f| {
        let bps = f
            .get("averageBitrate")
            .or_else(|| f.get("bitrate"))
            .and_then(Value::as_u64)
            .unwrap_or(128_000);
        let mime = f
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let codec_bonus: u64 = if mime.contains("opus") { 0 } else { 2_000 };
        bps.abs_diff(target_bps).saturating_add(codec_bonus)
    })?;

    let url = chosen.get("url").and_then(Value::as_str)?.to_string();
    let mime_type = chosen
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or("audio/mp4")
        .to_string();
    let bitrate = chosen
        .get("averageBitrate")
        .or_else(|| chosen.get("bitrate"))
        .and_then(Value::as_u64)
        .unwrap_or(128_000);
    let content_length = chosen
        .get("contentLength")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<u64>().ok());

    let codec = if mime_type.to_ascii_lowercase().contains("opus") {
        "opus".to_string()
    } else if mime_type.to_ascii_lowercase().contains("mp4a") {
        "m4a".to_string()
    } else {
        "audio".to_string()
    };

    Some(AudioStreamInfo {
        url,
        mime_type,
        codec,
        bitrate,
        quality_label: format!("{} kbps", (bitrate / 1000).max(1)),
        user_agent: Some(user_agent.to_string()),
        content_length,
        visitor_data: None,
    })
}

fn collect_suggestions(
    val: &Value,
    out: &mut Vec<String>,
    seen: &mut HashSet<String>,
    limit: usize,
) {
    if out.len() >= limit {
        return;
    }
    match val {
        Value::Object(map) => {
            if let Some(renderer) = map.get("searchSuggestionRenderer")
                && let Some(text) = extract_text(renderer.get("suggestion")) {
                    let key = text.to_ascii_lowercase();
                    if !text.is_empty() && seen.insert(key) {
                        out.push(text);
                        if out.len() >= limit {
                            return;
                        }
                    }
                }
            for child in map.values() {
                if out.len() >= limit {
                    break;
                }
                collect_suggestions(child, out, seen, limit);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                if out.len() >= limit {
                    break;
                }
                collect_suggestions(child, out, seen, limit);
            }
        }
        _ => {}
    }
}

fn collect_search_artists(
    val: &Value,
    top_artist: &mut Option<ArtistSummary>,
    artists: &mut Vec<ArtistSummary>,
    seen: &mut HashSet<String>,
    limit: usize,
) {
    match val {
        Value::Object(map) => {
            if let Some(card) = map.get("musicCardShelfRenderer")
                && top_artist.is_none()
                    && let Some(bid) = card
                        .pointer("/title/runs/0/navigationEndpoint/browseEndpoint/browseId")
                        .and_then(Value::as_str)
                        && bid.starts_with("UC") {
                            let name = extract_text(card.get("title")).unwrap_or_default();
                            let subtitle = extract_text(card.get("subtitle")).unwrap_or_default();
                            let thumbnail = card
                                .pointer("/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails")
                                .and_then(Value::as_array)
                                .and_then(|arr| arr.last())
                                .and_then(|t| t.get("url"))
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            if !name.is_empty() && seen.insert(bid.to_string()) {
                                *top_artist = Some(ArtistSummary {
                                    id: bid.to_string(),
                                    name,
                                    subtitle,
                                    thumbnail,
                                });
                            }
                        }

            if artists.len() < limit
                && let Some(row) = map.get("musicResponsiveListItemRenderer")
                    && let Some(bid) = row
                        .pointer("/navigationEndpoint/browseEndpoint/browseId")
                        .and_then(Value::as_str)
                        && bid.starts_with("UC") && seen.insert(bid.to_string()) {
                            let cols = row.get("flexColumns").and_then(Value::as_array);
                            let name = cols
                                .and_then(|c| c.first())
                                .and_then(|c| c.get("musicResponsiveListItemFlexColumnRenderer"))
                                .and_then(|r| extract_text(r.get("text")))
                                .unwrap_or_default();
                            let subtitle = cols
                                .and_then(|c| c.get(1))
                                .and_then(|c| c.get("musicResponsiveListItemFlexColumnRenderer"))
                                .and_then(|r| extract_text(r.get("text")))
                                .unwrap_or_default();
                            let thumbnail = row
                                .pointer("/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails")
                                .and_then(Value::as_array)
                                .and_then(|arr| arr.last())
                                .and_then(|t| t.get("url"))
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            if !name.is_empty() {
                                artists.push(ArtistSummary {
                                    id: bid.to_string(),
                                    name,
                                    subtitle,
                                    thumbnail,
                                });
                            }
                        }

            for child in map.values() {
                collect_search_artists(child, top_artist, artists, seen, limit);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                collect_search_artists(child, top_artist, artists, seen, limit);
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_artist_page_sections(
    val: &Value,
    default_artist: &str,
    default_artist_id: &str,
    top_songs: &mut Vec<Track>,
    seen_songs: &mut HashSet<String>,
    top_songs_playlist_id: &mut Option<String>,
    albums: &mut Vec<AlbumSummary>,
    seen_albums: &mut HashSet<String>,
    related_artists: &mut Vec<ArtistSummary>,
    seen_related: &mut HashSet<String>,
) {
    match val {
        Value::Object(map) => {
            if let Some(shelf) = map.get("musicShelfRenderer") {
                if top_songs_playlist_id.is_none()
                    && let Some(bid) = shelf
                        .pointer("/bottomEndpoint/browseEndpoint/browseId")
                        .and_then(Value::as_str)
                    {
                        *top_songs_playlist_id = Some(bid.to_string());
                    }
                if let Some(contents) = shelf.get("contents").and_then(Value::as_array) {
                    for item in contents {
                        if let Some(r) = item.get("musicResponsiveListItemRenderer")
                            && let Some(mut track) = parse_ytm_song_renderer(r) {
                                if track.artist == "Unknown Artist" {
                                    track.artist = default_artist.to_string();
                                }
                                if track.artist_id.is_none() {
                                    track.artist_id = Some(default_artist_id.to_string());
                                }
                                if seen_songs.insert(track.id.clone()) {
                                    top_songs.push(track);
                                }
                            }
                    }
                }
            }

            if let Some(item) = map.get("musicTwoRowItemRenderer")
                && let Some(bid) = item
                    .pointer("/navigationEndpoint/browseEndpoint/browseId")
                    .and_then(Value::as_str)
                {
                    let title = extract_text(item.get("title")).unwrap_or_default();
                    let subtitle = extract_text(item.get("subtitle")).unwrap_or_default();
                    let thumbnail = item
                        .pointer("/thumbnailRenderer/musicThumbnailRenderer/thumbnail/thumbnails")
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.last())
                        .and_then(|t| t.get("url"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();

                    if bid.starts_with("MPREb_") && !title.is_empty() && albums.len() < 16 {
                        if seen_albums.insert(bid.to_string()) {
                            albums.push(AlbumSummary {
                                id: bid.to_string(),
                                title,
                                subtitle,
                                thumbnail,
                            });
                        }
                    } else if bid.starts_with("UC")
                        && !title.is_empty()
                        && related_artists.len() < 10
                        && seen_related.insert(bid.to_string()) {
                            related_artists.push(ArtistSummary {
                                id: bid.to_string(),
                                name: title,
                                subtitle,
                                thumbnail,
                            });
                        }
                }

            for child in map.values() {
                collect_artist_page_sections(
                    child,
                    default_artist,
                    default_artist_id,
                    top_songs,
                    seen_songs,
                    top_songs_playlist_id,
                    albums,
                    seen_albums,
                    related_artists,
                    seen_related,
                );
            }
        }
        Value::Array(arr) => {
            for child in arr {
                collect_artist_page_sections(
                    child,
                    default_artist,
                    default_artist_id,
                    top_songs,
                    seen_songs,
                    top_songs_playlist_id,
                    albums,
                    seen_albums,
                    related_artists,
                    seen_related,
                );
            }
        }
        _ => {}
    }
}

fn extract_album_header(
    val: &Value,
    title: &mut String,
    artist: &mut String,
    year: &mut String,
    thumbnail: &mut String,
) {
    match val {
        Value::Object(map) => {
            if let Some(h) = map
                .get("musicResponsiveHeaderRenderer")
                .or_else(|| map.get("musicDetailHeaderRenderer"))
            {
                if let Some(t) = extract_text(h.get("title")) {
                    *title = t;
                }
                if let Some(sub) = extract_text(h.get("straplineTextOne"))
                    .or_else(|| extract_text(h.get("subtitle")))
                {
                    let parts: Vec<&str> = sub.split(" • ").map(str::trim).collect();
                    if let Some(first) = parts.first() {
                        if !first.eq_ignore_ascii_case("Album")
                            && !first.eq_ignore_ascii_case("Single")
                            && !first.eq_ignore_ascii_case("EP")
                        {
                            *artist = (*first).to_string();
                        } else if let Some(second) = parts.get(1) {
                            *artist = (*second).to_string();
                        }
                    }
                }
                if let Some(sub) = extract_text(h.get("subtitle")) {
                    for part in sub.split(" • ").map(str::trim) {
                        if part.len() == 4 && part.chars().all(|c| c.is_ascii_digit()) {
                            *year = part.to_string();
                        }
                    }
                }
                if let Some(url) = h
                    .pointer("/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.last())
                    .and_then(|t| t.get("url"))
                    .and_then(Value::as_str)
                {
                    *thumbnail = url.to_string();
                }
                return;
            }
            for child in map.values() {
                extract_album_header(child, title, artist, year, thumbnail);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                extract_album_header(child, title, artist, year, thumbnail);
            }
        }
        _ => {}
    }
}

fn collect_album_tracks(
    val: &Value,
    album_artist: &str,
    album_thumb: &str,
    out: &mut Vec<Track>,
    seen: &mut HashSet<String>,
    limit: usize,
) {
    if out.len() >= limit {
        return;
    }
    match val {
        Value::Object(map) => {
            if let Some(r) = map.get("musicResponsiveListItemRenderer")
                && let Some(id) = r
                    .pointer("/playlistItemData/videoId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let cols = r.get("flexColumns").and_then(Value::as_array);
                    let title = cols
                        .and_then(|c| c.first())
                        .and_then(|c| c.get("musicResponsiveListItemFlexColumnRenderer"))
                        .and_then(|x| extract_text(x.get("text")))
                        .unwrap_or_default();
                    let dur_text = r
                        .pointer("/fixedColumns/0/musicResponsiveListItemFixedColumnRenderer/text")
                        .and_then(|v| extract_text(Some(v)));
                    let duration_secs = dur_text
                        .as_deref()
                        .and_then(parse_duration_str)
                        .unwrap_or(0);
                    let plays = cols
                        .and_then(|c| c.get(2))
                        .and_then(|c| c.get("musicResponsiveListItemFlexColumnRenderer"))
                        .and_then(|x| extract_text(x.get("text")))
                        .filter(|s| s.to_ascii_lowercase().contains("play"));

                    if !title.is_empty() && seen.insert(id.to_string()) {
                        out.push(Track {
                            id: id.to_string(),
                            title,
                            artist: album_artist.to_string(),
                            artist_id: None,
                            thumbnail: if album_thumb.is_empty() {
                                format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg")
                            } else {
                                album_thumb.to_string()
                            },
                            duration_secs,
                            plays,
                            media_type: None,
                        });
                    }
                }
            for child in map.values() {
                if out.len() >= limit {
                    break;
                }
                collect_album_tracks(child, album_artist, album_thumb, out, seen, limit);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                if out.len() >= limit {
                    break;
                }
                collect_album_tracks(child, album_artist, album_thumb, out, seen, limit);
            }
        }
        _ => {}
    }
}

fn collect_radio_chips(
    val: &Value,
    out: &mut Vec<RadioChip>,
    seen: &mut HashSet<String>,
    limit: usize,
) {
    if out.len() >= limit {
        return;
    }
    match val {
        Value::Object(map) => {
            if let Some(chip) = map.get("chipCloudChipRenderer")
                && let Some(label) = extract_text(chip.get("text")) {
                    let params = chip
                        .pointer("/navigationEndpoint/queueUpdateCommand/fetchContentsCommand/watchEndpoint/params")
                        .or_else(|| chip.pointer("/navigationEndpoint/watchEndpoint/params"))
                        .and_then(Value::as_str);
                    if let Some(p) = params
                        && !p.is_empty() && seen.insert(label.to_ascii_lowercase()) {
                            out.push(RadioChip {
                                label,
                                params: p.to_string(),
                            });
                        }
                }
            for child in map.values() {
                if out.len() >= limit {
                    break;
                }
                collect_radio_chips(child, out, seen, limit);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                if out.len() >= limit {
                    break;
                }
                collect_radio_chips(child, out, seen, limit);
            }
        }
        _ => {}
    }
}

fn extract_playlist_title(val: &Value) -> Option<String> {
    match val {
        Value::Object(map) => {
            if let Some(h) = map
                .get("musicResponsiveHeaderRenderer")
                .or_else(|| map.get("musicDetailHeaderRenderer"))
                .or_else(|| map.get("musicEditablePlaylistDetailHeaderRenderer"))
                && let Some(t) = extract_text(h.get("title")) {
                    return Some(t);
                }
            for child in map.values() {
                if let Some(found) = extract_playlist_title(child) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => {
            for child in arr {
                if let Some(found) = extract_playlist_title(child) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn collect_ytm_songs(
    val: &Value,
    out: &mut Vec<Track>,
    seen: &mut HashSet<String>,
    limit: usize,
) {
    if out.len() >= limit {
        return;
    }
    match val {
        Value::Object(map) => {
            if let Some(renderer) = map.get("musicResponsiveListItemRenderer")
                && let Some(track) = parse_ytm_song_renderer(renderer)
                    && seen.insert(track.id.clone()) {
                        out.push(track);
                        if out.len() >= limit {
                            return;
                        }
                    }
            for child in map.values() {
                if out.len() >= limit {
                    break;
                }
                collect_ytm_songs(child, out, seen, limit);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                if out.len() >= limit {
                    break;
                }
                collect_ytm_songs(child, out, seen, limit);
            }
        }
        _ => {}
    }
}

fn extract_artist_id_from_runs(val: Option<&Value>) -> Option<String> {
    let runs = val?.get("runs")?.as_array()?;
    for run in runs {
        if let Some(bid) = run
            .pointer("/navigationEndpoint/browseEndpoint/browseId")
            .and_then(Value::as_str)
            && bid.starts_with("UC") {
                return Some(bid.to_string());
            }
    }
    None
}

pub(crate) fn parse_ytm_song_renderer(r: &Value) -> Option<Track> {
    let id = r
        .pointer("/playlistItemData/videoId")
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    if id.is_empty() {
        return None;
    }

    let cols = r.get("flexColumns").and_then(Value::as_array)?;
    let col_text_val = |idx: usize| -> Option<&Value> {
        cols.get(idx)?
            .get("musicResponsiveListItemFlexColumnRenderer")?
            .get("text")
    };
    let col_text = |idx: usize| -> Option<String> { extract_text(col_text_val(idx)) };

    let title = col_text(0)?;
    if title.is_empty() {
        return None;
    }

    let mut artist = "Unknown Artist".to_string();
    let artist_id = extract_artist_id_from_runs(col_text_val(1));
    let mut duration_secs: i64 = 0;
    let mut plays: Option<String> = None;

    if let Some(meta) = col_text(1) {
        let parts: Vec<&str> = meta
            .split(" • ")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        for (i, part) in parts.iter().enumerate() {
            if let Some(d) = parse_duration_str(part) {
                duration_secs = d;
            } else if part.to_ascii_lowercase().contains("play") {
                plays = Some((*part).to_string());
            } else if i == 0 {
                artist = (*part).to_string();
            }
        }
    }

    if let Some(col2) = col_text(2)
        && col2.to_ascii_lowercase().contains("play") {
            plays = Some(col2);
        }

    if duration_secs == 0
        && let Some(dur_str) = r
            .pointer("/fixedColumns/0/musicResponsiveListItemFixedColumnRenderer/text")
            .and_then(|v| extract_text(Some(v)))
            && let Some(d) = parse_duration_str(&dur_str) {
                duration_secs = d;
            }

    let thumbnail = r
        .pointer("/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails")
        .and_then(Value::as_array)
        .and_then(|arr| arr.last())
        .and_then(|t| t.get("url"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"));

    Some(Track {
        id,
        title,
        artist,
        artist_id,
        thumbnail,
        duration_secs,
        plays,
        media_type: None,
    })
}

fn collect_ytm_radio_tracks(
    val: &Value,
    out: &mut Vec<Track>,
    seen: &mut HashSet<String>,
    limit: usize,
) {
    if out.len() >= limit {
        return;
    }
    match val {
        Value::Object(map) => {
            if let Some(renderer) = map.get("playlistPanelVideoRenderer")
                && let Some(track) = parse_ytm_radio_renderer(renderer)
                    && seen.insert(track.id.clone()) {
                        out.push(track);
                        if out.len() >= limit {
                            return;
                        }
                    }
            for child in map.values() {
                if out.len() >= limit {
                    break;
                }
                collect_ytm_radio_tracks(child, out, seen, limit);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                if out.len() >= limit {
                    break;
                }
                collect_ytm_radio_tracks(child, out, seen, limit);
            }
        }
        _ => {}
    }
}

fn parse_ytm_radio_renderer(r: &Value) -> Option<Track> {
    let id = r.get("videoId").and_then(Value::as_str)?.trim().to_string();
    if id.is_empty() {
        return None;
    }

    let title = extract_text(r.get("title"))?;
    if title.is_empty() {
        return None;
    }

    let artist_id = extract_artist_id_from_runs(r.get("longBylineText"))
        .or_else(|| extract_artist_id_from_runs(r.get("shortBylineText")));

    let artist = r
        .pointer("/longBylineText/runs/0/text")
        .or_else(|| r.pointer("/shortBylineText/runs/0/text"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Unknown Artist".to_string());

    let duration_secs = extract_text(r.get("lengthText"))
        .and_then(|t| parse_duration_str(&t))
        .unwrap_or(0);

    let thumbnail = r
        .pointer("/thumbnail/thumbnails")
        .and_then(Value::as_array)
        .and_then(|arr| arr.last())
        .and_then(|t| t.get("url"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"));

    Some(Track {
        id,
        title,
        artist,
        artist_id,
        thumbnail,
        duration_secs,
        plays: None,
        media_type: None,
    })
}

fn collect_tracks_from_value(
    val: &Value,
    out: &mut Vec<Track>,
    seen: &mut HashSet<String>,
    limit: usize,
) {
    if out.len() >= limit {
        return;
    }

    match val {
        Value::Object(map) => {
            for key in ["videoRenderer", "compactVideoRenderer", "playlistVideoRenderer"] {
                if let Some(renderer) = map.get(key)
                    && let Some(track) = parse_video_renderer(renderer)
                        && seen.insert(track.id.clone()) {
                            out.push(track);
                            if out.len() >= limit {
                                return;
                            }
                        }
            }

            for child in map.values() {
                if out.len() >= limit {
                    break;
                }
                collect_tracks_from_value(child, out, seen, limit);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                if out.len() >= limit {
                    break;
                }
                collect_tracks_from_value(child, out, seen, limit);
            }
        }
        _ => {}
    }
}

fn parse_video_renderer(v: &Value) -> Option<Track> {
    let id = v.get("videoId").and_then(Value::as_str)?.trim().to_string();
    if id.is_empty() {
        return None;
    }

    let title = extract_text(v.get("title"))?;
    if title.is_empty() {
        return None;
    }

    let artist = extract_text(v.get("ownerText"))
        .or_else(|| extract_text(v.get("longBylineText")))
        .or_else(|| extract_text(v.get("shortBylineText")))
        .unwrap_or_else(|| "Unknown Artist".to_string());

    let duration_secs = v
        .get("lengthSeconds")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<i64>().ok())
        .or_else(|| extract_text(v.get("lengthText")).and_then(|t| parse_duration_str(&t)))
        .unwrap_or(0);

    let thumbnail = v
        .pointer("/thumbnail/thumbnails")
        .and_then(Value::as_array)
        .and_then(|arr| arr.last())
        .and_then(|t| t.get("url"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"));

    Some(Track {
        id,
        title,
        artist,
        artist_id: None,
        thumbnail,
        duration_secs,
        plays: None,
        media_type: None,
    })
}

fn collect_ytm_podcast_episodes(
    val: &Value,
    out: &mut Vec<Track>,
    seen: &mut HashSet<String>,
    limit: usize,
) {
    if out.len() >= limit {
        return;
    }
    match val {
        Value::Object(map) => {
            if let Some(renderer) = map.get("musicMultiRowListItemRenderer")
                && let Some(track) = parse_ytm_multi_row_renderer(renderer)
                    && seen.insert(track.id.clone()) {
                        out.push(track);
                        if out.len() >= limit {
                            return;
                        }
                    }
            if let Some(renderer) = map.get("musicResponsiveListItemRenderer")
                && let Some(mut track) = parse_ytm_song_renderer(renderer) {
                    track.media_type = Some("podcast".to_string());
                    if seen.insert(track.id.clone()) {
                        out.push(track);
                        if out.len() >= limit {
                            return;
                        }
                    }
                }
            if let Some(renderer) = map.get("musicTwoRowItemRenderer")
                && let Some(mut track) = parse_ytm_two_row_video_renderer(renderer) {
                    track.media_type = Some("podcast".to_string());
                    if seen.insert(track.id.clone()) {
                        out.push(track);
                        if out.len() >= limit {
                            return;
                        }
                    }
                }
            for child in map.values() {
                if out.len() >= limit {
                    break;
                }
                collect_ytm_podcast_episodes(child, out, seen, limit);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                if out.len() >= limit {
                    break;
                }
                collect_ytm_podcast_episodes(child, out, seen, limit);
            }
        }
        _ => {}
    }
}

fn collect_ytm_two_row_videos(
    val: &Value,
    out: &mut Vec<Track>,
    seen: &mut HashSet<String>,
    limit: usize,
) {
    if out.len() >= limit {
        return;
    }
    match val {
        Value::Object(map) => {
            if let Some(renderer) = map.get("musicTwoRowItemRenderer")
                && let Some(track) = parse_ytm_two_row_video_renderer(renderer)
                    && seen.insert(track.id.clone()) {
                        out.push(track);
                        if out.len() >= limit {
                            return;
                        }
                    }
            for child in map.values() {
                if out.len() >= limit {
                    break;
                }
                collect_ytm_two_row_videos(child, out, seen, limit);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                if out.len() >= limit {
                    break;
                }
                collect_ytm_two_row_videos(child, out, seen, limit);
            }
        }
        _ => {}
    }
}

fn collect_ytm_podcast_shows(
    val: &Value,
    out: &mut Vec<(String, String)>,
    seen: &mut HashSet<String>,
    limit: usize,
) {
    if out.len() >= limit {
        return;
    }
    match val {
        Value::Object(map) => {
            if let Some(row) = map.get("musicResponsiveListItemRenderer")
                && let Some(bid) = row
                    .pointer("/navigationEndpoint/browseEndpoint/browseId")
                    .and_then(Value::as_str)
                    && (bid.starts_with("MPSP") || bid.starts_with("VLPL"))
                        && seen.insert(bid.to_string())
                    {
                        let title = row
                            .pointer("/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text")
                            .and_then(|v| extract_text(Some(v)))
                            .unwrap_or_default();
                        out.push((bid.to_string(), title));
                        if out.len() >= limit {
                            return;
                        }
                    }
            if let Some(item) = map.get("musicTwoRowItemRenderer")
                && let Some(bid) = item
                    .pointer("/navigationEndpoint/browseEndpoint/browseId")
                    .and_then(Value::as_str)
                    && (bid.starts_with("MPSP") || bid.starts_with("VLPL"))
                        && seen.insert(bid.to_string())
                    {
                        let title = extract_text(item.get("title")).unwrap_or_default();
                        out.push((bid.to_string(), title));
                        if out.len() >= limit {
                            return;
                        }
                    }
            for child in map.values() {
                if out.len() >= limit {
                    break;
                }
                collect_ytm_podcast_shows(child, out, seen, limit);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                if out.len() >= limit {
                    break;
                }
                collect_ytm_podcast_shows(child, out, seen, limit);
            }
        }
        _ => {}
    }
}

fn find_first_watch_video_id(val: &Value) -> Option<String> {
    match val {
        Value::Object(map) => {
            if let Some(we) = map.get("watchEndpoint")
                && let Some(vid) = we.get("videoId").and_then(Value::as_str) {
                    let clean = vid.trim();
                    if !clean.is_empty() {
                        return Some(clean.to_string());
                    }
                }
            for child in map.values() {
                if let Some(found) = find_first_watch_video_id(child) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => {
            for child in arr {
                if let Some(found) = find_first_watch_video_id(child) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

/// Parses YouTube Music Podcast Episode items (`musicMultiRowListItemRenderer`).
fn parse_ytm_multi_row_renderer(r: &Value) -> Option<Track> {
    let id = r
        .pointer("/onTap/watchEndpoint/videoId")
        .or_else(|| {
            r.pointer(
                "/overlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint/videoId",
            )
        })
        .or_else(|| r.pointer("/title/runs/0/navigationEndpoint/watchEndpoint/videoId"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| find_first_watch_video_id(r))?;

    let title = extract_text(r.get("title"))?;
    if title.is_empty() {
        return None;
    }

    let mut artist = extract_text(r.get("secondTitle"))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Podcast".to_string());
    let artist_id = extract_artist_id_from_runs(r.get("secondTitle"))
        .or_else(|| extract_artist_id_from_runs(r.get("subtitle")));

    let mut duration_secs: i64 = 0;
    let mut plays: Option<String> = None;

    if let Some(sub) = extract_text(r.get("subtitle")) {
        for part in sub.split(" • ").map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(d) = parse_duration_str(part) {
                duration_secs = d;
            } else if artist == "Podcast"
                && !part.chars().any(|c| c.is_ascii_digit())
                && part.len() >= 2
            {
                artist = part.to_string();
            } else if plays.is_none() && part.len() <= 24 {
                plays = Some(part.to_string());
            }
        }
    }

    if duration_secs == 0
        && let Some(pb) = r
            .pointer("/playbackProgress/musicPlaybackProgressRenderer/durationText")
            .and_then(|v| extract_text(Some(v)))
            && let Some(d) = parse_duration_str(&pb) {
                duration_secs = d;
            }

    let thumbnail = r
        .pointer("/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails")
        .and_then(Value::as_array)
        .and_then(|arr| arr.last())
        .and_then(|t| t.get("url"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"));

    Some(Track {
        id,
        title,
        artist,
        artist_id,
        thumbnail,
        duration_secs,
        plays,
        media_type: Some("podcast".to_string()),
    })
}

fn parse_ytm_two_row_video_renderer(r: &Value) -> Option<Track> {
    let id = r
        .pointer("/navigationEndpoint/watchEndpoint/videoId")
        .or_else(|| {
            r.pointer(
                "/thumbnailOverlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint/videoId",
            )
        })
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    if id.is_empty() {
        return None;
    }

    let title = extract_text(r.get("title"))?;
    if title.is_empty() {
        return None;
    }

    let mut artist = "Unknown Artist".to_string();
    let artist_id = extract_artist_id_from_runs(r.get("subtitle"));
    let mut duration_secs: i64 = 0;

    if let Some(sub) = extract_text(r.get("subtitle")) {
        for (i, part) in sub
            .split(" • ")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .enumerate()
        {
            if let Some(d) = parse_duration_str(part) {
                duration_secs = d;
            } else if (i == 0 || artist == "Unknown Artist") && !part.eq_ignore_ascii_case("episode") {
                artist = part.to_string();
            }
        }
    }

    let thumbnail = r
        .pointer("/thumbnailRenderer/musicThumbnailRenderer/thumbnail/thumbnails")
        .and_then(Value::as_array)
        .and_then(|arr| arr.last())
        .and_then(|t| t.get("url"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"));

    Some(Track {
        id,
        title,
        artist,
        artist_id,
        thumbnail,
        duration_secs,
        plays: None,
        media_type: None,
    })
}

fn is_live_acoustic_text(text: &str) -> bool {
    live_acoustic_score(text, "") > 0
}

pub(crate) fn live_acoustic_score(title: &str, artist: &str) -> i32 {
    let t = title.to_ascii_lowercase();
    let a = artist.to_ascii_lowercase();
    let mut score = 0;

    let strong_keywords = [
        "live session",
        "live performance",
        "live version",
        "live concert",
        "live at ",
        "live from ",
        "live in ",
        "(live)",
        "[live]",
        "| live",
        "- live",
        "acoustic",
        "unplugged",
        "the first take",
        "tiny desk",
        "mtv unplugged",
        "studio live",
        "concert",
        "แสดงสด",
        "บันทึกการแสดงสด",
        "อะคูสติก",
        "ร้องสด",
        "เล่นสด",
        "คอนเสิร์ต",
    ];
    for kw in strong_keywords {
        if t.contains(kw) {
            score += 3;
        }
    }

    // Standalone "live" token check (avoids false positives like "alive", "deliver", "olive")
    let has_standalone_live = t
        .split(|c: char| !c.is_alphanumeric())
        .any(|tok| tok == "live" || tok == "sessions" || tok == "session");
    if has_standalone_live {
        score += 2;
    }

    if a.contains("first take") || a.contains("tiny desk") || a.contains("live session") {
        score += 2;
    }

    // Slightly demote studio official music videos if no explicit live/acoustic marker
    if score == 0 && (t.contains("official music video") || t.contains("official mv") || t.contains("lyric video")) {
        score -= 2;
    }

    score
}

fn is_podcast_text(title: &str, artist: &str) -> bool {
    let combined = format!("{} {}", title.to_ascii_lowercase(), artist.to_ascii_lowercase());
    let hints = [
        "podcast",
        "พอดแคสต์",
        "ep.",
        "ep ",
        "episode",
        "ตอนที่",
        "เล่าเรื่อง",
        "เรื่องเล่า",
        "the ghost",
        "the standard",
        "the secret sauce",
        "mission to the moon",
        "talk",
    ];
    hints.iter().any(|h| combined.contains(h))
}

/// Extracts `(series_base_title, episode_or_part_number)` from titles such as:
/// "ชื่อเรื่อง Part 1", "EP.12 ...", "ตอนที่ 2 ...", "1/3 ...", "#4 ...".
pub(crate) fn parse_episode_number(title: &str) -> Option<(String, i32)> {
    let lower = title.to_ascii_lowercase();

    // 1. Check Thai markers first (char-safe)
    for marker in ["ตอนที่", "พาร์ทที่", "พาร์ท", "ตอน"] {
        if let Some(pos) = title.find(marker) {
            let after = &title[pos + marker.len()..];
            if let Some((num, consumed)) = parse_leading_number(after) {
                let before = title[..pos].trim();
                let tail = after[consumed..].trim();
                let base = if !before.is_empty() {
                    before.to_string()
                } else {
                    tail.to_string()
                };
                return Some((clean_episode_base(&base), num));
            }
        }
    }

    // 2. Check English markers: part / pt / ep / episode / #
    let bytes = lower.as_bytes();
    let markers = ["episode", "part", "ep", "pt", "#"];
    for marker in markers {
        let mut search_from = 0;
        while let Some(rel) = lower[search_from..].find(marker) {
            let pos = search_from + rel;
            search_from = pos + marker.len();

            // Ensure marker starts at a word boundary (unless '#')
            if marker != "#" && pos > 0 {
                let prev = bytes[pos - 1];
                if prev.is_ascii_alphanumeric() {
                    continue;
                }
            }

            let after = &title[pos + marker.len()..];
            if let Some((num, consumed)) = parse_leading_number(after) {
                let before = title[..pos].trim();
                let tail = after[consumed..].trim();
                let base = if before.chars().count() >= 3 {
                    before.to_string()
                } else if !tail.is_empty() {
                    tail.to_string()
                } else {
                    before.to_string()
                };
                return Some((clean_episode_base(&base), num));
            }
        }
    }

    // 3. Check fractional part notation like "(1/3)" or "1/2"
    for (idx, tok) in title.split_whitespace().enumerate() {
        let stripped = tok.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | '.'));
        if let Some((a, b)) = stripped.split_once('/')
            && let (Ok(n), Ok(total)) = (a.parse::<i32>(), b.parse::<i32>())
                && n >= 1 && total >= 2 && n <= total && total <= 30 {
                    let base: String = title
                        .split_whitespace()
                        .enumerate()
                        .filter(|(i, _)| *i != idx)
                        .map(|(_, w)| w)
                        .collect::<Vec<_>>()
                        .join(" ");
                    return Some((clean_episode_base(&base), n));
                }
    }

    None
}

fn parse_leading_number(s: &str) -> Option<(i32, usize)> {
    let mut offset = 0;
    for (idx, ch) in s.char_indices() {
        if ch.is_whitespace() || matches!(ch, '.' | ':' | '-' | '_' | '#') {
            offset = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    let rest = &s[offset..];
    let digit_end = rest
        .char_indices()
        .take_while(|(_, ch)| ch.is_ascii_digit())
        .map(|(i, ch)| i + ch.len_utf8())
        .last()?;
    let num = rest[..digit_end].parse::<i32>().ok()?;
    if num <= 0 || num > 9999 {
        return None;
    }
    Some((num, offset + digit_end))
}

fn clean_episode_base(raw: &str) -> String {
    raw.trim_matches(|c: char| matches!(c, '-' | '|' | ':' | '(' | ')' | '[' | ']' | '•' | ' '))
        .trim()
        .to_string()
}

fn normalize_compare_text(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn token_overlap_ratio(a: &str, b: &str) -> f32 {
    let set_a: HashSet<&str> = a.split_whitespace().filter(|w| w.chars().count() >= 2).collect();
    let set_b: HashSet<&str> = b.split_whitespace().filter(|w| w.chars().count() >= 2).collect();
    if set_a.is_empty() || set_b.is_empty() {
        return 0.0;
    }
    let inter = set_a.intersection(&set_b).count();
    let denom = set_a.len().min(set_b.len());
    (inter as f32) / (denom as f32)
}

fn extract_text(val: Option<&Value>) -> Option<String> {
    let v = val?;
    if let Some(simple) = v.get("simpleText").and_then(Value::as_str) {
        return Some(simple.trim().to_string());
    }
    if let Some(runs) = v.get("runs").and_then(Value::as_array) {
        let joined: String = runs
            .iter()
            .filter_map(|r| r.get("text").and_then(Value::as_str))
            .collect();
        let trimmed = joined.trim().to_string();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    None
}

pub(crate) fn parse_duration_str(s: &str) -> Option<i64> {
    let trimmed = s.trim();
    let parts: Vec<&str> = trimmed.split(':').collect();
    match parts.len() {
        2 => {
            let m = parts[0].trim().parse::<i64>().ok()?;
            let sec = parts[1].trim().parse::<i64>().ok()?;
            return Some(m * 60 + sec);
        }
        3 => {
            let h = parts[0].trim().parse::<i64>().ok()?;
            let m = parts[1].trim().parse::<i64>().ok()?;
            let sec = parts[2].trim().parse::<i64>().ok()?;
            return Some(h * 3600 + m * 60 + sec);
        }
        _ => {}
    }

    // Podcast episode durations on YTM often look like "42 min", "1 hr 15 min", "1h 20m"
    let lower = trimmed.to_ascii_lowercase();
    let tokens: Vec<&str> = lower.split_whitespace().collect();
    let mut total_secs: i64 = 0;
    let mut matched = false;
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        if let Ok(val) = tok.parse::<i64>()
            && let Some(unit) = tokens.get(i + 1) {
                let u = unit.trim_matches(|c: char| c.is_ascii_punctuation() && c != '.');
                if u.starts_with("hr")
                    || u.starts_with("hour")
                    || u == "ชม."
                    || u == "ชม"
                    || u.starts_with("ชั่วโมง")
                {
                    total_secs += val * 3600;
                    matched = true;
                    i += 2;
                    continue;
                } else if u.starts_with("min") || u == "นาที" {
                    total_secs += val * 60;
                    matched = true;
                    i += 2;
                    continue;
                } else if u.starts_with("sec") || u == "วินาที" {
                    total_secs += val;
                    matched = true;
                    i += 2;
                    continue;
                }
            }
        i += 1;
    }

    if matched && total_secs > 0 {
        Some(total_secs)
    } else {
        None
    }
}

pub(crate) fn extract_home_continuation(val: &Value) -> Option<String> {
    let cont_arrays = [
        val.pointer("/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/continuations"),
        val.pointer("/continuationContents/sectionListContinuation/continuations"),
    ];
    for arr_opt in cont_arrays {
        if let Some(arr) = arr_opt.and_then(Value::as_array) {
            for item in arr {
                if let Some(tok) = item
                    .pointer("/nextContinuationData/continuation")
                    .and_then(Value::as_str)
                    && !tok.is_empty()
                {
                    return Some(tok.to_string());
                }
            }
        }
    }
    None
}

pub(crate) fn collect_home_shelves(
    val: &Value,
    out: &mut Vec<HomeShelf>,
    seen_titles: &mut HashSet<String>,
    limit: usize,
) {
    if out.len() >= limit {
        return;
    }
    match val {
        Value::Object(map) => {
            if let Some(shelf) = map.get("musicCarouselShelfRenderer") {
                let header = shelf
                    .pointer("/header/musicCarouselShelfBasicHeaderRenderer")
                    .or_else(|| shelf.pointer("/header/musicImmersiveHeaderRenderer"));
                let title = header
                    .and_then(|h| extract_text(h.get("title")))
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let strapline = header
                    .and_then(|h| extract_text(h.get("strapline")))
                    .unwrap_or_default()
                    .trim()
                    .to_string();

                let title_key = title.to_ascii_lowercase();
                if !title.is_empty()
                    && !seen_titles.contains(&title_key)
                    && let Some(contents) = shelf.get("contents").and_then(Value::as_array)
                {
                    let mut items = Vec::new();
                    let mut seen_ids = HashSet::new();
                    for entry in contents {
                        if items.len() >= 14 {
                            break;
                        }
                        if let Some(card_val) = entry.get("musicTwoRowItemRenderer")
                            && let Some(card) = parse_home_playlist_card(card_val)
                            && seen_ids.insert(card.id.clone())
                        {
                            items.push(card);
                        }
                    }
                    if !items.is_empty() {
                        seen_titles.insert(title_key);
                        out.push(HomeShelf {
                            title,
                            strapline,
                            items,
                        });
                        if out.len() >= limit {
                            return;
                        }
                    }
                }
            }
            for child in map.values() {
                collect_home_shelves(child, out, seen_titles, limit);
                if out.len() >= limit {
                    return;
                }
            }
        }
        Value::Array(arr) => {
            for child in arr {
                collect_home_shelves(child, out, seen_titles, limit);
                if out.len() >= limit {
                    return;
                }
            }
        }
        _ => {}
    }
}

fn parse_home_playlist_card(item: &Value) -> Option<HomePlaylistCard> {
    let title = extract_text(item.get("title"))?.trim().to_string();
    if title.is_empty() {
        return None;
    }
    let subtitle = extract_text(item.get("subtitle"))
        .unwrap_or_default()
        .trim()
        .to_string();
    let thumbnail = item
        .pointer("/thumbnailRenderer/musicThumbnailRenderer/thumbnail/thumbnails")
        .and_then(Value::as_array)
        .and_then(|arr| arr.last())
        .and_then(|t| t.get("url"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    let browse_id = item
        .pointer("/navigationEndpoint/browseEndpoint/browseId")
        .and_then(Value::as_str)
        .unwrap_or_default();

    let overlay_playlist_id = item
        .pointer("/thumbnailOverlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchPlaylistEndpoint/playlistId")
        .or_else(|| {
            item.pointer("/thumbnailOverlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint/playlistId")
        })
        .and_then(Value::as_str)
        .unwrap_or_default();

    let (id, is_album) = if browse_id.starts_with("MPREb_") {
        (browse_id.to_string(), true)
    } else if let Some(stripped) = browse_id.strip_prefix("VL")
        && !stripped.is_empty()
    {
        (stripped.to_string(), false)
    } else if !overlay_playlist_id.is_empty() {
        (overlay_playlist_id.to_string(), false)
    } else {
        return None;
    };

    Some(HomePlaylistCard {
        id,
        title,
        subtitle,
        thumbnail,
        is_album,
    })
}

fn find_lyrics_browse_id(val: &Value) -> Option<String> {
    match val {
        Value::Object(map) => {
            if let Some(bid) = map.get("browseId").and_then(Value::as_str)
                && bid.starts_with("MPLYt_")
            {
                return Some(bid.to_string());
            }
            for child in map.values() {
                if let Some(found) = find_lyrics_browse_id(child) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => {
            for child in arr {
                if let Some(found) = find_lyrics_browse_id(child) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn find_lyrics_description(val: &Value) -> Option<String> {
    match val {
        Value::Object(map) => {
            if let Some(shelf) = map.get("musicDescriptionShelfRenderer")
                && let Some(desc) = extract_text(shelf.get("description"))
            {
                let trimmed = desc.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
            for child in map.values() {
                if let Some(found) = find_lyrics_description(child) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => {
            for child in arr {
                if let Some(found) = find_lyrics_description(child) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn innertube_visitor_data_extraction() {
        let raw = r#")]}'[["CgtvM1p5UXhKTFpXWSiS_7u6BjIKCgJUSBIECgAgAA%3D%3D",123]]"#;
        assert_eq!(
            extract_visitor_data(raw).as_deref(),
            Some("CgtvM1p5UXhKTFpXWSiS_7u6BjIKCgJUSBIECgAgAA%3D%3D")
        );
        assert_eq!(extract_visitor_data("no visitor data here"), None);
    }

    #[test]
    fn innertube_bitrate_selection_low_vs_normal() {
        let player_json = json!({
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "mimeType": "video/mp4; codecs=\"avc1.640028\"",
                        "url": "https://cdn.example/video",
                        "bitrate": 1_500_000
                    },
                    {
                        "mimeType": "audio/webm; codecs=\"opus\"",
                        "url": "https://cdn.example/opus_55k",
                        "averageBitrate": 55_000,
                        "contentLength": "1234567"
                    },
                    {
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "url": "https://cdn.example/m4a_128k",
                        "averageBitrate": 128_000,
                        "contentLength": "3456789"
                    },
                    {
                        "mimeType": "audio/webm; codecs=\"opus\"",
                        "url": "https://cdn.example/opus_129k",
                        "averageBitrate": 129_000,
                        "contentLength": "3500000"
                    }
                ]
            }
        });

        let low = extract_best_audio_stream(&player_json, BitrateQuality::Low, VISIONOS_UA)
            .expect("low stream");
        assert_eq!(low.url, "https://cdn.example/opus_55k");
        assert_eq!(low.codec, "opus");
        assert_eq!(low.content_length, Some(1_234_567));
        assert_eq!(low.user_agent.as_deref(), Some(VISIONOS_UA));

        let normal = extract_best_audio_stream(&player_json, BitrateQuality::Normal, VISIONOS_UA)
            .expect("normal stream");
        // Opus gets 2000 bps bonus, so 129k opus (dist 1000) beats 128k m4a (dist 0 + 2000)
        assert_eq!(normal.url, "https://cdn.example/opus_129k");
        assert_eq!(normal.codec, "opus");
        assert_eq!(normal.content_length, Some(3_500_000));
    }

    #[test]
    fn innertube_duration_and_episode_and_song_parsers() {
        assert_eq!(parse_duration_str("3:45"), Some(225));
        assert_eq!(parse_duration_str("1:02:03"), Some(3723));
        assert_eq!(parse_duration_str("42 min"), Some(2520));
        assert_eq!(parse_duration_str("1 hr 15 min"), Some(4500));
        assert_eq!(parse_duration_str("1 ชม. 30 นาที"), Some(5400));

        assert!(live_acoustic_score("Kenshi Yonezu - Lemon (THE FIRST TAKE)", "THE FIRST TAKE") > 0);
        assert!(live_acoustic_score("Song Title (Official Music Video)", "Artist") < 0);

        assert_eq!(
            parse_episode_number("The Ghost Radio ตอนที่ 2 คืนหลอน"),
            Some(("The Ghost Radio".to_string(), 2))
        );
        assert_eq!(
            parse_episode_number("Mystery Story Part 3"),
            Some(("Mystery Story".to_string(), 3))
        );
        assert_eq!(
            parse_episode_number("Podcast Series (1/4)"),
            Some(("Podcast Series".to_string(), 1))
        );

        let renderer = json!({
            "playlistItemData": { "videoId": "abc123XYZ99" },
            "flexColumns": [
                {
                    "musicResponsiveListItemFlexColumnRenderer": {
                        "text": { "runs": [{ "text": "ทดสอบเพลงไทย" }] }
                    }
                },
                {
                    "musicResponsiveListItemFlexColumnRenderer": {
                        "text": {
                            "runs": [
                                {
                                    "text": "Bodyslam",
                                    "navigationEndpoint": {
                                        "browseEndpoint": { "browseId": "UC1234567890" }
                                    }
                                },
                                { "text": " • 10M plays • 4:12" }
                            ]
                        }
                    }
                }
            ],
            "thumbnail": {
                "musicThumbnailRenderer": {
                    "thumbnail": {
                        "thumbnails": [{ "url": "https://lh3.googleusercontent.com/cover" }]
                    }
                }
            }
        });
        let track = parse_ytm_song_renderer(&renderer).expect("song renderer should parse");
        assert_eq!(track.id, "abc123XYZ99");
        assert_eq!(track.title, "ทดสอบเพลงไทย");
        assert_eq!(track.artist, "Bodyslam");
        assert_eq!(track.artist_id.as_deref(), Some("UC1234567890"));
        assert_eq!(track.duration_secs, 252);
        assert_eq!(track.plays.as_deref(), Some("10M plays"));
    }

    #[test]
    fn innertube_parses_home_carousel_shelves_and_continuation() {
        let sample = json!({
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [{
                                        "musicCarouselShelfRenderer": {
                                            "header": {
                                                "musicCarouselShelfBasicHeaderRenderer": {
                                                    "strapline": { "runs": [{ "text": "THE HITS OF 2026" }] },
                                                    "title": { "runs": [{ "text": "This year in music" }] }
                                                }
                                            },
                                            "contents": [
                                                {
                                                    "musicTwoRowItemRenderer": {
                                                        "title": { "runs": [{ "text": "K-Pop Hits 2026" }] },
                                                        "subtitle": { "runs": [{ "text": "IVE, RESCENE, KiiiKiii" }] },
                                                        "navigationEndpoint": {
                                                            "browseEndpoint": { "browseId": "VLRDCLAK5uy_kpop2026" }
                                                        },
                                                        "thumbnailRenderer": {
                                                            "musicThumbnailRenderer": {
                                                                "thumbnail": { "thumbnails": [{ "url": "https://lh3.googleusercontent.com/kpop" }] }
                                                            }
                                                        }
                                                    }
                                                },
                                                {
                                                    "musicTwoRowItemRenderer": {
                                                        "title": { "runs": [{ "text": "New Album" }] },
                                                        "subtitle": { "runs": [{ "text": "Album • Artist" }] },
                                                        "navigationEndpoint": {
                                                            "browseEndpoint": { "browseId": "MPREb_album123" }
                                                        },
                                                        "thumbnailRenderer": {
                                                            "musicThumbnailRenderer": {
                                                                "thumbnail": { "thumbnails": [{ "url": "https://lh3.googleusercontent.com/alb" }] }
                                                            }
                                                        }
                                                    }
                                                }
                                            ]
                                        }
                                    }],
                                    "continuations": [{
                                        "nextContinuationData": { "continuation": "NEXT_TOKEN_ABC" }
                                    }]
                                }
                            }
                        }
                    }]
                }
            }
        });

        assert_eq!(
            extract_home_continuation(&sample).as_deref(),
            Some("NEXT_TOKEN_ABC")
        );
        let mut shelves = Vec::new();
        let mut seen = HashSet::new();
        collect_home_shelves(&sample, &mut shelves, &mut seen, 6);
        assert_eq!(shelves.len(), 1);
        assert_eq!(shelves[0].strapline, "THE HITS OF 2026");
        assert_eq!(shelves[0].title, "This year in music");
        assert_eq!(shelves[0].items.len(), 2);
        assert_eq!(shelves[0].items[0].id, "RDCLAK5uy_kpop2026");
        assert!(!shelves[0].items[0].is_album);
        assert_eq!(shelves[0].items[1].id, "MPREb_album123");
        assert!(shelves[0].items[1].is_album);
    }
}

