use crate::core::{CompositeProvider, CoreError, MusicProvider, Track};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::time::Duration;

const SPOTIFY_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const SPOTIFY_TIMEOUT_SECS: u64 = 12;
const MAX_CSV_TRACKS: usize = 5000;
pub const SPOTIFY_EMBED_TRACK_CAP: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpotifyResourceKind {
    Playlist,
    Album,
}

impl SpotifyResourceKind {
    pub fn as_path_segment(&self) -> &'static str {
        match self {
            Self::Playlist => "playlist",
            Self::Album => "album",
        }
    }

    pub fn id_prefix(&self) -> &'static str {
        match self {
            Self::Playlist => "sp_pl",
            Self::Album => "sp_al",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpotifyResource {
    pub kind: SpotifyResourceKind,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalTrackSeed {
    pub title: String,
    pub artist: String,
    pub duration_secs: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct ExternalTrackList {
    pub id: String,
    pub name: String,
    pub tracks: Vec<ExternalTrackSeed>,
    pub may_be_truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnmatchedTrack {
    pub title: String,
    pub artist: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportProgressEvent {
    pub phase: String,
    pub playlist_name: String,
    pub processed: usize,
    pub total: usize,
    pub matched: usize,
    pub skipped: usize,
    pub failed: usize,
    pub current_track: String,
    pub detail: String,
}

/// Returns true if the user input looks like a Spotify link or URI.
pub fn is_spotify_input(input: &str) -> bool {
    let lower = input.trim().to_ascii_lowercase();
    lower.contains("open.spotify.com")
        || lower.contains("play.spotify.com")
        || lower.contains("spotify.link")
        || lower.contains("spoti.fi")
        || lower.starts_with("spotify:")
}

/// Returns true if the input is a Spotify short redirect URL that needs resolution first.
pub fn is_spotify_short_link(input: &str) -> bool {
    let lower = input.trim().to_ascii_lowercase();
    lower.contains("spotify.link/") || lower.contains("spoti.fi/")
}

/// Parses a Spotify playlist or album URL/URI, supporting `/intl-xx/`, `/embed/`,
/// `/user/<name>/playlist/<id>`, and `spotify:playlist:<id>`.
pub fn parse_spotify_resource(input: &str) -> Result<SpotifyResource, CoreError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(CoreError::InvalidInput("Please paste a Spotify or YouTube playlist link.".into()));
    }

    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("/collection/tracks") || lower.contains(":collection:tracks") {
        return Err(CoreError::InvalidInput(
            "Spotify Liked Songs are always private and cannot be loaded via link. Export them as a CSV (e.g. via Exportify) and use Import CSV instead.".into(),
        ));
    }

    if lower.starts_with("spotify:") {
        let parts: Vec<&str> = trimmed.split(':').filter(|s| !s.is_empty()).collect();
        for window in parts.windows(2) {
            let kind = match window[0].to_ascii_lowercase().as_str() {
                "playlist" => Some(SpotifyResourceKind::Playlist),
                "album" => Some(SpotifyResourceKind::Album),
                _ => None,
            };
            if let Some(kind) = kind {
                let id = sanitize_spotify_id(window[1]);
                if is_valid_spotify_id(&id) {
                    return Ok(SpotifyResource { kind, id });
                }
            }
        }
        return Err(CoreError::InvalidInput(
            "Unsupported Spotify URI. Paste a Spotify playlist or album link.".into(),
        ));
    }

    let without_query = trimmed.split(&['?', '#'][..]).next().unwrap_or(trimmed);
    let segments: Vec<&str> = without_query
        .split('/')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    for window in segments.windows(2) {
        let seg = window[0].to_ascii_lowercase();
        let kind = match seg.as_str() {
            "playlist" => Some(SpotifyResourceKind::Playlist),
            "album" => Some(SpotifyResourceKind::Album),
            "track" => {
                return Err(CoreError::InvalidInput(
                    "Single Spotify track links are not playlists. Paste a Spotify playlist or album link, or search the song directly in MioTune.".into(),
                ));
            }
            _ => None,
        };
        if let Some(kind) = kind {
            let id = sanitize_spotify_id(window[1]);
            if is_valid_spotify_id(&id) {
                return Ok(SpotifyResource { kind, id });
            }
        }
    }

    Err(CoreError::InvalidInput(
        "Could not recognize a Spotify playlist or album ID from this link.".into(),
    ))
}

fn sanitize_spotify_id(raw: &str) -> String {
    raw.chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect()
}

fn is_valid_spotify_id(id: &str) -> bool {
    (16..=32).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric())
}

fn build_http_client() -> Client {
    Client::builder()
        .timeout(Duration::from_secs(SPOTIFY_TIMEOUT_SECS))
        .redirect(reqwest::redirect::Policy::limited(6))
        .build()
        .unwrap_or_else(|_| Client::new())
}

fn extract_embedded_url(input: &str) -> String {
    if let Some(pos) = input.find("https://").or_else(|| input.find("http://")) {
        let slice = &input[pos..];
        return slice
            .split_whitespace()
            .next()
            .unwrap_or(input)
            .trim_end_matches(&[')', ']', ',', '.'][..])
            .to_string();
    }
    input.to_string()
}

/// Fetches a public Spotify playlist or album via Spotify's Embed page (`__NEXT_DATA__`),
/// with fallback scanning of embedded JSON scripts so small markup changes don't break parsing.
pub async fn fetch_spotify_embed(url_or_uri: &str) -> Result<ExternalTrackList, CoreError> {
    let http = build_http_client();
    let trimmed = extract_embedded_url(url_or_uri.trim());

    let resolved_input = if is_spotify_short_link(&trimmed) {
        let resp = http
            .get(&trimmed)
            .header("User-Agent", SPOTIFY_UA)
            .send()
            .await
            .map_err(|e| {
                CoreError::Network(format!(
                    "Could not resolve Spotify short link ({e}). Try copying the full open.spotify.com link or use Import CSV."
                ))
            })?;
        resp.url().to_string()
    } else {
        trimmed
    };

    let resource = parse_spotify_resource(&resolved_input)?;
    let embed_url = format!(
        "https://open.spotify.com/embed/{}/{}",
        resource.kind.as_path_segment(),
        resource.id
    );

    let resp = http
        .get(&embed_url)
        .header("User-Agent", SPOTIFY_UA)
        .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
        .header("Accept-Language", "en-US,en;q=0.9")
        .send()
        .await
        .map_err(|e| {
            CoreError::Network(format!(
                "Unable to reach Spotify right now ({e}). Check your connection or use Import CSV instead."
            ))
        })?;

    let status = resp.status();
    if status.as_u16() == 429 || status.as_u16() == 403 {
        return Err(CoreError::Network(format!(
            "Spotify temporarily limited embed requests (HTTP {}). Please try again later or use Import CSV instead.",
            status.as_u16()
        )));
    }
    if status.as_u16() == 404 {
        return Err(CoreError::InvalidInput(
            "This Spotify playlist could not be accessed. It may be Private, Made for You (e.g. Daily Mix / Discover Weekly), or unavailable. Make it Public or use Import CSV instead.".into(),
        ));
    }
    if !status.is_success() {
        return Err(CoreError::Network(format!(
            "Spotify returned HTTP {}. Please try again later or use Import CSV instead.",
            status.as_u16()
        )));
    }

    let html = resp
        .text()
        .await
        .map_err(|e| CoreError::Network(format!("Failed reading Spotify response: {e}")))?;

    parse_spotify_embed_html(&html, &resource)
}

/// Extracts playlist metadata and tracks from a Spotify Embed HTML document.
pub fn parse_spotify_embed_html(
    html: &str,
    resource: &SpotifyResource,
) -> Result<ExternalTrackList, CoreError> {
    let json_val = extract_embed_json(html).ok_or_else(|| {
        CoreError::Network(
            "Spotify changed its embed page format or returned an unexpected response. Use Import CSV (Exportify) as a reliable fallback.".into(),
        )
    })?;

    if let Some(page_status) = json_val
        .pointer("/props/pageProps/status")
        .and_then(Value::as_i64)
        && page_status >= 400
    {
        return Err(CoreError::InvalidInput(
            "This Spotify playlist could not be accessed. It may be Private, Made for You (e.g. Daily Mix / Discover Weekly), or deleted. Set it to Public or use Import CSV instead.".into(),
        ));
    }

    let entity = json_val
        .pointer("/props/pageProps/state/data/entity")
        .or_else(|| find_entity_with_tracklist(&json_val))
        .ok_or_else(|| {
            CoreError::InvalidInput(
                "No playlist tracks found in this Spotify link. It may be Private or Made for You — set it to Public or use Import CSV instead.".into(),
            )
        })?;

    let default_name = match resource.kind {
        SpotifyResourceKind::Playlist => "Spotify Playlist",
        SpotifyResourceKind::Album => "Spotify Album",
    };
    let name = entity
        .get("name")
        .or_else(|| entity.get("title"))
        .and_then(Value::as_str)
        .map(clean_whitespace)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_name.to_string());

    let fallback_artist = entity
        .get("subtitle")
        .and_then(Value::as_str)
        .map(clean_whitespace)
        .unwrap_or_default();

    let raw_tracks = entity
        .get("trackList")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            CoreError::InvalidInput(
                "This Spotify playlist has no accessible tracks. Set it to Public or use Import CSV instead.".into(),
            )
        })?;

    let mut tracks = Vec::with_capacity(raw_tracks.len());
    for item in raw_tracks {
        let title = item
            .get("title")
            .or_else(|| item.get("name"))
            .and_then(Value::as_str)
            .map(clean_whitespace)
            .unwrap_or_default();
        if title.is_empty() {
            continue;
        }

        let mut artist = item
            .get("subtitle")
            .and_then(Value::as_str)
            .map(clean_whitespace)
            .unwrap_or_default();

        if artist.is_empty()
            && let Some(arr) = item.get("artists").and_then(Value::as_array)
        {
            let names: Vec<String> = arr
                .iter()
                .filter_map(|a| a.get("name").and_then(Value::as_str))
                .map(clean_whitespace)
                .filter(|s| !s.is_empty())
                .collect();
            artist = names.join(", ");
        }
        if artist.is_empty() && resource.kind == SpotifyResourceKind::Album {
            artist = fallback_artist.clone();
        }

        let duration_secs = item
            .get("duration")
            .or_else(|| item.get("duration_ms"))
            .and_then(Value::as_i64)
            .filter(|&d| d > 0)
            .map(|d| (d / 1000).max(1));

        tracks.push(ExternalTrackSeed {
            title,
            artist,
            duration_secs,
        });
    }

    if tracks.is_empty() {
        return Err(CoreError::InvalidInput(
            "This Spotify playlist appears empty or unavailable.".into(),
        ));
    }

    let may_be_truncated =
        resource.kind == SpotifyResourceKind::Playlist && tracks.len() >= SPOTIFY_EMBED_TRACK_CAP;

    Ok(ExternalTrackList {
        id: format!("{}_{}", resource.kind.id_prefix(), resource.id),
        name,
        tracks,
        may_be_truncated,
    })
}

