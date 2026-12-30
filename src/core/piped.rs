use crate::core::{
    AudioStreamInfo, BitrateQuality, CoreError, ImportedPlaylist, MusicProvider, StreamSelection,
    Track,
};
use reqwest::Client;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::RwLock;

/// Default fallback list of public Piped API instances.
pub const DEFAULT_PIPED_INSTANCES: &[&str] = &[
    "https://pipedapi.kavin.rocks",
    "https://api.piped.private.coffee",
    "https://pipedapi.adminforge.de",
    "https://pipedapi.drgns.space",
    "https://pipedapi-libre.kavin.rocks",
];

const REQUEST_TIMEOUT_SECS: u64 = 2;

pub struct PipedClient {
    http: Client,
    instances: RwLock<Vec<String>>,
    active_index: AtomicUsize,
}

impl Default for PipedClient {
    fn default() -> Self {
        Self::new(
            DEFAULT_PIPED_INSTANCES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        )
    }
}

impl PipedClient {
    pub fn new(instances: Vec<String>) -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
            .user_agent("MioTune/0.1 (Audio-Only Player)")
            .build()
            .unwrap_or_else(|_| Client::new());

        let cleaned = normalize_instances(instances);

        Self {
            http,
            instances: RwLock::new(cleaned),
            active_index: AtomicUsize::new(0),
        }
    }

    pub async fn get_instances(&self) -> Vec<String> {
        self.instances.read().await.clone()
    }

    pub async fn set_instances(&self, instances: Vec<String>) -> Result<Vec<String>, CoreError> {
        let cleaned = normalize_instances(instances);
        if cleaned.is_empty() {
            return Err(CoreError::InvalidInput(
                "At least one valid https:// instance URL is required".to_string(),
            ));
        }

        let mut guard = self.instances.write().await;
        *guard = cleaned.clone();
        self.active_index.store(0, Ordering::Relaxed);
        Ok(cleaned)
    }

    async fn fetch_json<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<(T, String), CoreError> {
        let instances = self.instances.read().await.clone();
        if instances.is_empty() {
            return Err(CoreError::NoInstances);
        }

        let total = instances.len();
        let start = self.active_index.load(Ordering::Relaxed) % total;
        let mut errors = Vec::with_capacity(total);

        for offset in 0..total {
            let idx = (start + offset) % total;
            let base = &instances[idx];
            let url = format!("{base}{path}");

            let response = match self.http.get(&url).query(query).send().await {
                Ok(resp) => resp,
                Err(err) => {
                    errors.push(format!("{base}: {err}"));
                    continue;
                }
            };

            let status = response.status();
            if !status.is_success() {
                errors.push(format!("{base}: HTTP {status}"));
                continue;
            }

            match response.json::<T>().await {
                Ok(parsed) => {
                    self.active_index.store(idx, Ordering::Relaxed);
                    return Ok((parsed, base.clone()));
                }
                Err(err) => {
                    errors.push(format!("{base}: invalid JSON ({err})"));
                }
            }
        }

        Err(CoreError::AllInstancesFailed(errors.join(" | ")))
    }
}

