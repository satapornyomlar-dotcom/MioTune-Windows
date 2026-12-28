use crate::audio::EqConfig;
use crate::core::queue::QueueSnapshot;
use crate::core::{BitrateQuality, CoreError, Track};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_HISTORY_ITEMS: usize = 200;

pub const APP_IDENTIFIER: &str = "com.miotune.app";
pub const DEFAULT_OVERLAY_SHORTCUT: &str = "Alt+M";
pub const MIN_OVERLAY_OPACITY: u8 = 25;
pub const MAX_OVERLAY_OPACITY: u8 = 100;
pub const DEFAULT_OVERLAY_OPACITY: u8 = 92;

fn default_opacity() -> u8 {
    DEFAULT_OVERLAY_OPACITY
}

/// Resolves the shared MioTune data directory (`%APPDATA%\com.miotune.app` on Windows),
/// maintaining 100% file compatibility with legacy MioTune.
pub fn default_data_dir() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA")
        && !appdata.trim().is_empty() {
            return PathBuf::from(appdata).join(APP_IDENTIFIER);
        }
    std::env::temp_dir().join("miotune-data")
}

/// Resolves the shared MioTune rolling cache directory (`%LOCALAPPDATA%\com.miotune.app\tracks`).
pub fn default_cache_dir() -> PathBuf {
    if let Ok(local_appdata) = std::env::var("LOCALAPPDATA")
        && !local_appdata.trim().is_empty() {
            return PathBuf::from(local_appdata)
                .join(APP_IDENTIFIER)
                .join("tracks");
        }
    std::env::temp_dir().join("miotune-cache").join("tracks")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntry {
    pub track: Track,
    pub play_count: u32,
    pub last_played_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedPlaylist {
    pub id: String,
    pub name: String,
    pub tracks: Vec<Track>,
}

pub const CACHE_LIMIT_PRESETS_MB: &[u64] = &[200, 500, 1024];
pub const DEFAULT_CACHE_LIMIT_MB: u64 = 200;

fn default_cache_limit_mb() -> u64 {
    DEFAULT_CACHE_LIMIT_MB
}

pub fn sanitize_cache_limit_mb(mb: u64) -> u64 {
    match mb {
        200 | 500 | 1024 => mb,
        _ if mb >= 768 => 1024,
        _ if mb >= 350 => 500,
        _ => 200,
    }
}

/// Persisted main window geometry so reopening MioTune restores exact size, position & maximize state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<f32>,
    pub width: f32,
    pub height: f32,
    #[serde(default)]
    pub maximized: bool,
}

/// Application settings persisted in `settings.json` (forward-compatible with defaults).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub piped_instances: Option<Vec<String>>,
    #[serde(default)]
    pub eq: EqConfig,
    #[serde(default)]
    pub preferred_bitrate: BitrateQuality,
    #[serde(default = "default_cache_limit_mb")]
    pub cache_limit_mb: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_view: Option<String>,
    #[serde(default)]
    pub show_queue_drawer: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            piped_instances: None,
            eq: EqConfig::default(),
            preferred_bitrate: BitrateQuality::default(),
            cache_limit_mb: DEFAULT_CACHE_LIMIT_MB,
            window: None,
            last_view: None,
            show_queue_drawer: false,
        }
    }
}

fn default_session_volume() -> f32 {
    0.8
}

/// Persisted playback session (`session.json`) so reopening MioTune resumes the exact track,
/// timestamp (paused), volume, playlist/queue order, and recently-played deduplication history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackSession {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<Track>,
    #[serde(default)]
    pub position_secs: f64,
    #[serde(default = "default_session_volume")]
    pub volume: f32,
    #[serde(default)]
    pub queue: QueueSnapshot,
    #[serde(default)]
    pub recent_played_ids: Vec<String>,
}

impl Default for PlaybackSession {
    fn default() -> Self {
        Self {
            track: None,
            position_secs: 0.0,
            volume: default_session_volume(),
            queue: QueueSnapshot::default(),
            recent_played_ids: Vec::new(),
        }
    }
}

