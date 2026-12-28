use miotune_windows::audio::{
    AudioProcessor, BiquadCoeffs, BiquadEqProcessor, DspPipeline, EqConfig, EqHandle, EqPreset,
    resolve_effective_bitrate, soft_clip_sample,
};
use miotune_windows::core::queue::QueueState;
use miotune_windows::core::storage::{AppSettings, LocalStore};
use miotune_windows::core::updater::{
    check_github_release_from, download_update_with_progress, is_allowed_update_url,
    is_newer_version, parse_semver,
};
use miotune_windows::core::{BitrateQuality, Track};
use std::f32::consts::TAU;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn make_track(id: &str, media_type: Option<&str>) -> Track {
    Track {
        id: id.to_string(),
        title: format!("Title {id}"),
        artist: "Artist".to_string(),
        artist_id: Some("UC12345".to_string()),
        thumbnail: format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"),
        duration_secs: 240,
        plays: None,
        media_type: media_type.map(ToString::to_string),
    }
}

fn temp_test_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("miotune_p3_{tag}_{nanos}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn biquad_frequency_responses_match_acoustic_targets() {
    let sr = 48_000.0;

    // Low-shelf +3 dB at 120 Hz: boosts 40 Hz (~+3 dB), flat at 10 kHz (~0 dB)
    let bass = BiquadCoeffs::low_shelf(sr, 120.0, 3.0);
    let bass_low_db = 20.0 * bass.magnitude_at(sr, 40.0).log10();
    let bass_high_db = 20.0 * bass.magnitude_at(sr, 10_000.0).log10();
    assert!((bass_low_db - 2.9).abs() < 0.35, "bass_low_db={bass_low_db}");
    assert!(bass_high_db.abs() < 0.05, "bass_high_db={bass_high_db}");

    // Peaking +2 dB at 1800 Hz (Q=0.9): boosts 1800 Hz by +2 dB, near-flat at extremes
    let mid = BiquadCoeffs::peaking(sr, 1_800.0, 0.9, 2.0);
    let mid_center_db = 20.0 * mid.magnitude_at(sr, 1_800.0).log10();
    let mid_low_db = 20.0 * mid.magnitude_at(sr, 40.0).log10();
    assert!((mid_center_db - 2.0).abs() < 0.05, "mid_center_db={mid_center_db}");
    assert!(mid_low_db.abs() < 0.1, "mid_low_db={mid_low_db}");

    // High-shelf +3 dB at 6500 Hz: boosts 15 kHz (~+3 dB), flat at 100 Hz
    let treble = BiquadCoeffs::high_shelf(sr, 6_500.0, 3.0);
    let treble_high_db = 20.0 * treble.magnitude_at(sr, 15_000.0).log10();
    let treble_low_db = 20.0 * treble.magnitude_at(sr, 100.0).log10();
    assert!((treble_high_db - 2.85).abs() < 0.35, "treble_high_db={treble_high_db}");
    assert!(treble_low_db.abs() < 0.05, "treble_low_db={treble_low_db}");

    // High-pass 55 Hz (Car Mode): attenuates 15 Hz significantly, passes 1 kHz flat
    let hp = BiquadCoeffs::highpass(sr, 55.0, std::f64::consts::FRAC_1_SQRT_2);
    let hp_sub_db = 20.0 * hp.magnitude_at(sr, 15.0).log10();
    let hp_pass_db = 20.0 * hp.magnitude_at(sr, 1_000.0).log10();
    assert!(hp_sub_db < -18.0, "hp_sub_db={hp_sub_db}");
    assert!(hp_pass_db.abs() < 0.05, "hp_pass_db={hp_pass_db}");
}

