pub mod cache;
pub mod importer;
pub mod innertube;
pub mod lyrics;
pub mod piped;
pub mod queue;
pub mod spotify;
pub mod storage;
pub mod updater;

use crate::core::innertube::InnerTubeClient;
use crate::core::piped::PipedClient;
use serde::{Deserialize, Serialize};
use std::future::Future;
use thiserror::Error;

/// Platform-agnostic error type for core music operations.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("No API instances configured")]
    NoInstances,
    #[error("All API providers failed: {0}")]
    AllInstancesFailed(String),
    #[error("No compatible audio stream found")]
    NoAudioStream,
    #[error("Invalid input: {0}")]
    InvalidInput(String),
    #[error("Storage error: {0}")]
    Storage(String),
    #[error("Network error: {0}")]
    Network(String),
}

/// User-selectable audio bitrate preset for low-bandwidth or normal listening.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BitrateQuality {
    /// ~48-64 kbps for unstable connections or minimal bandwidth usage.
    Low,
    /// ~128 kbps for balanced quality and low bandwidth.
    #[default]
    Normal,
}

impl BitrateQuality {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Normal => "normal",
        }
    }

    pub fn display_label(&self) -> &'static str {
        match self {
            Self::Low => "Low (~64k)",
            Self::Normal => "Normal (~128k)",
        }
    }
}

/// User-selectable search / browse category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchMode {
    #[default]
    Songs,
    Live,
    Podcast,
}

impl SearchMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Songs => "songs",
            Self::Live => "live",
            Self::Podcast => "podcast",
        }
    }
}

/// Normalized track metadata shared across Desktop, Android, and iOS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Track {
    pub id: String,
    pub title: String,
    pub artist: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist_id: Option<String>,
    pub thumbnail: String,
    pub duration_secs: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plays: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
}

/// Compact artist card shown in Search Top Result and "Fans might also like".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtistSummary {
    pub id: String,
    pub name: String,
    pub subtitle: String,
    pub thumbnail: String,
}

/// Compact album/single card shown on an Artist page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlbumSummary {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub thumbnail: String,
}

/// Rich search response combining top matching artist(s) with pure songs.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResponse {
    pub top_artist: Option<ArtistSummary>,
    pub artists: Vec<ArtistSummary>,
    pub songs: Vec<Track>,
}

/// Full Artist page modeled after YouTube Music's artist profile.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtistPage {
    pub id: String,
    pub name: String,
    pub subscribers: String,
    pub thumbnail: String,
    pub shuffle_playlist_id: Option<String>,
    pub radio_playlist_id: Option<String>,
    pub top_songs_playlist_id: Option<String>,
    pub top_songs: Vec<Track>,
    pub albums: Vec<AlbumSummary>,
    pub related_artists: Vec<ArtistSummary>,
}

/// Full Album / Single page with tracklist.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlbumPage {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub year: String,
    pub thumbnail: String,
    pub tracks: Vec<Track>,
}

/// Interactive Radio tuner chip (e.g., Popular, Japanese rock, J-pop).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RadioChip {
    pub label: String,
    pub params: String,
}

/// Radio queue response containing tracks plus available tuner chips.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RadioResponse {
    pub tracks: Vec<Track>,
    pub chips: Vec<RadioChip>,
}

/// Curated playlist or album card parsed from YouTube Music's live Home feed (`FEmusic_home`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HomePlaylistCard {
    /// Playlist ID (`RDCLAK...` / `PL...` / `OLAK...`) or Album browse ID (`MPREb_...`).
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub thumbnail: String,
    pub is_album: bool,
}

/// A horizontal YouTube Music Home shelf (e.g. `THE HITS OF 2026` / `This year in music`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HomeShelf {
    pub title: String,
    pub strapline: String,
    pub items: Vec<HomePlaylistCard>,
}

/// Combined real-time YouTube Music Home catalog (curated playlist carousels + trending songs).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HomeCatalog {
    pub shelves: Vec<HomeShelf>,
    pub trending: Vec<Track>,
}

/// Selected audio-only stream metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioStreamInfo {
    pub url: String,
    pub mime_type: String,
    pub codec: String,
    pub bitrate: u64,
    pub quality_label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_length: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visitor_data: Option<String>,
}

/// Full stream resolution response including related tracks for autoplay.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamSelection {
    pub track: Track,
    pub stream: AudioStreamInfo,
    pub related: Vec<Track>,
    pub instance_used: String,
}

/// Imported playlist payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportedPlaylist {
    pub id: String,
    pub name: String,
    pub tracks: Vec<Track>,
}

/// Provider abstraction so InnerTube and Piped share one clean interface.
pub trait MusicProvider: Send + Sync {
    fn search(&self, query: &str) -> impl Future<Output = Result<Vec<Track>, CoreError>> + Send;

    fn get_audio_stream(
        &self,
        video_id: &str,
        quality: BitrateQuality,
    ) -> impl Future<Output = Result<StreamSelection, CoreError>> + Send;