/// Overlay configuration persisted in `overlay_config.json` (100% compatible with legacy MioTune).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OverlayConfig {
    pub enabled: bool,
    pub shortcut: String,
    #[serde(default = "default_opacity")]
    pub opacity: u8,
    pub x: Option<i32>,
    pub y: Option<i32>,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            shortcut: DEFAULT_OVERLAY_SHORTCUT.to_string(),
            opacity: DEFAULT_OVERLAY_OPACITY,
            x: None,
            y: None,
        }
    }
}

pub fn load_overlay_config(data_dir: &Path) -> OverlayConfig {
    let path = data_dir.join("overlay_config.json");
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<OverlayConfig>(&s).ok())
        .map(|mut cfg| {
            if cfg.shortcut.trim().is_empty() {
                cfg.shortcut = DEFAULT_OVERLAY_SHORTCUT.to_string();
            }
            cfg.opacity = cfg.opacity.clamp(MIN_OVERLAY_OPACITY, MAX_OVERLAY_OPACITY);
            cfg
        })
        .unwrap_or_default()
}

pub fn save_overlay_config(data_dir: &Path, cfg: &OverlayConfig) -> Result<(), CoreError> {
    let _ = fs::create_dir_all(data_dir);
    let path = data_dir.join("overlay_config.json");
    let json = serde_json::to_string_pretty(cfg).map_err(|e| CoreError::Storage(e.to_string()))?;
    fs::write(path, json).map_err(|e| CoreError::Storage(e.to_string()))
}

/// Validates that a shortcut string has at least one modifier key (Alt/Ctrl/Shift/Super)
/// plus a non-empty main key so users never lock themselves out of typing.
pub fn normalize_and_validate_shortcut(raw: &str) -> Result<String, String> {
    let parts: Vec<&str> = raw
        .split('+')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() < 2 {
        return Err("Shortcut must include a modifier key (Alt, Ctrl, or Shift) + a key".into());
    }
    let mut has_ctrl = false;
    let mut has_alt = false;
    let mut has_shift = false;
    let mut has_super = false;
    let mut main_key: Option<String> = None;

    for part in parts {
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" | "cmdorctrl" | "commandorcontrol" => has_ctrl = true,
            "alt" | "option" => has_alt = true,
            "shift" => has_shift = true,
            "super" | "meta" | "win" | "cmd" | "command" => has_super = true,
            other => {
                if main_key.is_some() {
                    return Err("Shortcut can only contain one main key".into());
                }
                let normalized = match other {
                    " " | "space" | "spacebar" => "Space".to_string(),
                    "tab" => "Tab".to_string(),
                    "insert" => "Insert".to_string(),
                    "delete" => "Delete".to_string(),
                    "home" => "Home".to_string(),
                    "end" => "End".to_string(),
                    "pageup" => "PageUp".to_string(),
                    "pagedown" => "PageDown".to_string(),
                    "arrowup" | "up" => "Up".to_string(),
                    "arrowdown" | "down" => "Down".to_string(),
                    "arrowleft" | "left" => "Left".to_string(),
                    "arrowright" | "right" => "Right".to_string(),
                    "`" | "backquote" => "Backquote".to_string(),
                    "-" | "minus" => "Minus".to_string(),
                    "=" | "equal" => "Equal".to_string(),
                    "[" | "bracketleft" => "BracketLeft".to_string(),
                    "]" | "bracketright" => "BracketRight".to_string(),
                    ";" | "semicolon" => "Semicolon".to_string(),
                    "'" | "quote" => "Quote".to_string(),
                    "," | "comma" => "Comma".to_string(),
                    "." | "period" => "Period".to_string(),
                    "/" | "slash" => "Slash".to_string(),
                    "\\" | "backslash" => "Backslash".to_string(),
                    s if s.len() == 1 && s.chars().all(|c| c.is_ascii_alphanumeric()) => {
                        s.to_ascii_uppercase()
                    }
                    s if s.starts_with("key") && s.len() == 4 => s[3..].to_ascii_uppercase(),
                    s if s.starts_with("digit") && s.len() == 6 => s[5..].to_string(),
                    s if s.starts_with('f')
                        && s[1..]
                            .parse::<u8>()
                            .ok()
                            .is_some_and(|n| (1..=24).contains(&n)) =>
                    {
                        s.to_ascii_uppercase()
                    }
                    _ => return Err(format!("Unsupported key: {part}")),
                };
                main_key = Some(normalized);
            }
        }
    }

    if !(has_ctrl || has_alt || has_shift || has_super) {
        return Err("Shortcut must include Alt, Ctrl, or Shift".into());
    }
    let key = main_key.ok_or_else(|| "Shortcut must include a main key".to_string())?;

    // Guard against colliding with MioTune's built-in Ctrl+Alt media shortcuts
    if has_ctrl
        && has_alt
        && !has_shift
        && !has_super
        && matches!(key.as_str(), "P" | "Left" | "Right" | "Up" | "Down")
    {
        return Err(format!(
            "Ctrl+Alt+{key} is already used by MioTune media hotkeys"
        ));
    }

    let mut out = Vec::new();
    if has_ctrl {
        out.push("Ctrl".to_string());
    }
    if has_alt {
        out.push("Alt".to_string());
    }
    if has_shift {
        out.push("Shift".to_string());
    }
    if has_super {
        out.push("Super".to_string());
    }
    out.push(key);
    Ok(out.join("+"))
}