#[test]
fn biquad_eq_processor_bypass_live_switching_and_nan_safety() {
    // 1. Off preset must be exact bit-for-bit bypass
    let handle = EqHandle::new(EqConfig::from_preset(EqPreset::Off));
    let mut eq = BiquadEqProcessor::new(handle.clone());
    eq.configure(48_000, 2);

    let orig: Vec<f32> = (0..512)
        .map(|i| (i as f32 * 0.13).sin() * 0.5)
        .collect();
    let mut buf = orig.clone();
    eq.process(&mut buf);
    assert_eq!(buf, orig, "Off preset must not alter samples");

    // 2. Live preset switching through Warm -> Clear -> Car -> Custom -> Off produces zero NaN/Inf
    let mut pipeline = DspPipeline::new(48_000, 2);
    pipeline.push_processor(Box::new(BiquadEqProcessor::new(handle.clone())));

    let presets = [
        EqConfig::from_preset(EqPreset::Warm),
        EqConfig::from_preset(EqPreset::Clear),
        EqConfig::from_preset(EqPreset::Car),
        EqConfig {
            preset: EqPreset::Custom,
            bass_db: 6.0,
            mid_db: -4.0,
            treble_db: 6.0,
            anti_clip: true,
        },
        EqConfig::from_preset(EqPreset::Off),
    ];

    for (step, cfg) in presets.iter().enumerate() {
        handle.set(cfg.clone());
        let mut block = Vec::with_capacity(1024);
        for f in 0..512 {
            let t = ((step * 512 + f) as f32) / 48_000.0;
            let s = 0.6 * (TAU * 80.0 * t).sin() + 0.4 * (TAU * 8_000.0 * t).sin();
            block.push(s);
            block.push(s);
        }
        pipeline.process(&mut block);
        for &s in &block {
            assert!(s.is_finite(), "non-finite sample after preset {:?}", cfg.preset);
            assert!(s.abs() <= 1.0, "out-of-range sample {s}");
        }
    }

    // 3. Reconfigure across sample rates & feed NaN/Inf inputs safely
    handle.set(EqConfig::from_preset(EqPreset::Warm));
    for sr in [44_100, 48_000, 22_050] {
        pipeline.configure(sr, 2);
        let mut poisoned = vec![f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.5, -0.5, 0.2];
        pipeline.process(&mut poisoned);
        assert!(poisoned.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }

    // 4. Soft-clipper stays linear below knee and compresses extreme peaks smoothly
    assert!((soft_clip_sample(0.5) - 0.5).abs() < 1e-12);
    assert!((soft_clip_sample(-0.5) + 0.5).abs() < 1e-12);
    let peak = soft_clip_sample(10.0);
    assert!(peak > 0.90 && peak <= 0.98, "peak={peak}");
    let neg_peak = soft_clip_sample(-10.0);
    assert!((-0.98..-0.90).contains(&neg_peak), "neg_peak={neg_peak}");
}

#[test]
fn podcast_auto_low_bitrate_and_restore_work() {
    let podcast = make_track("pod_1", Some("podcast"));
    let song = make_track("song_1", None);
    let live = make_track("live_1", Some("live"));

    assert_eq!(
        resolve_effective_bitrate(BitrateQuality::Normal, &podcast),
        BitrateQuality::Low
    );
    assert_eq!(
        resolve_effective_bitrate(BitrateQuality::Normal, &song),
        BitrateQuality::Normal
    );
    assert_eq!(
        resolve_effective_bitrate(BitrateQuality::Normal, &live),
        BitrateQuality::Normal
    );
    assert_eq!(
        resolve_effective_bitrate(BitrateQuality::Low, &song),
        BitrateQuality::Low
    );
}

#[test]
fn radio_queue_replace_upcoming_keeps_current_track_uninterrupted() {
    let mut q = QueueState::with_seed(99);
    let seed = make_track("seed", None);
    q.set_queue(
        vec![seed.clone(), make_track("old1", None), make_track("old2", None)],
        0,
        None,
    );
    assert_eq!(q.current_track().unwrap().id, "seed");

    // Switching Radio chip replaces upcoming tracks while preserving current track + deduplicating
    q.replace_upcoming(vec![
        seed,
        make_track("chip_a", None),
        make_track("chip_b", None),
    ]);
    assert_eq!(q.current_track().unwrap().id, "seed");
    assert_eq!(q.current_order_pos(), Some(0));
    let ids: Vec<String> = q.ordered_items().into_iter().map(|(_, t)| t.id).collect();
    assert_eq!(ids, vec!["seed", "chip_a", "chip_b"]);
}

#[test]
fn updater_semver_comparison_handles_stable_and_prerelease() {
    assert_eq!(parse_semver("v1.2.3"), (1, 2, 3, false));
    assert_eq!(parse_semver("0.2.0-beta.1"), (0, 2, 0, true));

    assert!(is_newer_version("0.1.0", "0.2.0"));
    assert!(is_newer_version("0.1.0", "v0.1.1"));
    assert!(is_newer_version("0.2.0-beta.1", "0.2.0"));
    assert!(!is_newer_version("0.2.0", "0.2.0-beta.1"));
    assert!(!is_newer_version("0.2.0", "0.2.0"));
    assert!(!is_newer_version("1.0.0", "0.9.9"));
}

#[test]
fn updater_url_validator_blocks_spoofed_localhost_and_unsafe_schemes() {
    assert!(is_allowed_update_url(
        "https://github.com/satapornyomlar-dotcom/MioTune-Windows/releases/download/v0.2.0/setup.exe"
    ));
    assert!(is_allowed_update_url("http://127.0.0.1:8080/setup.exe"));
    assert!(is_allowed_update_url("http://127.0.0.1/setup.exe"));

    // Lookalike localhost domain and non-HTTPS schemes must be strictly rejected
    assert!(!is_allowed_update_url("http://127.0.0.1.evil.com/setup.exe"));
    assert!(!is_allowed_update_url("http://example.com/setup.exe"));
    assert!(!is_allowed_update_url("file:///C:/Windows/System32/calc.exe"));
    assert!(!is_allowed_update_url("javascript:alert(1)"));
    assert!(!is_allowed_update_url(""));
}

#[tokio::test]
async fn updater_checks_release_json_and_validates_downloaded_executable() {
    let dir = temp_test_dir("updater");

    // Start a tiny local HTTP mock server serving release JSON, a valid PE .exe, and a bad HTML file
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        for _ in 0..3 {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut req_buf = [0u8; 2048];
            let n = sock.read(&mut req_buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&req_buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");

            if path == "/releases/latest" {
                let body = format!(
                    r#"{{
                        "tag_name": "v0.9.0",
                        "html_url": "https://github.com/example/MioTune-Windows/releases/tag/v0.9.0",
                        "body": "Phase 3 Native Release",
                        "assets": [
                            {{
                                "name": "MioTune-Windows-v0.9.0-x64-portable.zip",
                                "browser_download_url": "http://127.0.0.1:{}/portable.zip"
                            }},
                            {{
                                "name": "MioTune-Windows-v0.9.0-x64-Setup.exe",
                                "browser_download_url": "http://127.0.0.1:{}/setup.exe"
                            }}
                        ]
                    }}"#,
                    addr.port(),
                    addr.port()
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            } else if path == "/setup.exe" {
                let mut payload = vec![0u8; 2048];
                payload[0] = b'M';
                payload[1] = b'Z';
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(&payload).await;
            } else {
                let body = b"<html>404 not a real exe</html>".repeat(60);
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            }
        }
    });

    // 1. Check release JSON parsing & Windows Setup.exe preference
    let info = check_github_release_from(
        &format!("http://127.0.0.1:{}/releases/latest", addr.port()),
        "0.1.0",
    )
    .await
    .unwrap();
    assert!(info.has_update);
    assert_eq!(info.latest_version, "0.9.0");
    assert_eq!(
        info.asset_name.as_deref(),
        Some("MioTune-Windows-v0.9.0-x64-Setup.exe")
    );

    // 2. Download valid PE .exe with streaming progress
    let mut last_pct = 0u8;
    let dl_path = download_update_with_progress(
        info.download_url.as_deref().unwrap(),
        info.asset_name.as_deref(),
        &dir,
        |p| last_pct = p.percent,
    )
    .await
    .unwrap();
    assert_eq!(last_pct, 100);
    assert!(dl_path.is_file());

    // 3. Corrupt/HTML response fails PE magic validation cleanly
    let bad = download_update_with_progress(
        &format!("http://127.0.0.1:{}/bad.exe", addr.port()),
        Some("bad.exe"),
        &dir,
        |_| {},
    )
    .await;
    assert!(bad.is_err());
    assert!(!dir.join("bad.exe").exists());
    assert!(!dir.join("bad.exe.part").exists());

    let _ = server.await;
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn settings_json_is_backward_compatible_and_persists_eq_and_bitrate() {
    let dir = temp_test_dir("settings_eq");
    // Simulate older Phase 2 settings.json without eq or preferredBitrate
    fs::write(
        dir.join("settings.json"),
        r#"{"pipedInstances":["https://pipedapi.kavin.rocks"]}"#,
    )
    .unwrap();

    let store = LocalStore::new(dir.clone());
    let loaded = store.load_app_settings();
    assert_eq!(loaded.eq, EqConfig::default());
    assert_eq!(loaded.preferred_bitrate, BitrateQuality::Normal);
    assert_eq!(loaded.cache_limit_mb, 200);
    assert_eq!(loaded.piped_instances.as_ref().unwrap().len(), 1);

    // Save Phase 3 custom EQ + Low bitrate + 1 GB cache limit + window state and reload
    let updated = AppSettings {
        piped_instances: loaded.piped_instances,
        eq: EqConfig {
            preset: EqPreset::Custom,
            bass_db: 3.5,
            mid_db: -1.5,
            treble_db: 2.0,
            anti_clip: true,
        },
        preferred_bitrate: BitrateQuality::Low,
        cache_limit_mb: 1024,
        window: Some(miotune_windows::core::storage::WindowState {
            x: Some(120.0),
            y: Some(80.0),
            width: 1280.0,
            height: 800.0,
            maximized: true,
        }),
        last_view: Some("liked".to_string()),
        show_queue_drawer: true,
    };
    store.save_app_settings(&updated).unwrap();

    let reloaded = LocalStore::new(dir.clone()).load_app_settings();
    assert_eq!(reloaded, updated);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rolling_cache_updates_limit_and_detects_cached_audio_file() {
    use miotune_windows::core::cache::RollingCache;

    let dir = temp_test_dir("rolling_cache_limit");
    let cache = RollingCache::new(dir.clone(), 200 * 1024 * 1024);
    assert_eq!(cache.max_bytes(), 200 * 1024 * 1024);

    // Resize live to 500 MB and 1 GB
    let s500 = cache.set_max_bytes(500 * 1024 * 1024);
    assert_eq!(s500.max_bytes, 500 * 1024 * 1024);
    let s1g = cache.set_max_bytes(1024 * 1024 * 1024);
    assert_eq!(s1g.max_bytes, 1024 * 1024 * 1024);

    // Write a fake valid-header Ogg/Opus cached file (> 4 KB)
    let key = RollingCache::make_key("dQw4w9WgXcQ", BitrateQuality::Normal);
    let mut payload = vec![0u8; 8192];
    payload[0..4].copy_from_slice(b"OggS");
    fs::write(dir.join(format!("{key}.audio")), &payload).unwrap();

    let found = cache.cached_audio_file("dQw4w9WgXcQ", BitrateQuality::Normal);
    assert!(found.is_some());
    let (_, mime) = found.unwrap();
    assert_eq!(mime, "audio/ogg");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn playback_session_and_queue_snapshot_roundtrip_preserves_track_time_volume_and_playlist() {
    use miotune_windows::core::queue::{QueueSource, RepeatMode};
    use miotune_windows::core::storage::PlaybackSession;

    let dir = temp_test_dir("session_roundtrip");
    let store = LocalStore::new(dir.clone());
    assert!(store.load_session().is_none());

    let tracks = vec![
        make_track("a1", None),
        make_track("a2", None),
        make_track("a3", None),
    ];
    let mut q = QueueState::with_seed(99);
    q.set_source(QueueSource::Playlist);
    q.set_queue(tracks.clone(), 1, Some("pl_fav".to_string()));
    q.cycle_repeat(); // RepeatMode::All

    let session = PlaybackSession {
        track: Some(tracks[1].clone()),
        position_secs: 94.5,
        volume: 0.42,
        queue: q.snapshot_capped(100),
        recent_played_ids: vec!["a1".to_string(), "a2".to_string()],
    };
    store.save_session(&session).unwrap();

    let loaded = store.load_session().expect("session should reload");
    assert_eq!(loaded.track.as_ref().map(|t| t.id.as_str()), Some("a2"));
    assert!((loaded.position_secs - 94.5).abs() < 1e-6);
    assert!((loaded.volume - 0.42).abs() < 1e-6);
    assert_eq!(loaded.recent_played_ids, vec!["a1", "a2"]);

    let mut q2 = QueueState::new();
    q2.restore_snapshot(loaded.queue);
    assert_eq!(q2.active_playlist_id(), Some("pl_fav"));
    assert_eq!(q2.source(), QueueSource::Playlist);
    assert_eq!(q2.repeat_mode(), RepeatMode::All);
    assert_eq!(q2.current_track().map(|t| t.id.as_str()), Some("a2"));

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
#[ignore = "live network check"]
async fn live_ytm_home_catalog_returns_shelves_and_trending() {
    let provider = miotune_windows::core::CompositeProvider::default();
    let catalog = provider.innertube.get_home_catalog().await;
    println!(
        "shelves={} trending={}",
        catalog.shelves.len(),
        catalog.trending.len()
    );
    for s in &catalog.shelves {
        println!("  [{}] {} ({} items)", s.strapline, s.title, s.items.len());
    }
    assert!(!catalog.shelves.is_empty(), "expected curated YTM Home shelves");
}