impl MusicProvider for PipedClient {
    async fn search(&self, query: &str) -> Result<Vec<Track>, CoreError> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }

        let (resp, _instance): (PipedSearchResponse, String) = self
            .fetch_json("/search", &[("q", trimmed), ("filter", "music_songs")])
            .await?;

        let tracks = resp
            .items
            .into_iter()
            .filter_map(PipedSearchItem::into_track)
            .collect();

        Ok(tracks)
    }

    async fn get_audio_stream(
        &self,
        video_id: &str,
        quality: BitrateQuality,
    ) -> Result<StreamSelection, CoreError> {
        let trimmed = video_id.trim();
        if trimmed.is_empty() {
            return Err(CoreError::InvalidInput(
                "Video ID cannot be empty".to_string(),
            ));
        }

        let path = format!("/streams/{trimmed}");
        let (resp, instance_used): (PipedStreamsResponse, String) =
            self.fetch_json(&path, &[]).await?;

        let stream = select_best_audio_stream(&resp.audio_streams, quality)
            .ok_or(CoreError::NoAudioStream)?;

        let track = Track {
            id: trimmed.to_string(),
            title: resp.title.unwrap_or_else(|| "Unknown Title".to_string()),
            artist: resp.uploader.unwrap_or_else(|| "Unknown Artist".to_string()),
            artist_id: None,
            thumbnail: resp.thumbnail_url.unwrap_or_default(),
            duration_secs: resp.duration.unwrap_or(0),
            plays: None,
            media_type: None,
        };

        let related = resp
            .related_streams
            .into_iter()
            .filter_map(PipedSearchItem::into_track)
            .take(15)
            .collect();

        Ok(StreamSelection {
            track,
            stream,
            related,
            instance_used,
        })
    }

    async fn get_playlist(&self, playlist_id: &str) -> Result<ImportedPlaylist, CoreError> {
        let path = format!("/playlists/{playlist_id}");
        let (resp, _instance): (PipedPlaylistResponse, String) =
            self.fetch_json(&path, &[]).await?;

        let tracks = resp
            .related_streams
            .into_iter()
            .filter_map(PipedSearchItem::into_track)
            .collect();

        Ok(ImportedPlaylist {
            id: playlist_id.to_string(),
            name: resp.name.unwrap_or_else(|| "Imported Playlist".to_string()),
            tracks,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PipedPlaylistResponse {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    related_streams: Vec<PipedSearchItem>,
}

#[derive(Debug, Deserialize)]
struct PipedSearchResponse {
    #[serde(default)]
    items: Vec<PipedSearchItem>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PipedSearchItem {
    #[serde(default)]
    url: String,
    #[serde(default, rename = "type")]
    item_type: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    thumbnail: String,
    #[serde(default)]
    uploader_name: Option<String>,
    #[serde(default)]
    duration: Option<i64>,
}

impl PipedSearchItem {
    fn into_track(self) -> Option<Track> {
        // Skip channels or playlists in song search results
        if !self.item_type.is_empty() && self.item_type != "stream" {
            return None;
        }

        let id = extract_video_id(&self.url)?;
        if self.title.trim().is_empty() {
            return None;
        }

        Some(Track {
            id,
            title: self.title,
            artist: self
                .uploader_name
                .unwrap_or_else(|| "Unknown Artist".to_string()),
            artist_id: None,
            thumbnail: self.thumbnail,
            duration_secs: self.duration.unwrap_or(0).max(0),
            plays: None,
            media_type: None,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PipedStreamsResponse {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    uploader: Option<String>,
    #[serde(default)]
    thumbnail_url: Option<String>,
    #[serde(default)]
    duration: Option<i64>,
    #[serde(default)]
    audio_streams: Vec<PipedAudioStream>,
    #[serde(default)]
    related_streams: Vec<PipedSearchItem>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PipedAudioStream {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub format: String,
    #[serde(default)]
    pub quality: String,
    #[serde(default)]
    pub mime_type: String,
    #[serde(default)]
    pub codec: String,
    #[serde(default)]
    pub bitrate: u64,
}

pub fn normalize_instances(instances: Vec<String>) -> Vec<String> {
    instances
        .into_iter()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
        .collect()
}

pub fn extract_video_id(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(pos) = trimmed.find("v=") {
        let rest = &trimmed[pos + 2..];
        let id = rest.split('&').next().unwrap_or("").trim();
        if !id.is_empty() {
            return Some(id.to_string());
        }
    }

    if !trimmed.contains('/') && !trimmed.contains('?') {
        return Some(trimmed.to_string());
    }

    None
}

fn is_preferred_audio_format(s: &PipedAudioStream) -> bool {
    let mime = s.mime_type.to_ascii_lowercase();
    let codec = s.codec.to_ascii_lowercase();
    let format = s.format.to_ascii_lowercase();

    mime.contains("opus")
        || codec.contains("opus")
        || format.contains("opus")
        || mime.contains("mp4")
        || codec.contains("mp4a")
        || format.contains("m4a")
}

pub fn select_best_audio_stream(
    streams: &[PipedAudioStream],
    quality: BitrateQuality,
) -> Option<AudioStreamInfo> {
    let valid: Vec<&PipedAudioStream> = streams
        .iter()
        .filter(|s| !s.url.trim().is_empty())
        .collect();

    if valid.is_empty() {
        return None;
    }

    let preferred: Vec<&PipedAudioStream> = valid
        .iter()
        .copied()
        .filter(|s| is_preferred_audio_format(s))
        .collect();

    let candidates = if preferred.is_empty() {
        valid
    } else {
        preferred
    };

    let target_bps: u64 = match quality {
        BitrateQuality::Low => 56_000,
        BitrateQuality::Normal => 128_000,
    };

    let chosen = candidates.into_iter().min_by_key(|s| {
        let bps = if s.bitrate > 0 { s.bitrate } else { 128_000 };
        let dist = bps.abs_diff(target_bps);
        // Slightly prefer opus/webm when bitrates are close
        let codec_bonus: u64 = if s.codec.to_ascii_lowercase().contains("opus")
            || s.mime_type.to_ascii_lowercase().contains("opus")
        {
            0
        } else {
            2_000
        };
        dist.saturating_add(codec_bonus)
    })?;

    let quality_label = if !chosen.quality.trim().is_empty() {
        chosen.quality.clone()
    } else if chosen.bitrate > 0 {
        format!("{} kbps", chosen.bitrate / 1000)
    } else {
        "audio".to_string()
    };

    Some(AudioStreamInfo {
        url: chosen.url.clone(),
        mime_type: chosen.mime_type.clone(),
        codec: chosen.codec.clone(),
        bitrate: chosen.bitrate,
        quality_label,
        user_agent: None,
        content_length: None,
        visitor_data: None,
    })
}
