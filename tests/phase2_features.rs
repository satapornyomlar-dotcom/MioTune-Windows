use miotune_windows::core::importer::{
    ImportTarget, new_cancel_flag, run_external_seed_import, should_record_as_unmatched,
};
use miotune_windows::core::queue::{PrevAction, QueueState, RepeatMode};
use miotune_windows::core::spotify::{
    ExternalTrackSeed, is_spotify_input, parse_csv_tracks, pick_best_candidate, seed_dedup_key,
};
use miotune_windows::core::storage::{AppSettings, LocalStore};
use miotune_windows::core::{CompositeProvider, CoreError, Track};
use miotune_windows::platform::hotkeys::parse_hotkey_string;
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

fn sample_track(id: &str, title: &str, artist: &str, dur: i64) -> Track {
    Track {
        id: id.to_string(),
        title: title.to_string(),
        artist: artist.to_string(),
        artist_id: None,
        thumbnail: format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"),
        duration_secs: dur,
        plays: None,
        media_type: None,
    }
}

fn temp_test_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("miotune_p2_{tag}_{nanos}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn queue_repeat_modes_and_prev_threshold_work_correctly() {
    let tracks = vec![
        sample_track("t1", "One", "Artist", 200),
        sample_track("t2", "Two", "Artist", 210),
        sample_track("t3", "Three", "Artist", 220),
    ];

    let mut q = QueueState::with_seed(42);
    let first = q.set_queue(tracks, 0, Some("pl_1".into())).unwrap();
    assert_eq!(first.id, "t1");
    assert_eq!(q.active_playlist_id(), Some("pl_1"));
    assert_eq!(q.repeat_mode(), RepeatMode::Off);

    // Next advances sequentially; stops at end under RepeatMode::Off
    assert_eq!(q.next_track(true).unwrap().id, "t2");
    assert_eq!(q.next_track(false).unwrap().id, "t3");
    assert!(q.next_track(true).is_none());

    // Prev > 3.0s restarts current instead of skipping back
    assert_eq!(q.prev_track(12.5), PrevAction::RestartCurrent);
    // Prev <= 3.0s steps back to t2 -> t1
    assert_eq!(
        q.prev_track(1.2),
        PrevAction::PlayTrack(sample_track("t2", "Two", "Artist", 210))
    );
    assert_eq!(
        q.prev_track(0.5),
        PrevAction::PlayTrack(sample_track("t1", "One", "Artist", 200))
    );
    // At index 0 with RepeatMode::Off -> restarts current
    assert_eq!(q.prev_track(0.0), PrevAction::RestartCurrent);

    // Cycle to RepeatMode::All -> wraps at both ends
    assert_eq!(q.cycle_repeat(), RepeatMode::All);
    assert_eq!(
        q.prev_track(0.0),
        PrevAction::PlayTrack(sample_track("t3", "Three", "Artist", 220))
    );
    assert_eq!(q.next_track(true).unwrap().id, "t1");

    // Cycle to RepeatMode::One -> auto_advance repeats current, manual Next advances
    assert_eq!(q.cycle_repeat(), RepeatMode::One);
    assert_eq!(q.next_track(true).unwrap().id, "t1");
    assert_eq!(q.next_track(false).unwrap().id, "t2");

    // Cycle back to RepeatMode::Off
    assert_eq!(q.cycle_repeat(), RepeatMode::Off);
}

#[test]
fn queue_shuffle_preserves_current_and_play_next_clear_remove_behave() {
    let tracks: Vec<Track> = (1..=6)
        .map(|i| sample_track(&format!("id_{i}"), &format!("Track {i}"), "Band", 180))
        .collect();

    let mut q = QueueState::with_seed(1337);
    q.set_queue(tracks, 2, None); // current = id_3
    assert_eq!(q.current_track().unwrap().id, "id_3");

    // Enabling shuffle keeps current track anchored at order position 0
    assert!(q.toggle_shuffle());
    assert_eq!(q.current_order_pos(), Some(0));
    assert_eq!(q.current_track().unwrap().id, "id_3");
    let ids: HashSet<String> = q.ordered_items().into_iter().map(|(_, t)| t.id).collect();
    assert_eq!(ids.len(), 6);

    // Disabling shuffle restores sequential order while staying on id_3
    assert!(!q.toggle_shuffle());
    assert_eq!(q.current_track().unwrap().id, "id_3");
    assert_eq!(q.current_order_pos(), Some(2));

    // Play Next inserts right after current (position 3)
    q.play_next(sample_track("vip", "VIP Song", "Star", 190));
    assert_eq!(q.next_track(false).unwrap().id, "vip");
    assert_eq!(q.current_order_pos(), Some(3));

    // Removing currently playing slot is refused; removing an earlier slot adjusts cursor
    assert!(!q.remove_order_pos(3));
    assert!(q.remove_order_pos(0));
    assert_eq!(q.current_order_pos(), Some(2));
    assert_eq!(q.current_track().unwrap().id, "vip");

    // append_unique skips duplicates
    let before_len = q.len();
    q.append_unique(vec![
        sample_track("vip", "VIP Song", "Star", 190),
        sample_track("new_1", "Fresh", "Artist", 150),
    ]);
    assert_eq!(q.len(), before_len + 1);

    // clear_upcoming leaves only current track
    q.clear_upcoming();
    assert_eq!(q.len(), 1);
    assert_eq!(q.current_track().unwrap().id, "vip");
}

