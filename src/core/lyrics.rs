//! Lightweight Synced Lyrics resolver (LRCLIB time-synced LRC + YouTube Music InnerTube fallback).
//!
//! RAM discipline:
//! - Only invoked on-demand when the user actually opens the Lyrics view.
//! - Lyrics payloads are plain UTF-8 text (~3-10 KB per track) and cached in a small LRU (<= 20 entries).

use crate::core::innertube::InnerTubeClient;
use reqwest::Client;
use serde::Deserialize;
use std::sync::OnceLock;
use std::time::Duration;

const LRCLIB_API_BASE: &str = "https://lrclib.net/api";
const LYRICS_TIMEOUT_SECS: u64 = 8;

/// A single line of lyrics, optionally time-synced to a playback timestamp in seconds.
#[derive(Debug, Clone, PartialEq)]
pub struct LyricLine {
    pub time_secs: Option<f64>,
    pub text: String,
}

/// Source of the resolved lyrics (shown in a subtle badge in the Lyrics header).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LyricsSource {
    LrcLibSynced,
    LrcLibPlain,
    YouTubeMusic,
}

impl LyricsSource {
    pub fn badge_label(self) -> &'static str {
        match self {
            Self::LrcLibSynced => "Synced Lyrics",
            Self::LrcLibPlain => "Lyrics",
            Self::YouTubeMusic => "YouTube Music Lyrics",
        }
    }
}

/// Resolved lyrics payload for a single track.
#[derive(Debug, Clone, PartialEq)]
pub struct LyricsData {
    pub lines: Vec<LyricLine>,
    pub is_synced: bool,
    pub source: LyricsSource,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LrcLibRecord {
    #[serde(default)]
    track_name: String,
    #[serde(default)]
    artist_name: String,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    instrumental: bool,
    #[serde(default)]
    synced_lyrics: Option<String>,
    #[serde(default)]
    plain_lyrics: Option<String>,
}

fn lyrics_http_client() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        Client::builder()
            .timeout(Duration::from_secs(LYRICS_TIMEOUT_SECS))
            .user_agent("MioTune/0.1.4 (https://github.com/satapornyomlar-dotcom/MioTune-Windows)")
            .build()
            .unwrap_or_else(|_| Client::new())
    })
}

/// Cleans YouTube/YTM artist metadata (e.g. `"j-hope - Topic"` -> `"j-hope"`).
pub fn clean_artist_for_lyrics(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    for suffix in [" - Topic", " - topic", " VEVO", "VEVO", " Official"] {
        if let Some(stripped) = s.strip_suffix(suffix) {
            let trimmed = stripped.trim();
            if !trimmed.is_empty() {
                s = trimmed.to_string();
            }
        }
    }
    s
}

/// Cleans noisy video/upload suffixes from track titles while keeping meaningful titles intact.
pub fn clean_title_for_lyrics(raw: &str, strip_feat: bool) -> String {
    let mut out = String::with_capacity(raw.len());
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        if ch == '(' || ch == '[' {
            let close = if ch == '(' { ')' } else { ']' };
            if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == close) {
                let inner: String = chars[i + 1..i + 1 + rel_end].iter().collect();
                let lower = inner.trim().to_ascii_lowercase();
                let is_noise = lower.contains("official")
                    || lower.contains("music video")
                    || lower.contains("lyric")
                    || lower.contains("audio")
                    || lower.contains("visualizer")
                    || lower.contains("hd")
                    || lower.contains("4k")
                    || lower == "mv"
                    || lower == "m/v"
                    || (strip_feat
                        && (lower.starts_with("feat")
                            || lower.starts_with("ft.")
                            || lower.starts_with("ft ")
                            || lower.starts_with("with ")));
                if is_noise {
                    i += rel_end + 2;
                    continue;
                }
            }
        }
        out.push(ch);
        i += 1;
    }

    let cleaned = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        raw.trim().to_string()
    } else {
        cleaned
    }
}

