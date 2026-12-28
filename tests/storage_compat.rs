use miotune_windows::core::Track;
use miotune_windows::core::storage::{
    DEFAULT_OVERLAY_OPACITY, DEFAULT_OVERLAY_SHORTCUT, HistoryEntry, LocalStore, OverlayConfig,
    SavedPlaylist, load_overlay_config, normalize_and_validate_shortcut, save_overlay_config,
};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn fresh_temp_dir(label: &str) -> PathBuf {
    let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "miotune_test_{}_{}_{}",
        label,
        std::process::id(),
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn sample_track(id: &str, title: &str) -> Track {
    Track {
        id: id.to_string(),
        title: title.to_string(),
        artist: "YOASOBI".to_string(),
        artist_id: Some("UCvpredjG93ifbCP1Y77JyFA".to_string()),
        thumbnail: format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"),
        duration_secs: 213,
        plays: Some("520M plays".to_string()),
        media_type: None,
    }
}

#[test]
fn legacy_history_json_schema_is_100_percent_compatible() {
    let dir = fresh_temp_dir("history_schema");
    let legacy_json = r#"[
  {
    "track": {
      "id": "ZRtdQ81jPUQ",
      "title": "アイドル",
      "artist": "YOASOBI",
      "artistId": "UCvpredjG93ifbCP1Y77JyFA",
      "thumbnail": "https://lh3.googleusercontent.com/test",
      "durationSecs": 213,
      "plays": "520M plays"
    },
    "playCount": 7,
    "lastPlayedMs": 1735000000000
  }
]"#;
    fs::write(dir.join("history.json"), legacy_json).unwrap();

    let store = LocalStore::new(dir.clone());
    let top = store.get_top_tracks(10);
    assert_eq!(top.len(), 1);
    assert_eq!(top[0].id, "ZRtdQ81jPUQ");
    assert_eq!(top[0].title, "アイドル");
    assert_eq!(
        top[0].artist_id.as_deref(),
        Some("UCvpredjG93ifbCP1Y77JyFA")
    );
    assert_eq!(top[0].duration_secs, 213);
    assert_eq!(top[0].media_type, None);

    // Record another play and verify camelCase output schema & omission of None fields
    store.record_play(top[0].clone()).unwrap();
    let written = fs::read_to_string(dir.join("history.json")).unwrap();
    let parsed: Vec<serde_json::Value> = serde_json::from_str(&written).unwrap();
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0]["playCount"].as_u64(), Some(8));
    assert!(parsed[0]["lastPlayedMs"].as_u64().unwrap() > 1_735_000_000_000);
    assert_eq!(parsed[0]["track"]["durationSecs"].as_i64(), Some(213));
    assert!(parsed[0]["track"].get("mediaType").is_none());

    // Round-trip deserialize back into HistoryEntry
    let entries: Vec<HistoryEntry> = serde_json::from_str(&written).unwrap();
    assert_eq!(entries[0].play_count, 8);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn legacy_playlists_and_liked_json_schemas_are_compatible() {
    let dir = fresh_temp_dir("playlists_liked");
    let legacy_playlists = r#"[
  {
    "id": "pl_1700000000000",
    "name": "Late Night Drive",
    "tracks": [
      {
        "id": "abc12345678",
        "title": "คืนที่ดาวเต็มฟ้า",
        "artist": "ปราโมทย์ วิเลปะนะ",
        "thumbnail": "https://i.ytimg.com/vi/abc12345678/hqdefault.jpg",
        "durationSecs": 248
      }
    ]
  }
]"#;
    let legacy_liked = r#"[
  {
    "id": "def87654321",
    "title": "Lemon",
    "artist": "Kenshi Yonezu",
    "thumbnail": "https://i.ytimg.com/vi/def87654321/hqdefault.jpg",
    "durationSecs": 256,
    "mediaType": "live"
  }
]"#;

    fs::write(dir.join("playlists.json"), legacy_playlists).unwrap();
    fs::write(dir.join("liked.json"), legacy_liked).unwrap();

    let store = LocalStore::new(dir.clone());
    let playlists = store.list_playlists();
    assert_eq!(playlists.len(), 1);
    assert_eq!(playlists[0].name, "Late Night Drive");
    assert_eq!(playlists[0].tracks[0].title, "คืนที่ดาวเต็มฟ้า");

    // Merge duplicate + new track
    let dup = playlists[0].tracks[0].clone();
    let fresh = sample_track("new00000001", "Idol");
    let (merged, all_pl) = store
        .merge_playlist_tracks("pl_1700000000000", "Late Night Drive", &[dup, fresh.clone()])
        .unwrap();
    assert_eq!(merged.tracks.len(), 2);
    assert_eq!(all_pl.len(), 1);

    // Check serialized JSON stays camelCase compatible
    let raw_pl = fs::read_to_string(dir.join("playlists.json")).unwrap();
    let reparsed: Vec<SavedPlaylist> = serde_json::from_str(&raw_pl).unwrap();
    assert_eq!(reparsed[0].tracks.len(), 2);

    // Liked songs compatibility & toggle
    let liked = store.list_liked();
    assert_eq!(liked.len(), 1);
    assert_eq!(liked[0].media_type.as_deref(), Some("live"));
    let (now_liked, liked_after) = store.toggle_like(fresh).unwrap();
    assert!(now_liked);
    assert_eq!(liked_after.len(), 2);
    let (added, liked_bulk) = store.add_liked_bulk(&liked_after).unwrap();
    assert_eq!(added, 0);
    assert_eq!(liked_bulk.len(), 2);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn legacy_overlay_config_json_compat_and_clamping() {
    let dir = fresh_temp_dir("overlay_config");

    // Legacy overlay_config.json without `opacity` field must default opacity to 92
    let old_json = r#"{
  "enabled": true,
  "shortcut": "Alt+M",
  "x": 120,
  "y": 48
}"#;
    fs::write(dir.join("overlay_config.json"), old_json).unwrap();
    let loaded = load_overlay_config(&dir);
    assert!(loaded.enabled);
    assert_eq!(loaded.shortcut, DEFAULT_OVERLAY_SHORTCUT);
    assert_eq!(loaded.opacity, DEFAULT_OVERLAY_OPACITY);
    assert_eq!(loaded.x, Some(120));
    assert_eq!(loaded.y, Some(48));

    // Out-of-range opacity and blank shortcut must clamp / recover gracefully
    let extreme_json = r#"{
  "enabled": false,
  "shortcut": "   ",
  "opacity": 5,
  "x": null,
  "y": null
}"#;
    fs::write(dir.join("overlay_config.json"), extreme_json).unwrap();
    let clamped = load_overlay_config(&dir);
    assert!(!clamped.enabled);
    assert_eq!(clamped.shortcut, DEFAULT_OVERLAY_SHORTCUT);
    assert_eq!(clamped.opacity, 25);

    // Save and verify exact field names
    let cfg = OverlayConfig {
        enabled: true,
        shortcut: "Ctrl+Shift+M".to_string(),
        opacity: 85,
        x: Some(300),
        y: Some(200),
    };
    save_overlay_config(&dir, &cfg).unwrap();
    let saved_raw = fs::read_to_string(dir.join("overlay_config.json")).unwrap();
    let v: serde_json::Value = serde_json::from_str(&saved_raw).unwrap();
    assert_eq!(v["enabled"].as_bool(), Some(true));
    assert_eq!(v["shortcut"].as_str(), Some("Ctrl+Shift+M"));
    assert_eq!(v["opacity"].as_u64(), Some(85));
    assert_eq!(v["x"].as_i64(), Some(300));
    assert_eq!(v["y"].as_i64(), Some(200));

    // Shortcut validator checks
    assert_eq!(normalize_and_validate_shortcut("alt + m").unwrap(), "Alt+M");
    assert!(normalize_and_validate_shortcut("M").is_err());
    assert!(normalize_and_validate_shortcut("Ctrl+Alt+P").is_err());

    let _ = fs::remove_dir_all(&dir);
}