    fn get_playlist(
        &self,
        playlist_id: &str,
    ) -> impl Future<Output = Result<ImportedPlaylist, CoreError>> + Send;
}

/// Composite provider: tries direct YouTube InnerTube first (fast, no third-party
/// server downtime) and automatically falls back to Piped instances if needed.
#[derive(Default)]
pub struct CompositeProvider {
    pub innertube: InnerTubeClient,
    pub piped: PipedClient,
}

impl CompositeProvider {
    /// Rotates InnerTube's `visitorData` (CAS/single-flight against `failed_visitor_data`)
    /// and resolves a fresh audio stream after a CDN HTTP 403/410 failure.
    pub async fn refresh_audio_stream_after_403(
        &self,
        video_id: &str,
        quality: BitrateQuality,
        failed_visitor_data: Option<&str>,
    ) -> Result<StreamSelection, CoreError> {
        let _ = self
            .innertube
            .rotate_visitor_data_if_matches(failed_visitor_data)
            .await;
        self.get_audio_stream(video_id, quality).await
    }

    /// Rich search using InnerTube with automatic fallback to Piped song search.
    pub async fn search_rich_with_fallback(
        &self,
        query: &str,
        mode: SearchMode,
    ) -> Result<SearchResponse, CoreError> {
        let primary = match mode {
            SearchMode::Songs => self.innertube.search_rich(query).await,
            SearchMode::Live => self.innertube.search_live(query).await,
            SearchMode::Podcast => self.innertube.search_podcasts(query).await,
        };

        match primary {
            Ok(resp) if !resp.songs.is_empty() || resp.top_artist.is_some() => Ok(resp),
            Ok(empty) => {
                if mode == SearchMode::Songs {
                    match self.piped.search(query).await {
                        Ok(songs) if !songs.is_empty() => Ok(SearchResponse {
                            top_artist: None,
                            artists: Vec::new(),
                            songs,
                        }),
                        _ => Ok(empty),
                    }
                } else {
                    Ok(empty)
                }
            }
            Err(it_err) => {
                if mode == SearchMode::Songs {
                    let songs = self.piped.search(query).await.map_err(|piped_err| {
                        CoreError::AllInstancesFailed(format!(
                            "InnerTube: {it_err} | Piped: {piped_err}"
                        ))
                    })?;
                    Ok(SearchResponse {
                        top_artist: None,
                        artists: Vec::new(),
                        songs,
                    })
                } else {
                    Err(it_err)
                }
            }
        }
    }
}

impl MusicProvider for CompositeProvider {
    async fn search(&self, query: &str) -> Result<Vec<Track>, CoreError> {
        match self.innertube.search(query).await {
            Ok(tracks) if !tracks.is_empty() => Ok(tracks),
            Ok(_) => self.piped.search(query).await,
            Err(it_err) => self.piped.search(query).await.map_err(|piped_err| {
                CoreError::AllInstancesFailed(format!("InnerTube: {it_err} | Piped: {piped_err}"))
            }),
        }
    }

    async fn get_audio_stream(
        &self,
        video_id: &str,
        quality: BitrateQuality,
    ) -> Result<StreamSelection, CoreError> {
        match self.innertube.get_audio_stream(video_id, quality).await {
            Ok(selection) => Ok(selection),
            // Don't waste time trying Piped on age-restricted tracks or bad input
            Err(err @ CoreError::InvalidInput(_)) => Err(err),
            Err(it_err) => self
                .piped
                .get_audio_stream(video_id, quality)
                .await
                .map_err(|piped_err| {
                    CoreError::AllInstancesFailed(format!(
                        "InnerTube: {it_err} | Piped: {piped_err}"
                    ))
                }),
        }
    }

    async fn get_playlist(&self, playlist_id: &str) -> Result<ImportedPlaylist, CoreError> {
        let cleaned = extract_playlist_id(playlist_id)
            .ok_or_else(|| CoreError::InvalidInput("Invalid YouTube playlist URL or ID".into()))?;

        match self.innertube.get_playlist(&cleaned).await {
            Ok(pl) if !pl.tracks.is_empty() => Ok(pl),
            Ok(_) => self.piped.get_playlist(&cleaned).await,
            Err(it_err) => self.piped.get_playlist(&cleaned).await.map_err(|piped_err| {
                CoreError::AllInstancesFailed(format!("InnerTube: {it_err} | Piped: {piped_err}"))
            }),
        }
    }
}

/// Extracts a YouTube playlist ID from a full URL or raw ID string.
pub fn extract_playlist_id(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(pos) = trimmed.find("list=") {
        let rest = &trimmed[pos + 5..];
        let id = rest.split('&').next().unwrap_or("").trim();
        if !id.is_empty() {
            return Some(id.to_string());
        }
    }

    if !trimmed.contains('/') && !trimmed.contains('?') && !trimmed.contains(' ') {
        return Some(trimmed.to_string());
    }

    None
}