/// Parses an LRC timestamped lyrics string into sorted [`LyricLine`] entries.
/// Supports `[mm:ss.xx]`, `[mm:ss.xxx]`, `[mm:ss]`, multi-timestamp lines, and `[offset:ms]`.
pub fn parse_lrc(lrc: &str) -> Vec<LyricLine> {
    let mut offset_secs = 0.0_f64;
    let mut parsed: Vec<(f64, String)> = Vec::new();

    for raw_line in lrc.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        // Check global LRC offset tag `[offset:+/-ms]`
        if let Some(rest) = line
            .strip_prefix("[offset:")
            .or_else(|| line.strip_prefix("[OFFSET:"))
            && let Some(val) = rest.strip_suffix(']')
            && let Ok(ms) = val.trim().parse::<f64>()
        {
            offset_secs = ms / 1000.0;
            continue;
        }

        let mut timestamps = Vec::new();
        let mut cursor = line;
        while cursor.starts_with('[') {
            let Some(close_idx) = cursor.find(']') else {
                break;
            };
            let tag = &cursor[1..close_idx];
            if let Some(ts) = parse_lrc_timestamp(tag) {
                timestamps.push(ts);
                cursor = &cursor[close_idx + 1..];
            } else {
                break;
            }
        }

        if timestamps.is_empty() {
            continue;
        }

        let text = cursor.trim().to_string();
        for ts in timestamps {
            parsed.push(((ts - offset_secs).max(0.0), text.clone()));
        }
    }

    parsed.sort_by(|a, b| a.0.total_cmp(&b.0));

    // Drop trailing/duplicate blank instrumental breaks while keeping intentional single gaps
    let mut out = Vec::with_capacity(parsed.len());
    let mut last_was_empty = true;
    for (time_secs, text) in parsed {
        let is_empty = text.is_empty();
        if is_empty {
            if !last_was_empty {
                out.push(LyricLine {
                    time_secs: Some(time_secs),
                    text: "♪".to_string(),
                });
                last_was_empty = true;
            }
        } else {
            out.push(LyricLine {
                time_secs: Some(time_secs),
                text,
            });
            last_was_empty = false;
        }
    }
    while out.last().is_some_and(|l| l.text == "♪") {
        out.pop();
    }
    out
}

fn parse_lrc_timestamp(tag: &str) -> Option<f64> {
    let (min_str, sec_str) = tag.trim().split_once(':')?;
    let mins: f64 = min_str.trim().parse().ok()?;
    let secs: f64 = sec_str.trim().parse().ok()?;
    if !mins.is_finite() || !secs.is_finite() || mins < 0.0 || secs < 0.0 {
        return None;
    }
    Some(mins * 60.0 + secs)
}

/// Converts unsynced plain-text lyrics into display lines (collapsing excessive blank lines).
pub fn parse_plain_lyrics(plain: &str) -> Vec<LyricLine> {
    let mut out = Vec::new();
    let mut prev_blank = true;
    for raw_line in plain.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            if !prev_blank {
                out.push(LyricLine {
                    time_secs: None,
                    text: String::new(),
                });
                prev_blank = true;
            }
        } else {
            out.push(LyricLine {
                time_secs: None,
                text: trimmed.to_string(),
            });
            prev_blank = false;
        }
    }
    while out.last().is_some_and(|l| l.text.is_empty()) {
        out.pop();
    }
    out
}

/// Finds the active synced lyric line index for `position_secs` in O(log N) time.
/// Applies a small +0.18s visual lead so highlights feel snappy with human perception.
pub fn active_lyric_index(lines: &[LyricLine], position_secs: f64) -> Option<usize> {
    if lines.is_empty() || !position_secs.is_finite() {
        return None;
    }
    let lookahead_pos = (position_secs + 0.18).max(0.0);
    let idx = lines.partition_point(|l| l.time_secs.unwrap_or(f64::INFINITY) <= lookahead_pos);
    idx.checked_sub(1)
}