/// Platform-agnostic local JSON store for listening history (used to power
/// login-free recommendations), liked tracks, playlists, and overlay config.
pub struct LocalStore {
    dir: PathBuf,
    lock: Mutex<()>,
}

impl LocalStore {
    pub fn new(dir: PathBuf) -> Self {
        let _ = fs::create_dir_all(&dir);
        Self {
            dir,
            lock: Mutex::new(()),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn history_path(&self) -> PathBuf {
        self.dir.join("history.json")
    }

    fn playlists_path(&self) -> PathBuf {
        self.dir.join("playlists.json")
    }

    fn liked_path(&self) -> PathBuf {
        self.dir.join("liked.json")
    }

    fn settings_path(&self) -> PathBuf {
        self.dir.join("settings.json")
    }

    fn session_path(&self) -> PathBuf {
        self.dir.join("session.json")
    }

    pub fn load_session(&self) -> Option<PlaybackSession> {
        let Ok(_guard) = self.lock.lock() else {
            return None;
        };
        let mut sess = fs::read_to_string(self.session_path())
            .ok()
            .and_then(|s| serde_json::from_str::<PlaybackSession>(&s).ok())?;
        if !sess.position_secs.is_finite() || sess.position_secs < 0.0 {
            sess.position_secs = 0.0;
        }
        if !sess.volume.is_finite() {
            sess.volume = default_session_volume();
        } else {
            sess.volume = sess.volume.clamp(0.0, 1.0);
        }
        Some(sess)
    }

    pub fn save_session(&self, session: &PlaybackSession) -> Result<(), CoreError> {
        let _guard = self
            .lock
            .lock()
            .map_err(|e| CoreError::Storage(e.to_string()))?;
        self.write_json_unlocked(&self.session_path(), session)
    }

    pub fn load_app_settings(&self) -> AppSettings {
        let Ok(_guard) = self.lock.lock() else {
            return AppSettings::default();
        };
        fs::read_to_string(self.settings_path())
            .ok()
            .and_then(|s| serde_json::from_str::<AppSettings>(&s).ok())
            .unwrap_or_default()
    }

    pub fn save_app_settings(&self, settings: &AppSettings) -> Result<(), CoreError> {
        let _guard = self
            .lock
            .lock()
            .map_err(|e| CoreError::Storage(e.to_string()))?;
        self.write_json_unlocked(&self.settings_path(), settings)
    }

    pub fn load_overlay_config(&self) -> OverlayConfig {
        let Ok(_guard) = self.lock.lock() else {
            return OverlayConfig::default();
        };
        load_overlay_config(&self.dir)
    }

    pub fn save_overlay_config(&self, cfg: &OverlayConfig) -> Result<(), CoreError> {
        let _guard = self
            .lock
            .lock()
            .map_err(|e| CoreError::Storage(e.to_string()))?;
        save_overlay_config(&self.dir, cfg)
    }

    pub fn record_play(&self, mut track: Track) -> Result<(), CoreError> {
        let _guard = self
            .lock
            .lock()
            .map_err(|e| CoreError::Storage(e.to_string()))?;
        let mut entries = self.read_history_unlocked();
        let now = now_ms();

        if let Some(existing) = entries.iter_mut().find(|e| e.track.id == track.id) {
            if track.duration_secs <= 0 && existing.track.duration_secs > 0 {
                track.duration_secs = existing.track.duration_secs;
            }
            if track.artist_id.is_none() && existing.track.artist_id.is_some() {
                track.artist_id = existing.track.artist_id.clone();
            }
            if track.thumbnail.trim().is_empty() && !existing.track.thumbnail.trim().is_empty() {
                track.thumbnail = existing.track.thumbnail.clone();
            }
            existing.play_count = existing.play_count.saturating_add(1);
            existing.last_played_ms = now;
            existing.track = track;
        } else {
            entries.push(HistoryEntry {
                track,
                play_count: 1,
                last_played_ms: now,
            });
        }

        // Keep most recently played entries if over cap
        entries.sort_by_key(|e| std::cmp::Reverse(e.last_played_ms));
        entries.truncate(MAX_HISTORY_ITEMS);

        self.write_json_unlocked(&self.history_path(), &entries)
    }

    /// Backfills a missing (`<= 0`) `duration_secs` across `history.json`, `liked.json`, and
    /// `playlists.json` once the audio engine learns the true stream duration.
    pub fn update_track_duration(&self, track_id: &str, duration_secs: i64) -> Result<(), CoreError> {
        if track_id.trim().is_empty() || duration_secs <= 0 {
            return Ok(());
        }
        let _guard = self
            .lock
            .lock()
            .map_err(|e| CoreError::Storage(e.to_string()))?;

        let mut history = self.read_history_unlocked();
        let mut hist_dirty = false;
        for entry in &mut history {
            if entry.track.id == track_id && entry.track.duration_secs <= 0 {
                entry.track.duration_secs = duration_secs;
                hist_dirty = true;
            }
        }
        if hist_dirty {
            let _ = self.write_json_unlocked(&self.history_path(), &history);
        }

        let mut liked = self.read_liked_unlocked();
        let mut liked_dirty = false;
        for t in &mut liked {
            if t.id == track_id && t.duration_secs <= 0 {
                t.duration_secs = duration_secs;
                liked_dirty = true;
            }
        }
        if liked_dirty {
            let _ = self.write_json_unlocked(&self.liked_path(), &liked);
        }

        let mut playlists = self.read_playlists_unlocked();
        let mut pl_dirty = false;
        for pl in &mut playlists {
            for t in &mut pl.tracks {
                if t.id == track_id && t.duration_secs <= 0 {
                    t.duration_secs = duration_secs;
                    pl_dirty = true;
                }
            }
        }
        if pl_dirty {
            let _ = self.write_json_unlocked(&self.playlists_path(), &playlists);
        }

        Ok(())
    }

    pub fn get_top_tracks(&self, limit: usize) -> Vec<Track> {
        let Ok(_guard) = self.lock.lock() else {
            return Vec::new();
        };
        let mut entries = self.read_history_unlocked();
        entries.sort_by(|a, b| {
            b.play_count
                .cmp(&a.play_count)
                .then_with(|| b.last_played_ms.cmp(&a.last_played_ms))
        });
        entries.into_iter().take(limit).map(|e| e.track).collect()
    }

    pub fn get_recent_tracks(&self, limit: usize) -> Vec<Track> {
        let Ok(_guard) = self.lock.lock() else {
            return Vec::new();
        };
        let mut entries = self.read_history_unlocked();
        entries.sort_by_key(|e| std::cmp::Reverse(e.last_played_ms));
        entries.into_iter().take(limit).map(|e| e.track).collect()
    }

    pub fn list_playlists(&self) -> Vec<SavedPlaylist> {
        let Ok(_guard) = self.lock.lock() else {
            return Vec::new();
        };
        self.read_playlists_unlocked()
    }

    pub fn save_playlist(&self, playlist: SavedPlaylist) -> Result<Vec<SavedPlaylist>, CoreError> {
        let _guard = self
            .lock
            .lock()
            .map_err(|e| CoreError::Storage(e.to_string()))?;
        let mut list = self.read_playlists_unlocked();

        if let Some(existing) = list.iter_mut().find(|p| p.id == playlist.id) {
            *existing = playlist;
        } else {
            list.insert(0, playlist);
        }

        self.write_json_unlocked(&self.playlists_path(), &list)?;
        Ok(list)
    }

    pub fn delete_playlist(&self, playlist_id: &str) -> Result<Vec<SavedPlaylist>, CoreError> {
        let _guard = self
            .lock
            .lock()
            .map_err(|e| CoreError::Storage(e.to_string()))?;
        let mut list = self.read_playlists_unlocked();
        list.retain(|p| p.id != playlist_id);
        self.write_json_unlocked(&self.playlists_path(), &list)?;
        Ok(list)
    }

    pub fn rename_playlist(
        &self,
        playlist_id: &str,
        new_name: &str,
    ) -> Result<Vec<SavedPlaylist>, CoreError> {
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            return Err(CoreError::InvalidInput(
                "Playlist name cannot be empty".into(),
            ));
        }
        let _guard = self
            .lock
            .lock()
            .map_err(|e| CoreError::Storage(e.to_string()))?;
        let mut list = self.read_playlists_unlocked();
        let Some(pl) = list.iter_mut().find(|p| p.id == playlist_id) else {
            return Err(CoreError::InvalidInput("Playlist not found".into()));
        };
        pl.name = trimmed.to_string();
        self.write_json_unlocked(&self.playlists_path(), &list)?;
        Ok(list)
    }

    pub fn create_playlist(
        &self,
        name: &str,
        initial_track: Option<Track>,
    ) -> Result<(SavedPlaylist, Vec<SavedPlaylist>), CoreError> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(CoreError::InvalidInput(
                "Playlist name cannot be empty".into(),
            ));
        }