fn extract_embed_json(html: &str) -> Option<Value> {
    // Primary: Next.js <script id="__NEXT_DATA__" ...>{...}</script>
    if let Some(val) = extract_script_json_by_marker(html, "id=\"__NEXT_DATA__\"")
        .or_else(|| extract_script_json_by_marker(html, "id='__NEXT_DATA__'"))
    {
        return Some(val);
    }

    // Fallback: scan any <script ...type="application/json"...> containing "trackList"
    let mut search_start = 0usize;
    while let Some(rel_idx) = html[search_start..].find("<script") {
        let tag_start = search_start + rel_idx;
        let Some(tag_end_rel) = html[tag_start..].find('>') else {
            break;
        };
        let content_start = tag_start + tag_end_rel + 1;
        let Some(close_rel) = html[content_start..].find("</script>") else {
            break;
        };
        let content = html[content_start..content_start + close_rel].trim();
        search_start = content_start + close_rel + 9;

        if content.starts_with('{')
            && content.contains("\"trackList\"")
            && let Ok(val) = serde_json::from_str::<Value>(content)
        {
            return Some(val);
        }
    }

    None
}

fn extract_script_json_by_marker(html: &str, marker: &str) -> Option<Value> {
    let idx = html.find(marker)?;
    let open_end = html[idx..].find('>')? + idx + 1;
    let close_idx = html[open_end..].find("</script>")? + open_end;
    let body = html[open_end..close_idx].trim();
    serde_json::from_str::<Value>(body).ok()
}

