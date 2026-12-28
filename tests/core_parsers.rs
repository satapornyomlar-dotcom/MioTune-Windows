use miotune_windows::core::cache::{
    LONG_TRACK_DURATION_SECS, LONG_TRACK_SIZE_BYTES, RollingCache,
};
use miotune_windows::core::piped::{
    PipedAudioStream, extract_video_id, normalize_instances, select_best_audio_stream,
};
use miotune_windows::core::{BitrateQuality, extract_playlist_id};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static CACHE_SEQ: AtomicU64 = AtomicU64::new(0);

fn fresh_cache_dir(label: &str) -> PathBuf {
    let n = CACHE_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "miotune_cache_test_{}_{}_{}",
        label,
        std::process::id(),
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn playlist_and_video_id_extractors() {
    assert_eq!(
        extract_playlist_id("https://music.youtube.com/playlist?list=PL12345_abc&si=xyz").as_deref(),
        Some("PL12345_abc")
    );
    assert_eq!(
        extract_playlist_id("OLAK5uy_exampleId").as_deref(),
        Some("OLAK5uy_exampleId")
    );
    assert_eq!(extract_playlist_id("   "), None);
    assert_eq!(extract_playlist_id("https://example.com/no-list"), None);

    assert_eq!(
        extract_video_id("/watch?v=dQw4w9WgXcQ&t=42").as_deref(),
        Some("dQw4w9WgXcQ")
    );
    assert_eq!(
        extract_video_id("dQw4w9WgXcQ").as_deref(),
        Some("dQw4w9WgXcQ")
    );
    assert_eq!(extract_video_id(""), None);
}

#[test]
fn piped_bitrate_selection_prefers_low_vs_normal_and_opus() {
    let streams = vec![
        PipedAudioStream {
            url: "https://cdn.example/m4a_48".into(),
            format: "M4A".into(),
            quality: "48 kbps".into(),
            mime_type: "audio/mp4".into(),
            codec: "mp4a.40.5".into(),
            bitrate: 48_000,
        },
        PipedAudioStream {
            url: "https://cdn.example/opus_56".into(),
            format: "WEBMA_OPUS".into(),
            quality: "56 kbps".into(),
            mime_type: "audio/webm".into(),
            codec: "opus".into(),
            bitrate: 56_000,
        },
        PipedAudioStream {
            url: "https://cdn.example/m4a_128".into(),
            format: "M4A".into(),
            quality: "128 kbps".into(),
            mime_type: "audio/mp4".into(),
            codec: "mp4a.40.2".into(),
            bitrate: 128_000,
        },
        PipedAudioStream {
            url: "https://cdn.example/opus_128".into(),
            format: "WEBMA_OPUS".into(),
            quality: "128 kbps".into(),
            mime_type: "audio/webm".into(),
            codec: "opus".into(),
            bitrate: 128_000,
        },
        PipedAudioStream {
            url: "   ".into(),
            format: "WEBMA_OPUS".into(),
            quality: "128 kbps".into(),
            mime_type: "audio/webm".into(),
            codec: "opus".into(),
            bitrate: 128_000,
        },
    ];

    let low = select_best_audio_stream(&streams, BitrateQuality::Low).unwrap();
    assert_eq!(low.url, "https://cdn.example/opus_56");
    assert_eq!(low.bitrate, 56_000);

    let normal = select_best_audio_stream(&streams, BitrateQuality::Normal).unwrap();
    assert_eq!(normal.url, "https://cdn.example/opus_128");
    assert_eq!(normal.bitrate, 128_000);

    // Empty list returns None
    assert!(select_best_audio_stream(&[], BitrateQuality::Normal).is_none());
}

#[test]
fn piped_instance_normalization_filters_invalid_urls() {
    let cleaned = normalize_instances(vec![
        " https://piped.example/ ".into(),
        "ftp://bad.example".into(),
        "not-a-url".into(),
        "http://127.0.0.1:8080///".into(),
    ]);
    assert_eq!(
        cleaned,
        vec![
            "https://piped.example".to_string(),
            "http://127.0.0.1:8080".to_string()
        ]
    );
}

#[test]
fn rolling_cache_helpers_and_key_sanitization() {
    assert_eq!(
        RollingCache::make_key("../evil/id?x=1", BitrateQuality::Low),
        "evilidx1_low"
    );
    assert_eq!(
        RollingCache::make_key("abc-123_XYZ", BitrateQuality::Normal),
        "abc-123_XYZ_normal"
    );

    assert!(!RollingCache::is_long_track(180, Some(3 * 1024 * 1024)));
    assert!(RollingCache::is_long_track(
        LONG_TRACK_DURATION_SECS + 1,
        Some(1024)
    ));
    assert!(RollingCache::is_long_track(
        180,
        Some(LONG_TRACK_SIZE_BYTES + 1)
    ));

    let dir = fresh_cache_dir("cleanup");
    // Stale .part and .tmp files should be cleaned on startup
    fs::write(dir.join("stale.part"), b"partial").unwrap();
    fs::write(dir.join("stale.tmp"), b"temp").unwrap();
    fs::write(dir.join("good_normal.audio"), b"12345678").unwrap();

    let cache = RollingCache::new(dir.clone(), 1024 * 1024);
    assert!(!dir.join("stale.part").exists());
    assert!(!dir.join("stale.tmp").exists());
    let stats = cache.stats();
    assert_eq!(stats.file_count, 1);
    assert_eq!(stats.total_bytes, 8);

    let cleared = cache.clear();
    assert_eq!(cleared.file_count, 0);
    assert_eq!(cleared.total_bytes, 0);

    let _ = fs::remove_dir_all(&dir);
}
