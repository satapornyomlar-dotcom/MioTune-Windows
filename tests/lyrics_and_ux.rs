use miotune_windows::audio::PlaybackStatus;
use miotune_windows::core::Track;
use miotune_windows::core::lyrics::{
    active_lyric_index, clean_artist_for_lyrics, clean_title_for_lyrics, parse_lrc,
    parse_plain_lyrics,
};
use miotune_windows::ui::{
    TrackSortMode, filter_and_sort_track_indices, format_total_duration_human, format_window_title,
    select_mosaic_covers,
};

fn sample_track(id: &str, title: &str, artist: &str, duration_secs: i64, thumb: &str) -> Track {
    Track {
        id: id.to_string(),
        title: title.to_string(),
        artist: artist.to_string(),
        artist_id: None,
        thumbnail: thumb.to_string(),
        duration_secs,
        plays: None,
        media_type: None,
    }
}

#[test]
fn lrc_parser_handles_timestamps_multi_tags_offset_and_binary_search() {
    let lrc = r#"
[ti:i wonder...]
[ar:j-hope]
[offset:500]
[00:10.50]First line here
[00:15.000][01:02.50]Repeated chorus
[00:20.00]
[00:21.00]
[00:25.00]Second verse
"#;
    let lines = parse_lrc(lrc);
    // Offset +500ms shifts timestamps earlier by 0.5s:
    // 10.0s, 14.5s, 19.5s (♪), 24.5s, 62.0s
    assert_eq!(lines.len(), 5);
    assert_eq!(lines[0].text, "First line here");
    assert!((lines[0].time_secs.unwrap() - 10.0).abs() < 1e-3);
    assert_eq!(lines[1].text, "Repeated chorus");
    assert!((lines[1].time_secs.unwrap() - 14.5).abs() < 1e-3);
    assert_eq!(lines[2].text, "♪");
    assert_eq!(lines[3].text, "Second verse");
    assert_eq!(lines[4].text, "Repeated chorus");
    assert!((lines[4].time_secs.unwrap() - 62.0).abs() < 1e-3);

    // Active line index lookup (accounts for +0.18s visual lead)
    assert_eq!(active_lyric_index(&lines, 0.0), None);
    assert_eq!(active_lyric_index(&lines, 9.5), None);
    assert_eq!(active_lyric_index(&lines, 10.0), Some(0));
    assert_eq!(active_lyric_index(&lines, 14.4), Some(1));
    assert_eq!(active_lyric_index(&lines, 25.0), Some(3));
    assert_eq!(active_lyric_index(&lines, 99.0), Some(4));
    assert_eq!(active_lyric_index(&lines, f64::NAN), None);
}

#[test]
fn plain_lyrics_and_title_artist_cleaners_handle_ytm_noise_and_multilingual() {
    assert_eq!(clean_artist_for_lyrics("j-hope - Topic"), "j-hope");
    assert_eq!(clean_artist_for_lyrics("Charlie Puth VEVO"), "Charlie Puth");
    assert_eq!(
        clean_title_for_lyrics("i wonder... (feat. Jung Kook) [Official Audio]", false),
        "i wonder... (feat. Jung Kook)"
    );
    assert_eq!(
        clean_title_for_lyrics("i wonder... (feat. Jung Kook) [Official Video]", true),
        "i wonder..."
    );

    let plain = "\n\nบรรทัดที่หนึ่ง\n\n\nบรรทัดที่สอง\n아이유\n\n";
    let lines = parse_plain_lyrics(plain);
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[0].text, "บรรทัดที่หนึ่ง");
    assert_eq!(lines[1].text, "");
    assert_eq!(lines[2].text, "บรรทัดที่สอง");
    assert_eq!(lines[3].text, "아이유");
}