#[test]
fn hotkey_parser_validates_and_rejects_bad_shortcuts() {
    assert!(parse_hotkey_string("Alt+M").is_ok());
    assert!(parse_hotkey_string("alt+m").is_ok());
    assert!(parse_hotkey_string("Ctrl+Shift+F9").is_ok());
    assert!(parse_hotkey_string("Super+Space").is_ok());

    // Single key without modifier is rejected
    assert!(parse_hotkey_string("M").is_err());
    // Built-in media collision is rejected
    assert!(parse_hotkey_string("Ctrl+Alt+P").is_err());
    // Unsupported key is rejected
    assert!(parse_hotkey_string("Alt+NotAKey").is_err());
}

#[test]
fn local_store_rename_playlist_preserves_tracks_and_schema() {
    let dir = temp_test_dir("rename_pl");
    let store = LocalStore::new(dir.clone());
    let t1 = sample_track("abc123", "Night Drive", "Synth", 205);
    let (pl, _) = store.create_playlist("Old Name", Some(t1.clone())).unwrap();

    let updated = store.rename_playlist(&pl.id, "  Chill Vibes  ").unwrap();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].id, pl.id);
    assert_eq!(updated[0].name, "Chill Vibes");
    assert_eq!(updated[0].tracks, vec![t1]);

    // Empty name & nonexistent ID error cleanly
    assert!(store.rename_playlist(&pl.id, "   ").is_err());
    assert!(store.rename_playlist("missing_id", "New Name").is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn spotify_csv_parser_and_smart_matcher_handle_multilingual_and_variants() {
    assert!(is_spotify_input("https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M"));
    assert!(is_spotify_input("spotify:album:4aawyAB9vmqN3uQ7FjRGTy"));
    assert!(!is_spotify_input("https://music.youtube.com/playlist?list=PL12345"));

    let csv = "\u{feff}Track Name,Artist Name(s),Duration (ms)\n\
               \"晴天\",\"周杰伦\",269000\n\
               \"แสงสุดท้าย\",\"bodyslam\",295000\n\
               \"Bohemian Rhapsody, Remastered\",\"Queen\",354000\n";
    let seeds = parse_csv_tracks(csv).unwrap();
    assert_eq!(seeds.len(), 3);
    assert_eq!(seeds[0].title, "晴天");
    assert_eq!(seeds[0].artist, "周杰伦");
    assert_eq!(seeds[0].duration_secs, Some(269));
    assert_eq!(seeds[1].title, "แสงสุดท้าย");
    assert_eq!(seeds[2].title, "Bohemian Rhapsody, Remastered");

    // Smart Matcher must strongly prefer original over karaoke/cover variants
    let seed = ExternalTrackSeed {
        title: "Blinding Lights".into(),
        artist: "The Weeknd".into(),
        duration_secs: Some(200),
    };
    let cands = vec![
        sample_track("bad1", "Blinding Lights (Karaoke Cover)", "Random Channel", 205),
        sample_track("good", "Blinding Lights", "The Weeknd", 200),
    ];
    let (picked, score) = pick_best_candidate(&seed, &cands).unwrap();
    assert_eq!(picked.id, "good");
    assert!(score >= 55);

    assert_eq!(
        seed_dedup_key("Hello, World!", "Band A, Band B"),
        seed_dedup_key("  hello   world ", "band a")
    );
}

#[tokio::test]
async fn importer_dedup_and_cancellation_work_offline_without_network() {
    let dir = temp_test_dir("import_offline");
    let store = LocalStore::new(dir.clone());
    let provider = CompositeProvider::default();

    // Pre-populate a playlist with a track so re-importing the same seed skips it cleanly
    let existing = sample_track("yt_1", "Instant Crush", "Daft Punk", 337);
    store
        .merge_playlist_tracks("pl_test", "Favorites", std::slice::from_ref(&existing))
        .unwrap();

    let seeds = vec![
        ExternalTrackSeed {
            title: "Instant Crush".into(),
            artist: "Daft Punk".into(),
            duration_secs: Some(337),
        },
        ExternalTrackSeed {
            title: "Should Be Cancelled Before Matching".into(),
            artist: "Nobody".into(),
            duration_secs: Some(180),
        },
    ];

    // Pre-cancelled flag stops immediately after zero network calls
    let cancel = new_cancel_flag();
    cancel.store(true, Ordering::SeqCst);
    let mut progress_seen = 0usize;
    let res = run_external_seed_import(
        &provider,
        &store,
        "csv",
        ImportTarget::Playlist,
        Some("pl_test".into()),
        "Favorites".into(),
        seeds.clone(),
        false,
        &cancel,
        |_| progress_seen += 1,
    )
    .await
    .unwrap();
    assert!(res.cancelled);
    assert_eq!(res.matched_count, 0);
    assert!(progress_seen >= 2);

    // Re-importing ONLY already-present seeds skips them without any network search!
    let cancel2 = new_cancel_flag();
    let res2 = run_external_seed_import(
        &provider,
        &store,
        "csv",
        ImportTarget::Playlist,
        Some("pl_test".into()),
        "Favorites".into(),
        vec![seeds[0].clone()],
        false,
        &cancel2,
        |_| {},
    )
    .await
    .unwrap();
    assert!(!res2.cancelled);
    assert_eq!(res2.skipped_count, 1);
    assert_eq!(res2.matched_count, 0);
    assert!(res2.unmatched.is_empty());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rate_limit_errors_are_never_classified_as_unmatched() {
    let matched = Ok(Some(sample_track("t1", "Song", "Artist", 180)));
    assert!(!should_record_as_unmatched(&matched));

    let missing: Result<Option<Track>, CoreError> = Ok(None);
    assert!(should_record_as_unmatched(&missing));

    let other_err: Result<Option<Track>, CoreError> = Err(CoreError::Network("timeout".into()));
    assert!(should_record_as_unmatched(&other_err));

    let err_429: Result<Option<Track>, CoreError> =
        Err(CoreError::Network("HTTP 429 Too Many Requests".into()));
    assert!(
        !should_record_as_unmatched(&err_429),
        "429 rate-limited track must NOT be added to unmatched"
    );

    let err_rl: Result<Option<Track>, CoreError> =
        Err(CoreError::AllInstancesFailed("rate limit exceeded".into()));
    assert!(!should_record_as_unmatched(&err_rl));
}

#[test]
fn app_settings_persist_piped_instances_across_restarts() {
    let dir = temp_test_dir("app_settings");
    let store = LocalStore::new(dir.clone());
    assert_eq!(store.load_app_settings(), AppSettings::default());

    let custom = AppSettings {
        piped_instances: Some(vec![
            "https://pipedapi.kavin.rocks".to_string(),
            "https://api.piped.private.coffee".to_string(),
        ]),
        ..AppSettings::default()
    };
    store.save_app_settings(&custom).unwrap();

    let reloaded = LocalStore::new(dir.clone()).load_app_settings();
    assert_eq!(reloaded, custom);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn queue_source_smart_shuffle_and_filtered_autoplay_append() {
    use miotune_windows::core::queue::QueueSource;
    use std::collections::HashSet;

    assert!(QueueSource::Playlist.is_fixed_list());
    assert!(QueueSource::Liked.is_fixed_list());
    assert!(QueueSource::Album.is_fixed_list());
    assert!(!QueueSource::Songs.is_fixed_list());
    assert!(!QueueSource::Live.is_fixed_list());
    assert!(!QueueSource::Podcast.is_fixed_list());
    assert!(!QueueSource::Artist.is_fixed_list());

    let mut q = QueueState::with_seed(42);
    q.set_source(QueueSource::Songs);
    q.play_single(sample_track("seed", "Seed", "Artist", 200));
    assert_eq!(q.remaining_upcoming(), 0);

    // Smart shuffle keeps first 15 tracks within the first 15 positions and tail within tail
    let batch: Vec<Track> = (0..22)
        .map(|i| sample_track(&format!("id_{i}"), &format!("Song {i}"), "Artist", 180))
        .collect();
    let shuffled = q.smart_shuffle_tracks(batch.clone());
    assert_eq!(shuffled.len(), 22);
    let head_ids: HashSet<String> = shuffled[..15].iter().map(|t| t.id.clone()).collect();
    for i in 0..15 {
        assert!(head_ids.contains(&format!("id_{i}")));
    }

    // Filtered append excludes recent played IDs, duplicates, and respects max_upcoming cap
    let mut exclude = HashSet::new();
    exclude.insert("id_0".to_string());
    exclude.insert("id_1".to_string());
    let added = q.append_filtered(batch, &exclude, false, Some(5));
    assert_eq!(added, 5);
    assert_eq!(q.remaining_upcoming(), 5);
    let ids: Vec<String> = q
        .ordered_items()
        .into_iter()
        .map(|(_, t)| t.id)
        .collect();
    assert!(!ids.contains(&"id_0".to_string()));
    assert!(!ids.contains(&"id_1".to_string()));
}

#[tokio::test]
#[ignore = "live network check"]
async fn live_innertube_search_and_suggest_bts() {
    let provider = CompositeProvider::default();
    let suggestions = provider.innertube.suggest("bts").await;
    let resp = provider
        .search_rich_with_fallback("bts", miotune_windows::core::SearchMode::Songs)
        .await
        .expect("live search should succeed");
    println!(
        "suggestions={} top_artist={:?} artists={} songs={}",
        suggestions.len(),
        resp.top_artist.as_ref().map(|a| &a.name),
        resp.artists.len(),
        resp.songs.len()
    );
    assert!(!resp.songs.is_empty(), "expected non-empty songs for 'bts'");
}
