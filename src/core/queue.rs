//! Playback queue state supporting Shuffle, Repeat (`Off` / `All` / `One`),
//! Play Next insertion, Up Next inspection, and auto-advance on track end.

use crate::core::Track;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Identifies where the current queue originated (matching legacy MioTune's `queueSource`),
/// so fixed collections (Playlist / Liked / Album) stay faithful while Songs / Live / Podcast /
/// Artist seamlessly auto-populate YouTube Music Radio / Up Next queues.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueueSource {
    #[default]
    Songs,
    Live,
    Podcast,
    Playlist,
    Liked,
    Album,
    Artist,
}

impl QueueSource {
    /// Returns `true` for fixed-list collections that should NOT inject YouTube Music radio tracks.
    pub fn is_fixed_list(self) -> bool {
        matches!(self, Self::Playlist | Self::Liked | Self::Album)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RepeatMode {
    #[default]
    Off,
    All,
    One,
}

impl RepeatMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::All => "all",
            Self::One => "one",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::Off => "Repeat: Off",
            Self::All => "Repeat: All",
            Self::One => "Repeat: One",
        }
    }

    pub fn cycle(self) -> Self {
        match self {
            Self::Off => Self::All,
            Self::All => Self::One,
            Self::One => Self::Off,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrevAction {
    /// Current track has played > 3 seconds; seek back to 0:00 instead of jumping backwards.
    RestartCurrent,
    /// Switch playback to the previous track in the queue.
    PlayTrack(Track),
    /// Nothing to go back to.
    None,
}

/// Serializable queue snapshot persisted in `session.json` so reopening MioTune
/// restores the exact active playlist/queue, shuffle order, repeat mode, and cursor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueSnapshot {
    #[serde(default)]
    pub tracks: Vec<Track>,
    #[serde(default)]
    pub order: Vec<usize>,
    #[serde(default)]
    pub cursor: Option<usize>,
    #[serde(default)]
    pub shuffle: bool,
    #[serde(default)]
    pub repeat: RepeatMode,
    #[serde(default)]
    pub source: QueueSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_playlist_id: Option<String>,
}

#[derive(Debug, Default, Clone)]
pub struct QueueState {
    tracks: Vec<Track>,
    /// Index inside `order` (which is `0..tracks.len()` normally, or a shuffled permutation when `shuffle == true`).
    order: Vec<usize>,
    cursor: Option<usize>,
    shuffle: bool,
    repeat: RepeatMode,
    source: QueueSource,
    active_playlist_id: Option<String>,
    rng_state: u64,
}

impl QueueState {
    pub fn new() -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15);
        Self::with_seed(seed)
    }

    pub fn with_seed(seed: u64) -> Self {
        Self {
            tracks: Vec::new(),
            order: Vec::new(),
            cursor: None,
            shuffle: false,
            repeat: RepeatMode::Off,
            source: QueueSource::Songs,
            active_playlist_id: None,
            rng_state: if seed == 0 {
                0x9E37_79B9_7F4A_7C15
            } else {
                seed
            },
        }
    }

    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    pub fn shuffle_enabled(&self) -> bool {
        self.shuffle
    }

    pub fn repeat_mode(&self) -> RepeatMode {
        self.repeat
    }

    pub fn source(&self) -> QueueSource {
        self.source
    }

    pub fn set_source(&mut self, source: QueueSource) {
        self.source = source;
    }

    /// Number of tracks queued strictly after the currently playing item.
    pub fn remaining_upcoming(&self) -> usize {
        let Some(cur) = self.cursor else {
            return self.order.len();
        };
        self.order.len().saturating_sub(cur + 1)
    }

    /// Legacy MioTune `smartShuffleTracks`: shuffles the first 15 tracks separately from the tail
    /// so top/most-relevant radio picks remain near the front of Up Next.
    pub fn smart_shuffle_tracks(&mut self, mut tracks: Vec<Track>) -> Vec<Track> {
        let split = tracks.len().min(15);
        let (head, tail) = tracks.split_at_mut(split);
        for slice in [head, tail] {
            for i in (1..slice.len()).rev() {
                let j = (self.next_rand() as usize) % (i + 1);
                slice.swap(i, j);
            }
        }
        tracks
    }

    /// Appends tracks filtered against `exclude_ids` and already-queued IDs, optionally applying
    /// smart-shuffle when Shuffle is active and capping total upcoming tracks (e.g. Podcast max 8).
    /// Returns the number of newly added tracks.
    pub fn append_filtered(
        &mut self,
        more: Vec<Track>,
        exclude_ids: &HashSet<String>,
        shuffle_if_enabled: bool,
        max_upcoming: Option<usize>,
    ) -> usize {
        let existing: HashSet<String> = self.tracks.iter().map(|t| t.id.clone()).collect();
        let mut additions: Vec<Track> = Vec::new();
        let mut seen_new: HashSet<String> = HashSet::new();
        for track in more {
            if !exclude_ids.contains(&track.id)
                && !existing.contains(&track.id)
                && seen_new.insert(track.id.clone())
            {
                additions.push(track);
            }
        }
        if shuffle_if_enabled && self.shuffle && additions.len() > 1 {
            additions = self.smart_shuffle_tracks(additions);
        }
        if let Some(cap) = max_upcoming {
            let room = cap.saturating_sub(self.remaining_upcoming());
            additions.truncate(room);
        }
        let added = additions.len();
        for track in additions {
            let idx = self.tracks.len();
            self.tracks.push(track);
            self.order.push(idx);
        }
        if self.cursor.is_none() && !self.order.is_empty() {
            self.cursor = Some(0);
        }
        added
    }

    pub fn active_playlist_id(&self) -> Option<&str> {
        self.active_playlist_id.as_deref()
    }

    pub fn set_active_playlist_id(&mut self, id: Option<String>) {
        self.active_playlist_id = id;
    }

    pub fn current_track(&self) -> Option<&Track> {
        let pos = self.cursor?;
        let idx = *self.order.get(pos)?;
        self.tracks.get(idx)
    }

    pub fn current_order_pos(&self) -> Option<usize> {
        self.cursor
    }

    /// Replaces the active queue with `tracks` and starts at `start_index`.
    pub fn set_queue(
        &mut self,
        tracks: Vec<Track>,
        start_index: usize,
        active_playlist_id: Option<String>,
    ) -> Option<Track> {
        self.tracks = tracks;
        self.active_playlist_id = active_playlist_id;
        if self.tracks.is_empty() {
            self.order.clear();
            self.cursor = None;
            return None;
        }
        let clamped_start = start_index.min(self.tracks.len() - 1);
        self.rebuild_order(Some(clamped_start));
        self.current_track().cloned()
    }

    /// Plays a single track (replaces queue with `[track]`).
    pub fn play_single(&mut self, track: Track) -> Track {
        self.set_queue(vec![track.clone()], 0, None);
        track
    }

    /// Inserts `track` right after the currently playing item so it plays next.
    pub fn play_next(&mut self, track: Track) {
        if self.tracks.is_empty() {
            self.set_queue(vec![track], 0, None);
            return;
        }
        let new_idx = self.tracks.len();
        self.tracks.push(track);
        let insert_pos = self.cursor.map_or(0, |c| (c + 1).min(self.order.len()));
        self.order.insert(insert_pos, new_idx);
    }

    /// Appends `track` to the end of the queue.
    pub fn enqueue(&mut self, track: Track) {
        if self.tracks.is_empty() {
            self.set_queue(vec![track], 0, None);
            return;
        }
        let new_idx = self.tracks.len();
        self.tracks.push(track);
        self.order.push(new_idx);
    }

    /// Appends multiple tracks to the end of the queue (deduplicating against already queued IDs).
    pub fn append_unique(&mut self, more: Vec<Track>) {
        for track in more {
            if !self.tracks.iter().any(|t| t.id == track.id) {
                let idx = self.tracks.len();
                self.tracks.push(track);
                self.order.push(idx);
            }
        }
        if self.cursor.is_none() && !self.order.is_empty() {
            self.cursor = Some(0);
        }
    }

    pub fn toggle_shuffle(&mut self) -> bool {
        self.shuffle = !self.shuffle;
        let current_track_idx = self.cursor.and_then(|c| self.order.get(c).copied());
        self.rebuild_order(current_track_idx);
        self.shuffle
    }

    pub fn set_shuffle(&mut self, enabled: bool) {
        if self.shuffle != enabled {
            self.toggle_shuffle();
        }
    }

    pub fn cycle_repeat(&mut self) -> RepeatMode {
        self.repeat = self.repeat.cycle();
        self.repeat
    }

    /// Advances to the next track. When `auto_advance` is true (track naturally ended),
    /// `RepeatMode::One` repeats the current track; when user manually clicks Next, it advances.
    pub fn next_track(&mut self, auto_advance: bool) -> Option<Track> {
        if self.order.is_empty() {
            return None;
        }
        let cur = match self.cursor {
            Some(c) => c,
            None => {
                self.cursor = Some(0);
                return self.current_track().cloned();
            }
        };

        if auto_advance && self.repeat == RepeatMode::One {
            return self.current_track().cloned();
        }

        if cur + 1 < self.order.len() {
            self.cursor = Some(cur + 1);
            return self.current_track().cloned();
        }

        match self.repeat {
            RepeatMode::All | RepeatMode::One => {
                if self.shuffle && self.order.len() > 1 {
                    self.rebuild_order(None);
                }
                self.cursor = Some(0);
                self.current_track().cloned()
            }
            RepeatMode::Off => None,
        }
    }

    /// Moves to the previous track, or signals [`PrevAction::RestartCurrent`] when past 3 seconds.
    pub fn prev_track(&mut self, current_pos_secs: f64) -> PrevAction {
        if self.order.is_empty() {
            return PrevAction::None;
        }
        if current_pos_secs > 3.0 {
            return PrevAction::RestartCurrent;
        }
        let cur = self.cursor.unwrap_or(0);
        if cur > 0 {
            self.cursor = Some(cur - 1);
            return self
                .current_track()
                .cloned()
                .map_or(PrevAction::None, PrevAction::PlayTrack);
        }
        if self.repeat == RepeatMode::All {
            self.cursor = Some(self.order.len() - 1);
            return self
                .current_track()
                .cloned()
                .map_or(PrevAction::None, PrevAction::PlayTrack);
        }
        PrevAction::RestartCurrent
    }

    /// Jumps directly to an index in the playback `order` (used when clicking an item in Up Next).
    pub fn jump_to_order_pos(&mut self, order_pos: usize) -> Option<Track> {
        if order_pos >= self.order.len() {
            return None;
        }
        self.cursor = Some(order_pos);
        self.current_track().cloned()
    }

    /// Removes an item at `order_pos` from the Up Next queue (never removes the currently playing slot).
    pub fn remove_order_pos(&mut self, order_pos: usize) -> bool {
        if order_pos >= self.order.len() || self.cursor == Some(order_pos) {
            return false;
        }
        self.order.remove(order_pos);
        if let Some(cur) = self.cursor
            && order_pos < cur
        {
            self.cursor = Some(cur - 1);
        }
        true
    }

    /// Clears everything except the currently playing track (or clears completely if nothing playing).
    pub fn clear_upcoming(&mut self) {
        if let Some(cur_track) = self.current_track().cloned() {
            self.tracks = vec![cur_track];
            self.order = vec![0];
            self.cursor = Some(0);
        } else {
            self.tracks.clear();
            self.order.clear();
            self.cursor = None;
        }
    }

    /// Replaces all upcoming tracks while keeping the currently playing track uninterrupted
    /// (used by the interactive Radio Tuner when switching tuner chips mid-song).
    pub fn replace_upcoming(&mut self, upcoming: Vec<Track>) {
        self.clear_upcoming();
        self.append_unique(upcoming);
    }

    /// Returns the ordered queue `(order_pos, Track)` for rendering the Up Next drawer.
    pub fn ordered_items(&self) -> Vec<(usize, Track)> {
        self.order
            .iter()
            .enumerate()
            .filter_map(|(pos, &idx)| self.tracks.get(idx).cloned().map(|t| (pos, t)))
            .collect()
    }

    /// Exports a bounded snapshot of the current queue (up to `max_tracks` around cursor)
    /// for persistence across app restarts.
    pub fn snapshot_capped(&self, max_tracks: usize) -> QueueSnapshot {
        let cap = max_tracks.max(1);
        if self.order.len() <= cap && self.tracks.len() <= cap {
            return QueueSnapshot {
                tracks: self.tracks.clone(),
                order: self.order.clone(),
                cursor: self.cursor,
                shuffle: self.shuffle,
                repeat: self.repeat,
                source: self.source,
                active_playlist_id: self.active_playlist_id.clone(),
            };
        }
        // Keep a window centered around the current cursor in playback order
        let cur = self.cursor.unwrap_or(0).min(self.order.len().saturating_sub(1));
        let start = cur.saturating_sub(15);
        let end = (start + cap).min(self.order.len());
        let mut tracks = Vec::with_capacity(end - start);
        let mut order = Vec::with_capacity(end - start);
        for &orig_idx in &self.order[start..end] {
            if let Some(t) = self.tracks.get(orig_idx) {
                order.push(tracks.len());
                tracks.push(t.clone());
            }
        }
        let new_cursor = if tracks.is_empty() {
            None
        } else {
            Some(cur.saturating_sub(start).min(tracks.len() - 1))
        };
        QueueSnapshot {
            tracks,
            order,
            cursor: new_cursor,
            shuffle: self.shuffle,
            repeat: self.repeat,
            source: self.source,
            active_playlist_id: self.active_playlist_id.clone(),
        }
    }

    /// Restores a persisted [`QueueSnapshot`], validating all indices safely.
    pub fn restore_snapshot(&mut self, snap: QueueSnapshot) {
        self.tracks = snap.tracks;
        self.shuffle = snap.shuffle;
        self.repeat = snap.repeat;
        self.source = snap.source;
        self.active_playlist_id = snap.active_playlist_id;

        if self.tracks.is_empty() {
            self.order.clear();
            self.cursor = None;
            return;
        }
        let valid_order: Vec<usize> = snap
            .order
            .into_iter()
            .filter(|&i| i < self.tracks.len())
            .collect();
        self.order = if valid_order.is_empty() {
            (0..self.tracks.len()).collect()
        } else {
            valid_order
        };
        self.cursor = snap.cursor.map(|c| c.min(self.order.len() - 1));
    }

    fn rebuild_order(&mut self, anchor_track_idx: Option<usize>) {
        let n = self.tracks.len();
        if n == 0 {
            self.order.clear();
            self.cursor = None;
            return;
        }

        if !self.shuffle {
            self.order = (0..n).collect();
            self.cursor = Some(anchor_track_idx.unwrap_or(0).min(n - 1));
            return;
        }

        let mut rest: Vec<usize> = (0..n)
            .filter(|&i| Some(i) != anchor_track_idx)
            .collect();

        // Fisher-Yates shuffle using lightweight xorshift64* (zero extra crates).
        for i in (1..rest.len()).rev() {
            let j = (self.next_rand() as usize) % (i + 1);
            rest.swap(i, j);
        }

        self.order.clear();
        if let Some(anchor) = anchor_track_idx {
            self.order.push(anchor);
        }
        self.order.extend(rest);
        self.cursor = Some(0);
    }

    fn next_rand(&mut self) -> u64 {
        let mut x = self.rng_state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng_state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}
