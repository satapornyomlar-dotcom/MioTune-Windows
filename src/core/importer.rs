//! Platform-agnostic playlist import orchestrator for Spotify Links, YouTube Links,
//! and Exportify / Standard CSV files.
//!
//! Ported from legacy MioTune without any Tauri dependencies:
//! - Controlled concurrency (batch of 2) with 180 ms pacing
//! - Exponential backoff on HTTP 429 + Circuit Breaker (3 consecutive rate limits)
//! - Checkpoint flush every 20 newly matched tracks so cancellations keep progress
//! - Deduplication across existing track IDs and normalized title/artist keys

use crate::core::spotify::{
    ExternalTrackSeed, ImportProgressEvent, UnmatchedTrack, fetch_spotify_embed,
    is_rate_limit_error, is_spotify_input, match_single_seed, parse_csv_tracks, seed_dedup_key,
};
use crate::core::storage::{LocalStore, SavedPlaylist};
use crate::core::{CompositeProvider, CoreError, MusicProvider, Track};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportTarget {
    Playlist,
    Liked,
}

#[derive(Debug, Clone)]
pub struct PlaylistImportResult {
    pub target: ImportTarget,
    pub source: String,
    pub playlist: Option<SavedPlaylist>,
    pub total_requested: usize,
    pub matched_count: usize,
    pub skipped_count: usize,
    pub unmatched: Vec<UnmatchedTrack>,
    pub may_be_truncated: bool,
    pub cancelled: bool,
    pub rate_limited: bool,
    pub notice: Option<String>,
}