/// Resolves synced or plain lyrics for a track:
/// 1. Exact `lrclib.net/api/get` lookup
/// 2. Fuzzy `lrclib.net/api/search` lookup scored by synced availability + duration match
/// 3. YouTube Music InnerTube `get_lyrics` fallback
pub async fn fetch_lyrics(
    innertube: &InnerTubeClient,
    video_id: &str,
    title: &str,
    artist: &str,
    duration_secs: i64,
) -> Option<LyricsData> {
    let http = lyrics_http_client();
    let clean_artist = clean_artist_for_lyrics(artist);
    let clean_title = clean_title_for_lyrics(title, false);
    let bare_title = clean_title_for_lyrics(title, true);

    // 1. Fast exact LRCLIB lookup
    if !clean_title.is_empty()
        && !clean_artist.is_empty()
        && let Some(data) = lrclib_get(http, &clean_title, &clean_artist, duration_secs).await
        && data.is_synced
    {
        return Some(data);
    }

    // 2. Retry exact lookup with `(feat. ...)` stripped if different
    if bare_title != clean_title
        && !bare_title.is_empty()
        && !clean_artist.is_empty()
        && let Some(data) = lrclib_get(http, &bare_title, &clean_artist, duration_secs).await
        && data.is_synced
    {
        return Some(data);
    }

    // 3. Fuzzy LRCLIB search (handles artist formatting differences like `정국 (Jung Kook)`)
    let mut best_plain: Option<LyricsData> = None;
    let search_q = if !clean_artist.is_empty() {
        format!("{bare_title} {clean_artist}")
    } else {
        bare_title.clone()
    };
    if let Some(found) = lrclib_search(http, &search_q, &bare_title, &clean_artist, duration_secs).await {
        if found.is_synced {
            return Some(found);
        }
        best_plain = Some(found);
    }

    // Try title-only search if artist had Korean + English parentheses (e.g. `정국 (Jung Kook)`)
    if best_plain.is_none()
        && bare_title.len() >= 3
        && let Some(found) = lrclib_search(http, &bare_title, &bare_title, &clean_artist, duration_secs).await
    {
        if found.is_synced {
            return Some(found);
        }
        best_plain = Some(found);
    }

    if let Some(plain) = best_plain {
        return Some(plain);
    }

    // 4. Fallback to YouTube Music InnerTube lyrics tab
    if !video_id.trim().is_empty()
        && let Some(ytm_plain) = innertube.get_lyrics(video_id).await
    {
        let lines = parse_plain_lyrics(&ytm_plain);
        if !lines.is_empty() {
            return Some(LyricsData {
                lines,
                is_synced: false,
                source: LyricsSource::YouTubeMusic,
            });
        }
    }

    None
}

async fn lrclib_get(
    http: &Client,
    title: &str,
    artist: &str,
    duration_secs: i64,
) -> Option<LyricsData> {
    let mut params = vec![("track_name", title.to_string()), ("artist_name", artist.to_string())];
    if duration_secs > 0 {
        params.push(("duration", duration_secs.to_string()));
    }
    let resp = http
        .get(format!("{LRCLIB_API_BASE}/get"))
        .query(&params)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let rec: LrcLibRecord = resp.json().await.ok()?;
    record_to_lyrics(rec)
}

async fn lrclib_search(
    http: &Client,
    query: &str,
    expected_title: &str,
    expected_artist: &str,
    duration_secs: i64,
) -> Option<LyricsData> {
    let resp = http
        .get(format!("{LRCLIB_API_BASE}/search"))
        .query(&[("q", query)])
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let records: Vec<LrcLibRecord> = resp.json().await.ok()?;
    if records.is_empty() {
        return None;
    }

    let exp_t = expected_title.to_ascii_lowercase();
    let exp_a = expected_artist.to_ascii_lowercase();

    let best = records
        .into_iter()
        .filter(|r| !r.instrumental)
        .filter_map(|r| {
            let has_synced = r
                .synced_lyrics
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
            let has_plain = r
                .plain_lyrics
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
            if !has_synced && !has_plain {
                return None;
            }

            let mut score: i32 = if has_synced { 100 } else { 20 };

            if duration_secs > 0
                && let Some(rec_dur) = r.duration
            {
                let diff = (rec_dur - duration_secs as f64).abs();
                if diff <= 2.5 {
                    score += 80;
                } else if diff <= 6.0 {
                    score += 45;
                } else if diff <= 15.0 {
                    score += 10;
                } else {
                    // Reject wildly mismatched durations (e.g. remix or wrong song)
                    score -= 90;
                }
            }

            let rec_t = r.track_name.to_ascii_lowercase();
            let rec_a = r.artist_name.to_ascii_lowercase();
            if !exp_t.is_empty() && (rec_t == exp_t || rec_t.contains(&exp_t) || exp_t.contains(&rec_t)) {
                score += 40;
            }
            if !exp_a.is_empty() && (rec_a == exp_a || rec_a.contains(&exp_a) || exp_a.contains(&rec_a)) {
                score += 35;
            }

            if score < 30 {
                return None;
            }
            Some((score, r))
        })
        .max_by_key(|(s, _)| *s)
        .map(|(_, r)| r)?;

    record_to_lyrics(best)
}

fn record_to_lyrics(rec: LrcLibRecord) -> Option<LyricsData> {
    if rec.instrumental {
        return None;
    }
    if let Some(ref synced) = rec.synced_lyrics {
        let lines = parse_lrc(synced);
        if !lines.is_empty() {
            return Some(LyricsData {
                lines,
                is_synced: true,
                source: LyricsSource::LrcLibSynced,
            });
        }
    }
    if let Some(ref plain) = rec.plain_lyrics {
        let lines = parse_plain_lyrics(plain);
        if !lines.is_empty() {
            return Some(LyricsData {
                lines,
                is_synced: false,
                source: LyricsSource::LrcLibPlain,
            });
        }
    }
    None
}