fn find_entity_with_tracklist(val: &Value) -> Option<&Value> {
    match val {
        Value::Object(map) => {
            if map.get("trackList").and_then(Value::as_array).is_some() {
                return Some(val);
            }
            for child in map.values() {
                if let Some(found) = find_entity_with_tracklist(child) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => {
            for child in arr {
                if let Some(found) = find_entity_with_tracklist(child) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

/// Parses an Exportify or standard music playlist CSV string into `ExternalTrackSeed` entries.
/// Supports UTF-8 BOM, RFC-4180 quotes/escaped quotes, embedded commas, and ms/sec/mm:ss durations.
pub fn parse_csv_tracks(csv_text: &str) -> Result<Vec<ExternalTrackSeed>, CoreError> {
    let cleaned = csv_text.strip_prefix('\u{FEFF}').unwrap_or(csv_text);
    let rows = parse_rfc4180_rows(cleaned);
    if rows.len() < 2 {
        return Err(CoreError::InvalidInput(
            "CSV file is empty or missing track rows.".into(),
        ));
    }

    let headers: Vec<String> = rows[0]
        .iter()
        .map(|h| {
            h.trim()
                .trim_start_matches('\u{FEFF}')
                .to_ascii_lowercase()
        })
        .collect();

    let title_col = find_header_col(
        &headers,
        &[
            "track name",
            "song name",
            "track title",
            "title",
            "song",
            "track",
            "name",
        ],
    )
    .ok_or_else(|| {
        CoreError::InvalidInput(
            "Could not find a track title column (e.g. 'Track Name' or 'Title') in this CSV file.".into(),
        )
    })?;

    let artist_col = find_header_col(
        &headers,
        &[
            "artist name(s)",
            "artist name",
            "artists",
            "artist",
            "author",
            "channel",
        ],
    );

    let duration_col = find_header_col(
        &headers,
        &[
            "duration (ms)",
            "track duration (ms)",
            "duration_ms",
            "duration (s)",
            "duration_secs",
            "duration",
            "length",
        ],
    );
    let duration_is_ms_header = duration_col
        .and_then(|i| headers.get(i))
        .is_some_and(|h| h.contains("ms"));

    let mut tracks = Vec::new();
    for row in rows.iter().skip(1) {
        if tracks.len() >= MAX_CSV_TRACKS {
            break;
        }
        let raw_title = row.get(title_col).map(String::as_str).unwrap_or("");
        let title = clean_whitespace(raw_title);
        if title.is_empty() {
            continue;
        }

        let raw_artist = artist_col
            .and_then(|idx| row.get(idx))
            .map(String::as_str)
            .unwrap_or("");
        // Exportify separates multiple artists with `;`
        let artist = clean_whitespace(&raw_artist.replace(';', ", "));

        let duration_secs = duration_col
            .and_then(|idx| row.get(idx))
            .and_then(|raw| parse_duration_cell(raw, duration_is_ms_header));

        tracks.push(ExternalTrackSeed {
            title,
            artist,
            duration_secs,
        });
    }

    if tracks.is_empty() {
        return Err(CoreError::InvalidInput(
            "No valid tracks were found in this CSV file.".into(),
        ));
    }

    Ok(tracks)
}

fn find_header_col(headers: &[String], candidates: &[&str]) -> Option<usize> {
    for &cand in candidates {
        if let Some(pos) = headers.iter().position(|h| h == cand) {
            return Some(pos);
        }
    }
    for &cand in candidates {
        if let Some(pos) = headers.iter().position(|h| h.contains(cand)) {
            return Some(pos);
        }
    }
    None
}

fn parse_duration_cell(raw: &str, hint_ms: bool) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    if trimmed.contains(':') {
        let mut secs: i64 = 0;
        let mut count = 0;
        for part in trimmed.split(':') {
            let n = part.trim().parse::<i64>().ok()?;
            secs = secs * 60 + n;
            count += 1;
        }
        return if count >= 2 && secs > 0 { Some(secs) } else { None };
    }

    let num = trimmed.parse::<f64>().ok()?;
    if num <= 0.0 {
        return None;
    }
    if hint_ms || num > 10_000.0 {
        Some((num / 1000.0).round() as i64)
    } else {
        Some(num.round() as i64)
    }
}

fn parse_rfc4180_rows(input: &str) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut current_row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;

    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
        } else {
            match c {
                '"' if field.trim().is_empty() => {
                    field.clear();
                    in_quotes = true;
                }
                ',' => {
                    current_row.push(std::mem::take(&mut field));
                }
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    current_row.push(std::mem::take(&mut field));
                    if current_row.iter().any(|s| !s.trim().is_empty()) {
                        rows.push(std::mem::take(&mut current_row));
                    } else {
                        current_row.clear();
                    }
                }
                '\n' => {
                    current_row.push(std::mem::take(&mut field));
                    if current_row.iter().any(|s| !s.trim().is_empty()) {
                        rows.push(std::mem::take(&mut current_row));
                    } else {
                        current_row.clear();
                    }
                }
                other => field.push(other),
            }
        }
    }

    if !field.is_empty() || !current_row.is_empty() {
        current_row.push(field);
        if current_row.iter().any(|s| !s.trim().is_empty()) {
            rows.push(current_row);
        }
    }

    rows
}

/// Cleans non-breaking spaces (`\u{00A0}`) and collapses repeated whitespace.
pub fn clean_whitespace(s: &str) -> String {
    s.replace('\u{00A0}', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Normalizes text for resilient cross-source deduplication and token comparison
/// while preserving Unicode letters/digits (Latin, Thai, CJK, Kana, Hangul).
pub fn normalize_for_match(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_space = true;
    for ch in s.replace('\u{00A0}', " ").chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            last_space = false;
        } else if !last_space {
            out.push(' ');
            last_space = true;
        }
    }
    out.trim().to_string()
}

pub fn seed_dedup_key(title: &str, artist: &str) -> String {
    let t = normalize_for_match(title);
    if t.is_empty() {
        return String::new();
    }
    let primary_artist = artist
        .split(&[',', ';'][..])
        .next()
        .map(normalize_for_match)
        .unwrap_or_default();
    format!("{t}::{primary_artist}")
}

/// Returns true if an error message indicates HTTP 429 / rate limiting.
pub fn is_rate_limit_error(err: &CoreError) -> bool {
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("429") || msg.contains("too many requests") || msg.contains("rate limit")
}

/// Strips noisy parenthetical tags like `(Remastered 2011)` or `(feat. X)` for cleaner fallback queries.
fn strip_query_noise(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let mut depth = 0usize;
    for ch in title.chars() {
        match ch {
            '(' | '[' | '（' | '【' => depth += 1,
            ')' | ']' | '）' | '】' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    let cleaned = clean_whitespace(&out);
    if cleaned.is_empty() {
        clean_whitespace(title)
    } else {
        cleaned
    }
}

fn primary_artist_name(artist: &str) -> String {
    artist
        .split(&[',', ';', '&'][..])
        .next()
        .map(clean_whitespace)
        .unwrap_or_default()
}

/// Scores a candidate YouTube Music / YouTube track against a Spotify/CSV seed.
/// Handles multi-language metadata (English, Thai, Japanese, Korean, Simplified/Traditional Chinese)
/// by weighting duration accuracy and YouTube Music's own ranking alongside token similarity,
/// and penalizing unwanted covers/live/remix/karaoke/DJ variants in both English and Chinese.
pub fn score_candidate(seed: &ExternalTrackSeed, candidate: &Track, rank: usize) -> i32 {
    let mut score: i32 = match rank {
        0 => 32,
        1 => 24,
        2 => 18,
        3 => 13,
        4 => 9,
        5 => 6,
        _ => 3,
    };

    let seed_title_norm = normalize_for_match(&seed.title);
    let cand_title_norm = normalize_for_match(&candidate.title);
    let seed_artist_norm = normalize_for_match(&seed.artist);
    let cand_artist_norm = normalize_for_match(&candidate.artist);

    // 1. Title similarity
    if !seed_title_norm.is_empty() && !cand_title_norm.is_empty() {
        if seed_title_norm == cand_title_norm {
            score += 36;
        } else if cand_title_norm.contains(&seed_title_norm)
            || seed_title_norm.contains(&cand_title_norm)
        {
            score += 26;
        } else {
            let overlap = token_overlap_ratio(&seed_title_norm, &cand_title_norm);
            score += (overlap * 28.0).round() as i32;
        }
    }

    // 2. Artist similarity (check full artist string + first artist against candidate artist/title)
    if !seed_artist_norm.is_empty() {
        let first_artist_norm = normalize_for_match(&primary_artist_name(&seed.artist));
        if !cand_artist_norm.is_empty()
            && (cand_artist_norm == seed_artist_norm
                || cand_artist_norm.contains(&first_artist_norm)
                || seed_artist_norm.contains(&cand_artist_norm))
        {
            score += 24;
        } else if !first_artist_norm.is_empty() && cand_title_norm.contains(&first_artist_norm) {
            score += 14;
        } else if !cand_artist_norm.is_empty() {
            let overlap = token_overlap_ratio(&seed_artist_norm, &cand_artist_norm);
            score += (overlap * 20.0).round() as i32;
        }
    }

    // 3. Duration accuracy (huge accuracy boost, especially for Simplified/Traditional Chinese & cross-script titles)
    if let Some(seed_dur) = seed.duration_secs.filter(|&d| d > 0)
        && candidate.duration_secs > 0
    {
        let diff = (seed_dur - candidate.duration_secs).abs();
        score += if diff <= 3 {
            45
        } else if diff <= 8 {
            34
        } else if diff <= 15 {
            20
        } else if diff <= 30 {
            6
        } else if diff <= 60 {
            -10
        } else if diff <= 180 {
            -35
        } else {
            -65
        };
    }

    // 4. Variant penalties (English + Chinese) when the original Spotify seed does NOT ask for them
    let seed_lower = format!("{} {}", seed.title, seed.artist).to_lowercase();
    let cand_lower = format!("{} {}", candidate.title, candidate.artist).to_lowercase();

    const HEAVY_VARIANTS: &[(&str, &str)] = &[
        ("cover", "cover"),
        ("karaoke", "karaoke"),
        ("instrumental", "instrumental"),
        ("nightcore", "nightcore"),
        ("sped up", "sped up"),
        ("slowed", "slowed"),
        ("8d audio", "8d"),
        ("reaction", "reaction"),
        ("tutorial", "tutorial"),
        ("ringtone", "ringtone"),
        ("翻唱", "翻唱"),
        ("伴奏", "伴奏"),
        ("纯音乐", "纯音乐"),
        ("純音樂", "純音樂"),
        ("变速", "变速"),
        ("變速", "變速"),
        ("翻弹", "翻弹"),
        ("翻彈", "翻彈"),
    ];

    const MEDIUM_VARIANTS: &[(&str, &str)] = &[
        ("live", "live"),
        ("remix", "remix"),
        ("acoustic", "acoustic"),
        ("piano version", "piano"),
        ("guitar cover", "guitar"),
        ("现场", "现场"),
        ("現場", "現場"),
        ("dj版", "dj"),
        ("dj", "dj"),
        ("钢琴版", "钢琴"),
        ("鋼琴版", "鋼琴"),
        ("吉他版", "吉他"),
    ];

    for &(cand_kw, seed_kw) in HEAVY_VARIANTS {
        if contains_keyword(&cand_lower, cand_kw) && !contains_keyword(&seed_lower, seed_kw) {
            score -= 42;
        }
    }

    for &(cand_kw, seed_kw) in MEDIUM_VARIANTS {
        if contains_keyword(&cand_lower, cand_kw) && !contains_keyword(&seed_lower, seed_kw) {
            score -= 30;
        }
    }

    score
}

fn contains_keyword(haystack: &str, needle: &str) -> bool {
    if !needle.is_ascii() {
        return haystack.contains(needle);
    }
    let needle_trimmed = needle.trim();
    if needle_trimmed.contains(' ') {
        return haystack.contains(needle_trimmed);
    }
    haystack
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| word == needle_trimmed)
}

fn token_overlap_ratio(a: &str, b: &str) -> f32 {
    let set_a: HashSet<&str> = a.split_whitespace().filter(|w| !w.is_empty()).collect();
    let set_b: HashSet<&str> = b.split_whitespace().filter(|w| !w.is_empty()).collect();
    if set_a.is_empty() || set_b.is_empty() {
        return 0.0;
    }
    let inter = set_a.intersection(&set_b).count() as f32;
    let denom = set_a.len().min(set_b.len()) as f32;
    (inter / denom).min(1.0)
}

/// Picks the highest-scoring candidate from search results, rejecting very poor unrelated matches.
pub fn pick_best_candidate(seed: &ExternalTrackSeed, candidates: &[Track]) -> Option<(Track, i32)> {
    let mut best: Option<(usize, i32)> = None;
    for (idx, cand) in candidates.iter().take(10).enumerate() {
        let sc = score_candidate(seed, cand, idx);
        if best.is_none_or(|(_, best_sc)| sc > best_sc) {
            best = Some((idx, sc));
        }
    }
    let (best_idx, best_score) = best?;
    if best_score < 12 {
        return None;
    }
    Some((candidates[best_idx].clone(), best_score))
}

/// Matches a single external track seed against YouTube Music (primary),
/// with automatic YouTube Web and Piped fallback if InnerTube fails.
pub async fn match_single_seed(
    provider: &CompositeProvider,
    seed: &ExternalTrackSeed,
) -> Result<Option<Track>, CoreError> {
    let first_artist = primary_artist_name(&seed.artist);
    let primary_query = if first_artist.is_empty() {
        seed.title.clone()
    } else {
        format!("{} {}", seed.title, first_artist)
    };

    let candidates = search_candidates_resilient(provider, &primary_query).await?;
    let best_primary = pick_best_candidate(seed, &candidates);

    // If primary match is strong, return immediately (saves a second network request!)
    if let Some((track, score)) = best_primary {
        if score >= 55 {
            return Ok(Some(track));
        }

        // Try a cleaned query (stripping parenthetical tags like "(Remastered)" or "(feat. ...)")
        // only when the cleaned query is actually different.
        let clean_title = strip_query_noise(&seed.title);
        let alt_query = if first_artist.is_empty() {
            clean_title
        } else {
            format!("{clean_title} {first_artist}")
        };

        if alt_query.to_lowercase() != primary_query.to_lowercase()
            && let Ok(alt_cands) = search_candidates_resilient(provider, &alt_query).await
            && let Some((alt_track, alt_score)) = pick_best_candidate(seed, &alt_cands)
            && alt_score > score
        {
            return Ok(Some(alt_track));
        }
        return Ok(Some(track));
    }

    // No acceptable hit on primary query -> try cleaned title + primary artist
    let clean_title = strip_query_noise(&seed.title);
    let alt_query = if first_artist.is_empty() {
        clean_title
    } else {
        format!("{clean_title} {first_artist}")
    };
    if alt_query.to_lowercase() != primary_query.to_lowercase() {
        let alt_cands = search_candidates_resilient(provider, &alt_query).await?;
        if let Some((alt_track, _)) = pick_best_candidate(seed, &alt_cands) {
            return Ok(Some(alt_track));
        }
    }

    Ok(None)
}

async fn search_candidates_resilient(
    provider: &CompositeProvider,
    query: &str,
) -> Result<Vec<Track>, CoreError> {
    match provider.innertube.search_ytm_songs(query).await {
        Ok(tracks) if !tracks.is_empty() => Ok(tracks),
        Ok(_) => {
            // YTM Songs filter returned empty -> try standard YouTube search
            match provider.innertube.search_youtube_fallback(query).await {
                Ok(tracks) => Ok(tracks),
                Err(err) if is_rate_limit_error(&err) => Err(err),
                Err(_) => Ok(provider.piped.search(query).await.unwrap_or_default()),
            }
        }
        Err(err) if is_rate_limit_error(&err) => Err(err),
        Err(it_err) => {
            // InnerTube temporarily failed -> fall back to Piped instances
            provider.piped.search(query).await.map_err(|_| it_err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_track(id: &str, title: &str, artist: &str, dur: i64) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            artist: artist.into(),
            artist_id: None,
            thumbnail: String::new(),
            duration_secs: dur,
            plays: None,
            media_type: None,
        }
    }

    #[test]
    fn parses_various_spotify_urls() {
        let cases = [
            (
                "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M?si=abc123",
                SpotifyResourceKind::Playlist,
                "37i9dQZF1DXcBWIGoYBM5M",
            ),
            (
                "https://open.spotify.com/intl-th/playlist/37i9dQZF1DXcBWIGoYBM5M?si=xyz",
                SpotifyResourceKind::Playlist,
                "37i9dQZF1DXcBWIGoYBM5M",
            ),
            (
                "https://open.spotify.com/embed/playlist/37i9dQZF1DXcBWIGoYBM5M",
                SpotifyResourceKind::Playlist,
                "37i9dQZF1DXcBWIGoYBM5M",
            ),
            (
                "https://open.spotify.com/user/friend123/playlist/37i9dQZF1DXcBWIGoYBM5M",
                SpotifyResourceKind::Playlist,
                "37i9dQZF1DXcBWIGoYBM5M",
            ),
            (
                "https://open.spotify.com/intl-en/album/4yP0hdKOZPNshxUOjY0cZj",
                SpotifyResourceKind::Album,
                "4yP0hdKOZPNshxUOjY0cZj",
            ),
            (
                "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M",
                SpotifyResourceKind::Playlist,
                "37i9dQZF1DXcBWIGoYBM5M",
            ),
        ];

        for (url, expected_kind, expected_id) in cases {
            let parsed = parse_spotify_resource(url).expect(url);
            assert_eq!(parsed.kind, expected_kind);
            assert_eq!(parsed.id, expected_id);
        }

        assert!(parse_spotify_resource("https://open.spotify.com/collection/tracks").is_err());
        assert!(parse_spotify_resource("https://open.spotify.com/track/3h5T5JypYU7huFiVYhv1dr").is_err());
    }

    #[test]
    fn parses_spotify_embed_html_and_private_404() {
        let ok_html = r#"<html><body><script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"state":{"data":{"entity":{"name":"My Mix","trackList":[{"title":"BbY WOW","subtitle":"KAROL G,\u00a0Judeline","duration":225834},{"title":"晴天","subtitle":"周杰倫","duration":269000}]}}}}}}</script></body></html>"#;
        let res = SpotifyResource {
            kind: SpotifyResourceKind::Playlist,
            id: "37i9dQZF1DXcBWIGoYBM5M".into(),
        };
        let list = parse_spotify_embed_html(ok_html, &res).unwrap();
        assert_eq!(list.name, "My Mix");
        assert_eq!(list.tracks.len(), 2);
        assert_eq!(list.tracks[0].artist, "KAROL G, Judeline");
        assert_eq!(list.tracks[0].duration_secs, Some(225));
        assert_eq!(list.tracks[1].title, "晴天");
        assert!(!list.may_be_truncated);

        let err_html = r#"<html><body><script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"status":404,"title":"Page not found"}}}</script></body></html>"#;
        assert!(parse_spotify_embed_html(err_html, &res).is_err());
    }

    #[test]
    fn parses_exportify_csv_with_bom_quotes_and_cjk() {
        let csv = "\u{FEFF}Track URI,Track Name,Artist Name(s),Album Name,Duration (ms)\r\n\
spotify:track:1,\"Hello, World\",YOASOBI;Ayase,Single,213400\r\n\
spotify:track:2,晴天,周杰倫,葉惠美,269000\r\n\
spotify:track:3,\"Track \"\"Quoted\"\"\",Artist A,Album,3:45\r\n";

        let tracks = parse_csv_tracks(csv).unwrap();
        assert_eq!(tracks.len(), 3);
        assert_eq!(tracks[0].title, "Hello, World");
        assert_eq!(tracks[0].artist, "YOASOBI, Ayase");
        assert_eq!(tracks[0].duration_secs, Some(213));
        assert_eq!(tracks[1].title, "晴天");
        assert_eq!(tracks[1].artist, "周杰倫");
        assert_eq!(tracks[1].duration_secs, Some(269));
        assert_eq!(tracks[2].title, "Track \"Quoted\"");
        assert_eq!(tracks[2].duration_secs, Some(225));
    }

    #[test]
    fn smart_matcher_prefers_studio_over_cover_and_handles_chinese() {
        let seed = ExternalTrackSeed {
            title: "晴天".into(),
            artist: "周杰倫".into(),
            duration_secs: Some(269),
        };
        let cover = make_track("v1", "晴天 (翻唱 Cover)", "Some Singer", 268);
        let dj = make_track("v2", "晴天 DJ版 变速", "DJ Remix", 240);
        let studio = make_track("v3", "晴天", "周杰伦", 269); // Simplified vs Traditional

        let (best, _) = pick_best_candidate(&seed, &[cover, dj, studio]).unwrap();
        assert_eq!(best.id, "v3");
    }
}