async fn wait_for_cancel(cancel: &AtomicBool) {
    while !cancel.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn race_cancel<T, F>(fut: F, cancel: &AtomicBool) -> Option<T>
where
    F: std::future::Future<Output = T>,
{
    if cancel.load(Ordering::SeqCst) {
        return None;
    }
    tokio::select! {
        biased;
        () = wait_for_cancel(cancel) => None,
        res = fut => Some(res),
    }
}

/// Pure helper deciding whether a failed seed match should be recorded as `unmatched`.
/// Rate-limit (HTTP 429) failures must NEVER be misclassified as missing/unmatched tracks.
pub fn should_record_as_unmatched(res: &Result<Option<Track>, CoreError>) -> bool {
    match res {
        Ok(Some(_)) => false,
        Ok(None) => true,
        Err(err) => !is_rate_limit_error(err),
    }
}

async fn sleep_interruptible(total_ms: u64, cancel: &AtomicBool) -> bool {
    let mut elapsed = 0u64;
    while elapsed < total_ms {
        if cancel.load(Ordering::SeqCst) {
            return true;
        }
        let step = (total_ms - elapsed).min(150);
        tokio::time::sleep(Duration::from_millis(step)).await;
        elapsed += step;
    }
    cancel.load(Ordering::SeqCst)
}

/// Imports a Spotify playlist/album link OR a YouTube playlist URL/ID.
pub async fn import_external_link<F>(
    provider: &CompositeProvider,
    store: &LocalStore,
    url_or_id: &str,
    target: ImportTarget,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<PlaylistImportResult, CoreError>
where
    F: FnMut(ImportProgressEvent),
{
    let trimmed = url_or_id.trim();
    if trimmed.is_empty() {
        return Err(CoreError::InvalidInput(
            "Please paste a Spotify or YouTube playlist link.".into(),
        ));
    }

    if is_spotify_input(trimmed) {
        on_progress(ImportProgressEvent {
            phase: "fetching".into(),
            playlist_name: "Spotify".into(),
            processed: 0,
            total: 0,
            matched: 0,
            skipped: 0,
            failed: 0,
            current_track: String::new(),
            detail: "Fetching tracklist from Spotify...".into(),
        });

        let ext = fetch_spotify_embed(trimmed).await?;
        run_external_seed_import(
            provider,
            store,
            "spotify",
            target,
            Some(ext.id),
            ext.name,
            ext.tracks,
            ext.may_be_truncated,
            cancel,
            on_progress,
        )
        .await
    } else {
        on_progress(ImportProgressEvent {
            phase: "fetching".into(),
            playlist_name: "YouTube Playlist".into(),
            processed: 0,
            total: 0,
            matched: 0,
            skipped: 0,
            failed: 0,
            current_track: String::new(),
            detail: "Fetching playlist from YouTube Music...".into(),
        });

        let imported = provider.get_playlist(trimmed).await?;
        if imported.tracks.is_empty() {
            return Err(CoreError::InvalidInput(
                "No tracks found in this YouTube playlist.".into(),
            ));
        }

        let total = imported.tracks.len();
        let (playlist, matched_count, skipped_count) = match target {
            ImportTarget::Liked => {
                let (added, _) = store.add_liked_bulk(&imported.tracks)?;
                (None, added, total.saturating_sub(added))
            }
            ImportTarget::Playlist => {
                let existing_count = store
                    .find_playlist_by_id_or_name(Some(&imported.id), &imported.name)
                    .map_or(0, |p| p.tracks.len());
                let (pl, _) =
                    store.merge_playlist_tracks(&imported.id, &imported.name, &imported.tracks)?;
                let added = pl.tracks.len().saturating_sub(existing_count);
                (Some(pl), added, total.saturating_sub(added))
            }
        };

        on_progress(ImportProgressEvent {
            phase: "done".into(),
            playlist_name: imported.name,
            processed: total,
            total,
            matched: matched_count,
            skipped: skipped_count,
            failed: 0,
            current_track: String::new(),
            detail: "Done".into(),
        });

        Ok(PlaylistImportResult {
            target,
            source: "youtube".into(),
            playlist,
            total_requested: total,
            matched_count,
            skipped_count,
            unmatched: Vec::new(),
            may_be_truncated: false,
            cancelled: false,
            rate_limited: false,
            notice: None,
        })
    }
}

/// Imports tracks from an Exportify or standard CSV text payload.
pub async fn import_csv_content<F>(
    provider: &CompositeProvider,
    store: &LocalStore,
    csv_text: &str,
    playlist_name: String,
    target: ImportTarget,
    cancel: &AtomicBool,
    on_progress: F,
) -> Result<PlaylistImportResult, CoreError>
where
    F: FnMut(ImportProgressEvent),
{
    let seeds = parse_csv_tracks(csv_text)?;
    run_external_seed_import(
        provider,
        store,
        "csv",
        target,
        None,
        playlist_name,
        seeds,
        false,
        cancel,
        on_progress,
    )
    .await
}

/// Runs batched Smart Matching + checkpoint persistence for Spotify/CSV seeds.
#[allow(clippy::too_many_arguments)]
pub async fn run_external_seed_import<F>(
    provider: &CompositeProvider,
    store: &LocalStore,
    source: &str,
    target: ImportTarget,
    playlist_id: Option<String>,
    playlist_name: String,
    seeds: Vec<ExternalTrackSeed>,
    may_be_truncated: bool,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<PlaylistImportResult, CoreError>
where
    F: FnMut(ImportProgressEvent),
{
    const CHECKPOINT_EVERY: usize = 20;
    const CHUNK_PACE_MS: u64 = 180;
    const CIRCUIT_BREAKER_LIMIT: usize = 3;

    let is_liked_target = target == ImportTarget::Liked;
    let display_name = if is_liked_target {
        "Liked Songs".to_string()
    } else if playlist_name.trim().is_empty() {
        "Imported Playlist".to_string()
    } else {
        playlist_name.trim().to_string()
    };

    let (resolved_playlist_id, existing_tracks) = if is_liked_target {
        (String::new(), store.list_liked())
    } else if let Some(existing_pl) =
        store.find_playlist_by_id_or_name(playlist_id.as_deref(), &display_name)
    {
        (existing_pl.id, existing_pl.tracks)
    } else {
        let id = playlist_id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                format!("pl_{ts}")
            });
        (id, Vec::new())
    };

    let mut existing_ids: HashSet<String> = existing_tracks.iter().map(|t| t.id.clone()).collect();
    let mut existing_seed_keys: HashSet<String> = existing_tracks
        .iter()
        .map(|t| seed_dedup_key(&t.title, &t.artist))
        .collect();

    let total = seeds.len();
    let mut processed = 0usize;
    let mut matched_count = 0usize;
    let mut skipped_count = 0usize;
    let mut unmatched: Vec<UnmatchedTrack> = Vec::new();
    let mut pending_flush: Vec<Track> = Vec::new();
    let mut consecutive_rate_limits = 0usize;
    let mut cancelled = false;
    let mut rate_limited = false;
    let mut latest_playlist: Option<SavedPlaylist> = None;

    on_progress(ImportProgressEvent {
        phase: "matching".into(),
        playlist_name: display_name.clone(),
        processed: 0,
        total,
        matched: 0,
        skipped: 0,
        failed: 0,
        current_track: String::new(),
        detail: "Matching tracks on YouTube Music...".into(),
    });

    let mut idx = 0usize;
    while idx < total {
        if cancel.load(Ordering::SeqCst) {
            cancelled = true;
            break;
        }

        let mut batch: Vec<ExternalTrackSeed> = Vec::with_capacity(2);
        while idx < total && batch.len() < 2 {
            let seed = &seeds[idx];
            idx += 1;
            let key = seed_dedup_key(&seed.title, &seed.artist);
            if !key.is_empty() && existing_seed_keys.contains(&key) {
                skipped_count += 1;
                processed += 1;
                continue;
            }
            batch.push(seed.clone());
        }

        if batch.is_empty() {
            on_progress(ImportProgressEvent {
                phase: "matching".into(),
                playlist_name: display_name.clone(),
                processed,
                total,
                matched: matched_count,
                skipped: skipped_count,
                failed: unmatched.len(),
                current_track: String::new(),
                detail: "Skipping already imported tracks...".into(),
            });
            continue;
        }

        let current_label = if batch[0].artist.is_empty() {
            batch[0].title.clone()
        } else {
            format!("{} — {}", batch[0].artist, batch[0].title)
        };
        on_progress(ImportProgressEvent {
            phase: "matching".into(),
            playlist_name: display_name.clone(),
            processed,
            total,
            matched: matched_count,
            skipped: skipped_count,
            failed: unmatched.len(),
            current_track: current_label,
            detail: "Matching tracks on YouTube Music...".into(),
        });

        let batch_fut = async {
            if batch.len() == 2 {
                let s0 = batch[0].clone();
                let s1 = batch[1].clone();
                let (r0, r1) = tokio::join!(
                    match_single_seed(provider, &s0),
                    match_single_seed(provider, &s1)
                );
                vec![(s0, r0), (s1, r1)]
            } else {
                let s0 = batch[0].clone();
                let r0 = match_single_seed(provider, &s0).await;
                vec![(s0, r0)]
            }
        };

        let Some(results) = race_cancel(batch_fut, cancel).await else {
            cancelled = true;
            break;
        };

        for (seed, mut res) in results {
            if cancel.load(Ordering::SeqCst) {
                cancelled = true;
                break;
            }

            // Exponential backoff retry on HTTP 429 + Circuit Breaker protection
            if matches!(&res, Err(err) if is_rate_limit_error(err)) {
                consecutive_rate_limits += 1;
                if consecutive_rate_limits >= CIRCUIT_BREAKER_LIMIT {
                    rate_limited = true;
                    break;
                }

                let backoff_ms = match consecutive_rate_limits {
                    1 => 2_000,
                    _ => 5_000,
                };
                on_progress(ImportProgressEvent {
                    phase: "rate_limited".into(),
                    playlist_name: display_name.clone(),
                    processed,
                    total,
                    matched: matched_count,
                    skipped: skipped_count,
                    failed: unmatched.len(),
                    current_track: seed.title.clone(),
                    detail: format!(
                        "YouTube Music rate-limited requests — pausing {}s before retrying...",
                        backoff_ms / 1000
                    ),
                });
                if sleep_interruptible(backoff_ms, cancel).await {
                    cancelled = true;
                    break;
                }

                let Some(retry_res) = race_cancel(match_single_seed(provider, &seed), cancel).await
                else {
                    cancelled = true;
                    break;
                };
                res = retry_res;
                if matches!(&res, Err(retry_err) if is_rate_limit_error(retry_err)) {
                    consecutive_rate_limits += 1;
                    rate_limited = true;
                    if consecutive_rate_limits >= CIRCUIT_BREAKER_LIMIT {
                        break;
                    }
                    // Do NOT misclassify a rate-limited track as unmatched; leave it unrecorded
                    // so re-importing picks it up cleanly once the rate limit clears.
                    continue;
                }
            }

            processed += 1;
            match res {
                Ok(Some(track)) => {
                    consecutive_rate_limits = 0;
                    if existing_ids.insert(track.id.clone()) {
                        existing_seed_keys.insert(seed_dedup_key(&seed.title, &seed.artist));
                        existing_seed_keys.insert(seed_dedup_key(&track.title, &track.artist));
                        pending_flush.push(track);
                        matched_count += 1;
                    } else {
                        skipped_count += 1;
                    }
                }
                other if should_record_as_unmatched(&other) => {
                    if other.is_ok() {
                        consecutive_rate_limits = 0;
                    }
                    unmatched.push(UnmatchedTrack {
                        title: seed.title,
                        artist: seed.artist,
                    });
                }
                _ => {
                    rate_limited = true;
                }
            }
        }

        // Checkpoint flush every 20 newly matched tracks
        if pending_flush.len() >= CHECKPOINT_EVERY {
            if is_liked_target {
                let _ = store.add_liked_bulk(&pending_flush);
            } else if let Ok((pl, _)) =
                store.merge_playlist_tracks(&resolved_playlist_id, &display_name, &pending_flush)
            {
                latest_playlist = Some(pl);
            }
            pending_flush.clear();
        }

        if cancelled || rate_limited {
            break;
        }

        if idx < total && sleep_interruptible(CHUNK_PACE_MS, cancel).await {
            cancelled = true;
            break;
        }
    }

    on_progress(ImportProgressEvent {
        phase: "saving".into(),
        playlist_name: display_name.clone(),
        processed,
        total,
        matched: matched_count,
        skipped: skipped_count,
        failed: unmatched.len(),
        current_track: String::new(),
        detail: "Saving imported tracks...".into(),
    });

    if is_liked_target {
        if !pending_flush.is_empty() {
            let _ = store.add_liked_bulk(&pending_flush)?;
        }
    } else if !pending_flush.is_empty() {
        let (pl, _) =
            store.merge_playlist_tracks(&resolved_playlist_id, &display_name, &pending_flush)?;
        latest_playlist = Some(pl);
    } else if latest_playlist.is_none() && (matched_count > 0 || skipped_count > 0) {
        latest_playlist =
            store.find_playlist_by_id_or_name(Some(&resolved_playlist_id), &display_name);
    }

    let notice = if rate_limited {
        Some(format!(
            "Paused early due to YouTube Music rate limits. Saved {matched_count} matched track(s) — wait a minute and import again to resume automatically."
        ))
    } else if cancelled {
        Some(format!(
            "Import cancelled. Saved {matched_count} matched track(s) so far."
        ))
    } else if may_be_truncated {
        Some(
            "Spotify link embeds provide up to the first 100 tracks. Export as .CSV (e.g. via Exportify) and use Import CSV for playlists over 100 tracks."
                .into(),
        )
    } else {
        None
    };

    on_progress(ImportProgressEvent {
        phase: "done".into(),
        playlist_name: display_name,
        processed,
        total,
        matched: matched_count,
        skipped: skipped_count,
        failed: unmatched.len(),
        current_track: String::new(),
        detail: "Done".into(),
    });

    Ok(PlaylistImportResult {
        target,
        source: source.to_string(),
        playlist: latest_playlist,
        total_requested: total,
        matched_count,
        skipped_count,
        unmatched,
        may_be_truncated,
        cancelled,
        rate_limited,
        notice,
    })
}

/// Convenience helper for UI jobs holding `Arc` handles.
pub fn new_cancel_flag() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}