        let _guard = self
            .lock
            .lock()
            .map_err(|e| CoreError::Storage(e.to_string()))?;
        let mut list = self.read_playlists_unlocked();
        let id = format!("pl_{}", now_ms());
        let tracks = match initial_track {
            Some(t) => vec![t],
            None => Vec::new(),
        };
        let created = SavedPlaylist {
            id,
            name: trimmed.to_string(),
            tracks,
        };
        list.insert(0, created.clone());
        self.write_json_unlocked(&self.playlists_path(), &list)?;
        Ok((created, list))
    }

    pub fn toggle_track_in_playlist(
        &self,
        playlist_id: &str,
        track: Track,
    ) -> Result<(bool, Vec<SavedPlaylist>), CoreError> {
        let _guard = self
            .lock
            .lock()
            .map_err(|e| CoreError::Storage(e.to_string()))?;
        let mut list = self.read_playlists_unlocked();
        let Some(pl) = list.iter_mut().find(|p| p.id == playlist_id) else {
            return Err(CoreError::InvalidInput("Playlist not found".into()));
        };

        let added = if let Some(pos) = pl.tracks.iter().position(|t| t.id == track.id) {
            pl.tracks.remove(pos);
            false
        } else {
            pl.tracks.push(track);
            true
        };

        self.write_json_unlocked(&self.playlists_path(), &list)?;
        Ok((added, list))
    }

    pub fn remove_track_from_playlist(
        &self,
        playlist_id: &str,
        track_id: &str,
    ) -> Result<Vec<SavedPlaylist>, CoreError> {
        let _guard = self
            .lock
            .lock()
            .map_err(|e| CoreError::Storage(e.to_string()))?;
        let mut list = self.read_playlists_unlocked();
        if let Some(pl) = list.iter_mut().find(|p| p.id == playlist_id) {
            pl.tracks.retain(|t| t.id != track_id);
            self.write_json_unlocked(&self.playlists_path(), &list)?;
        }
        Ok(list)
    }

    pub fn list_liked(&self) -> Vec<Track> {
        let Ok(_guard) = self.lock.lock() else {
            return Vec::new();
        };
        self.read_liked_unlocked()
    }

    pub fn toggle_like(&self, track: Track) -> Result<(bool, Vec<Track>), CoreError> {
        let _guard = self
            .lock
            .lock()
            .map_err(|e| CoreError::Storage(e.to_string()))?;
        let mut list = self.read_liked_unlocked();
        let liked = if let Some(pos) = list.iter().position(|t| t.id == track.id) {
            list.remove(pos);
            false
        } else {
            list.insert(0, track);
            true
        };
        self.write_json_unlocked(&self.liked_path(), &list)?;
        Ok((liked, list))
    }

    pub fn find_playlist_by_id_or_name(
        &self,
        id: Option<&str>,
        name: &str,
    ) -> Option<SavedPlaylist> {
        let Ok(_guard) = self.lock.lock() else {
            return None;
        };
        let list = self.read_playlists_unlocked();
        if let Some(target_id) = id.filter(|s| !s.trim().is_empty())
            && let Some(found) = list.iter().find(|p| p.id == target_id) {
                return Some(found.clone());
            }
        let norm_name = name.trim().to_lowercase();
        if !norm_name.is_empty()
            && let Some(found) = list
                .iter()
                .find(|p| p.name.trim().to_lowercase() == norm_name)
            {
                return Some(found.clone());
            }
        None
    }

    /// Merges tracks into an existing playlist (by ID or case-insensitive name) or creates a new one,
    /// deduplicating by track ID while preserving existing track order.
    pub fn merge_playlist_tracks(
        &self,
        playlist_id: &str,
        name: &str,
        new_tracks: &[Track],
    ) -> Result<(SavedPlaylist, Vec<SavedPlaylist>), CoreError> {
        let trimmed_name = name.trim();
        let display_name = if trimmed_name.is_empty() {
            "Imported Playlist"
        } else {
            trimmed_name
        };

        let _guard = self
            .lock
            .lock()
            .map_err(|e| CoreError::Storage(e.to_string()))?;
        let mut list = self.read_playlists_unlocked();

        let by_id = if !playlist_id.trim().is_empty() {
            list.iter().position(|p| p.id == playlist_id)
        } else {
            None
        };
        let existing_idx = by_id.or_else(|| {
            let norm = display_name.to_lowercase();
            list.iter().position(|p| p.name.trim().to_lowercase() == norm)
        });

        let updated = if let Some(idx) = existing_idx {
            let pl = &mut list[idx];
            for track in new_tracks {
                if !pl.tracks.iter().any(|t| t.id == track.id) {
                    pl.tracks.push(track.clone());
                }
            }
            pl.clone()
        } else {
            let resolved_id = if playlist_id.trim().is_empty() {
                format!("pl_{}", now_ms())
            } else {
                playlist_id.trim().to_string()
            };
            let mut deduped = Vec::with_capacity(new_tracks.len());
            for track in new_tracks {
                if !deduped.iter().any(|t: &Track| t.id == track.id) {
                    deduped.push(track.clone());
                }
            }
            let created = SavedPlaylist {
                id: resolved_id,
                name: display_name.to_string(),
                tracks: deduped,
            };
            list.insert(0, created.clone());
            created
        };

        self.write_json_unlocked(&self.playlists_path(), &list)?;
        Ok((updated, list))
    }

    /// Appends tracks into Liked Songs while skipping any track IDs already present.
    pub fn add_liked_bulk(&self, new_tracks: &[Track]) -> Result<(usize, Vec<Track>), CoreError> {
        let _guard = self
            .lock
            .lock()
            .map_err(|e| CoreError::Storage(e.to_string()))?;
        let mut list = self.read_liked_unlocked();
        let mut added = 0usize;

        for track in new_tracks {
            if !list.iter().any(|t| t.id == track.id) {
                list.push(track.clone());
                added += 1;
            }
        }

        if added > 0 {
            self.write_json_unlocked(&self.liked_path(), &list)?;
        }
        Ok((added, list))
    }

    fn read_liked_unlocked(&self) -> Vec<Track> {
        fs::read_to_string(self.liked_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn read_history_unlocked(&self) -> Vec<HistoryEntry> {
        fs::read_to_string(self.history_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn read_playlists_unlocked(&self) -> Vec<SavedPlaylist> {
        fs::read_to_string(self.playlists_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn write_json_unlocked<T: Serialize>(&self, path: &PathBuf, data: &T) -> Result<(), CoreError> {
        let _ = fs::create_dir_all(&self.dir);
        let json =
            serde_json::to_string_pretty(data).map_err(|e| CoreError::Storage(e.to_string()))?;
        fs::write(path, json).map_err(|e| CoreError::Storage(e.to_string()))
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