#[test]
fn playlist_filter_and_sort_indices_preserve_accuracy_and_unicode() {
    let tracks = vec![
        sample_track("1", "Standing Next to You", "정국 (Jung Kook)", 207, "t1"),
        sample_track("2", "i wonder... (feat. Jung Kook)", "j-hope", 164, "t2"),
        sample_track("3", "Dracula", "Tame Impala", 210, "t3"),
        sample_track("4", "3D (feat. Jack Harlow)", "Jung Kook", 202, "t4"),
        sample_track("5", "แสงสุดท้าย", "Bodyslam", 285, "t5"),
    ];

    // Custom order with empty filter
    assert_eq!(
        filter_and_sort_track_indices(&tracks, "", TrackSortMode::Custom),
        vec![0, 1, 2, 3, 4]
    );

    // Case-insensitive match across BOTH title and artist
    let jk = filter_and_sort_track_indices(&tracks, "jung kook", TrackSortMode::Custom);
    assert_eq!(jk, vec![0, 1, 3]);

    // Thai substring match
    assert_eq!(
        filter_and_sort_track_indices(&tracks, "แสง", TrackSortMode::Custom),
        vec![4]
    );

    // Sort by Title A-Z
    let by_title = filter_and_sort_track_indices(&tracks, "", TrackSortMode::TitleAsc);
    assert_eq!(by_title, vec![3, 2, 1, 0, 4]);

    // Sort by Duration ascending
    let by_dur = filter_and_sort_track_indices(&tracks, "", TrackSortMode::DurationAsc);
    assert_eq!(by_dur, vec![1, 3, 0, 2, 4]);

    // Sort by Artist ascending on filtered subset
    let jk_artist = filter_and_sort_track_indices(&tracks, "jung kook", TrackSortMode::ArtistAsc);
    assert_eq!(jk_artist, vec![1, 3, 0]); // "j-hope" < "jung kook" < "정국 (jung kook)"

    // Non-matching query returns empty safely
    assert!(filter_and_sort_track_indices(&tracks, "no-such-track-xyz", TrackSortMode::Custom).is_empty());
}

#[test]
fn mosaic_cover_selector_deduplicates_and_formats_duration_and_window_title() {
    let tracks = vec![
        sample_track("a1", "Song A", "Artist A", 200, "https://img/same.jpg"),
        sample_track("a2", "Song B", "Artist A", 200, "https://img/same.jpg"), // duplicate thumb
        sample_track("a3", "Song C", "Artist B", 180, "https://img/c.jpg"),
        sample_track("a4", "Song D", "Artist C", 240, ""), // falls back to hqdefault.jpg via id
        sample_track("a5", "Song E", "Artist D", 180, "https://img/e.jpg"),
        sample_track("a6", "Song F", "Artist E", 180, "https://img/f.jpg"),
    ];

    let mosaic = select_mosaic_covers(&tracks);
    assert_eq!(mosaic.len(), 4);
    assert_eq!(mosaic[0].0, "https://img/same.jpg");
    assert_eq!(mosaic[1].0, "https://img/c.jpg");
    assert_eq!(mosaic[2].1.as_deref(), Some("https://i.ytimg.com/vi/a4/hqdefault.jpg"));
    assert_eq!(mosaic[3].0, "https://img/e.jpg");

    // Human-readable total duration
    assert_eq!(format_total_duration_human(&[]), "");
    assert_eq!(
        format_total_duration_human(&[sample_track("s", "Short", "A", 45, "")]),
        "1 min"
    );
    assert_eq!(
        format_total_duration_human(&[sample_track("s", "Tiny", "A", 20, "")]),
        "20 sec"
    );
    assert_eq!(
        format_total_duration_human(&[
            sample_track("1", "A", "X", 3600, ""),
            sample_track("2", "B", "X", 2040, ""),
        ]),
        "1 hr 34 min"
    );

    // Dynamic window title
    let t = sample_track("SeZouxOauPw", "i wonder...", "j-hope", 164, "");
    assert_eq!(format_window_title(None, &PlaybackStatus::Idle), "MioTune");
    assert_eq!(format_window_title(Some(&t), &PlaybackStatus::Idle), "MioTune");
    assert_eq!(
        format_window_title(Some(&t), &PlaybackStatus::Playing),
        "i wonder... — j-hope | MioTune"
    );
    let unknown_artist = sample_track("x", "Mystery", "Unknown Artist", 120, "");
    assert_eq!(
        format_window_title(Some(&unknown_artist), &PlaybackStatus::Paused),
        "Mystery | MioTune"
    );
}
