//! MioTune Windows Native UI — Phase 2 Legacy-Faithful UI Overhaul & Desktop Integrations.
//!
//! Layout matches original MioTune (`index.html` + `styles.css`):
//! - 100% edge-to-edge Topbar (`#030303`): red dot logo + `MioTune`, rounded pill Search input
//!   with inline search icon, Low/Normal segmented bitrate toggle, and Settings icon button.
//! - Left Sidebar (`196px`, `#080808`): Home, Live, Podcast, Liked Songs, Playlists, and quick
//!   saved playlist shortcuts.
//! - Central content panel (`#030303`): Home feeds, Search results (circular Top Artist +
//!   borderless track rows with ♥ & ⋮ actions), Liked Songs, Playlists + Spotify/YouTube/CSV
//!   Import workflow, Live & Podcast feeds.
//! - Optional Right Up Next queue drawer (`280px`).
//! - 100% edge-to-edge Bottom Player Bar (`78px`, `#1c1c1c`): thin red seek bar pinned flush on
//!   the top edge, cover/title/artist on left, white circular Play/Pause + Shuffle/Prev/Next/Repeat
//!   vector controls centered, Like/Add-to-Playlist/Queue/Mute/Volume on right.
//!
//! OS & RAM Discipline:
//! - Lazy `msyh.ttc` CJK font loading (never loaded at startup until CJK text appears)
//! - System Tray hide-on-close clears GPU thumbnail cache AND trims Windows working set once
//! - Global Media Keys + customizable Overlay toggle hotkey (default `Alt+M`)
//! - Native Windows Direct2D Overlay synced live (even when main window is hidden in tray)

use crate::audio::{
    AudioEngine, BiquadEqProcessor, EqHandle, EqPreset, PlaybackSnapshot, PlaybackStatus,
    resolve_effective_bitrate,
};
use crate::core::cache::RollingCache;
use crate::core::importer::{
    ImportTarget, PlaylistImportResult, import_csv_content, import_external_link, new_cancel_flag,
};
use crate::core::lyrics::{LyricsData, active_lyric_index, fetch_lyrics};
use crate::core::queue::{PrevAction, QueueSource, QueueState, RepeatMode};
use crate::core::spotify::ImportProgressEvent;
use crate::core::storage::{
    LocalStore, PlaybackSession, SavedPlaylist, WindowState, default_cache_dir, default_data_dir,
    normalize_and_validate_shortcut, sanitize_cache_limit_mb,
};
use crate::core::updater::{
    ReleaseUpdateInfo, UpdateDownloadProgress, check_github_release, download_update_with_progress,
    launch_downloaded_update, open_url_in_browser,
};
use crate::core::{
    AlbumPage, ArtistPage, BitrateQuality, CompositeProvider, HomeCatalog, HomePlaylistCard,
    HomeShelf, ImportedPlaylist, MusicProvider, RadioChip, RadioResponse, SearchMode,
    SearchResponse, Track,
};
use crate::platform::hotkeys::HotkeyController;
use crate::platform::instance::SingleInstanceGuard;
use crate::platform::overlay::{OverlayController, OverlayPlaylistItem, OverlaySyncPayload};
use crate::platform::tray::SystemTrayHandle;
use crate::platform::{
    PlatformEvent, enable_dark_titlebar, focus_main_window_hwnd, pick_csv_file_dialog,
    trim_working_set_once,
};
use crate::ui::fonts::SystemFontManager;
use crate::ui::icons::{
    paint_brand_dot, paint_circular_texture, paint_heart_icon, paint_home_icon,
    paint_hover_play_overlay, paint_live_icon, paint_lyrics_icon, paint_more_dots_icon,
    paint_music_note_icon, paint_next_icon, paint_now_playing_panel_icon, paint_play_pause_circle,
    paint_playlist_icon, paint_plus_icon, paint_podcast_icon, paint_prev_icon, paint_queue_icon,
    paint_refresh_icon, paint_repeat_icon, paint_rounded_texture, paint_search_icon,
    paint_settings_icon, paint_shuffle_icon, paint_speaker_icon, sleek_slider,
};
use crate::ui::modals::{
    AddToPlaylistModalState, ImportPanelUi, ModalAction, SettingsModalState,
    render_add_to_playlist_modal, render_import_ui, render_settings_modal,
};
use crate::ui::theme::{
    self, ACCENT_RED, ACCENT_RED_DIM, ACCENT_RED_SOFT, BG_PLAYER, BG_PRIMARY, BG_SIDEBAR,
    BG_SURFACE, BG_SURFACE_ELEVATED, BG_SURFACE_HOVER, BORDER_STRONG, BORDER_SUBTLE, ERROR_BG,
    ERROR_TEXT, PODCAST_BLUE, PODCAST_BLUE_SOFT, SPOTIFY_GREEN, SPOTIFY_GREEN_BRIGHT,
    SPOTIFY_GREEN_SOFT, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY, WARN_TEXT, apply_miotune_theme,
};
use crate::ui::thumbnails::{ImageKind, ThumbnailCache};
use egui::{
    Align, Color32, CornerRadius, Frame, Key, Layout, Margin, Modifiers, PopupCloseBehavior,
    RichText, ScrollArea, Sense, Stroke, TextEdit, Vec2, pos2, vec2,
};
use lru::LruCache;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::collections::{HashMap, HashSet, VecDeque};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;

const LIKED_PLAYLIST_ID: &str = "__liked__";
const SEARCH_CACHE_TTL_SECS: u64 = 300;
const SEARCH_CACHE_MAX_ENTRIES: usize = 64;
const HOME_AUTO_REFRESH_TTL_SECS: u64 = 30 * 60;
const HOME_MANUAL_REFRESH_COOLDOWN_SECS: u64 = 5;
const SUGGEST_DEBOUNCE_MS: u64 = 120;
const RECENT_PLAYED_IDS_CAP: usize = 80;
const PODCAST_UPNEXT_MAX: usize = 8;
const LYRICS_CACHE_MAX_ENTRIES: usize = 20;
const TOAST_DURATION_MS: u64 = 1800;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum RightPanelTab {
    #[default]
    NowPlaying,
    Queue,
}

/// Sort mode for Playlist Detail and Liked Songs views.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrackSortMode {
    #[default]
    Custom,
    TitleAsc,
    ArtistAsc,
    DurationAsc,
}

impl TrackSortMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Custom => "Custom order",
            Self::TitleAsc => "Title (A–Z)",
            Self::ArtistAsc => "Artist",
            Self::DurationAsc => "Duration",
        }
    }

    pub const ALL: [Self; 4] = [
        Self::Custom,
        Self::TitleAsc,
        Self::ArtistAsc,
        Self::DurationAsc,
    ];
}

struct LyricsCompleted {
    generation: u64,
    track_id: String,
    data: Option<LyricsData>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ActiveView {
    Home,
    SearchResults,
    Live,
    Podcast,
    Liked,
    Playlists,
    PlaylistDetail(String),
    RemotePlaylist(HomePlaylistCard),
    Artist(String),
    Album(String),
    Lyrics,
}

struct SearchCompleted {
    generation: u64,
    query: String,
    result: Result<SearchResponse, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FeedKind {
    Live,
    Podcast,
}

struct FeedCompleted {
    kind: FeedKind,
    tracks: Vec<Track>,
}

struct ArtistPageCompleted {
    generation: u64,
    result: Result<ArtistPage, String>,
}

struct AlbumPageCompleted {
    generation: u64,
    result: Result<AlbumPage, String>,
}

struct RemotePlaylistCompleted {
    generation: u64,
    result: Result<ImportedPlaylist, String>,
}

struct QuickPlayCompleted {
    generation: u64,
    source: QueueSource,
    tracks: Vec<Track>,
}

enum RadioRequestKind {
    StartFromTrack(Track),
    StartFromPlaylist,
    TuneChip,
    PopulateUpNext(String),
    AutoPlayNext(String),
}

struct RadioCompleted {
    generation: u64,
    kind: RadioRequestKind,
    response: RadioResponse,
    selected_chip_params: Option<String>,
}

struct UpNextCompleted {
    generation: u64,
    seed_id: String,
    source: QueueSource,
    auto_play_next: bool,
    tracks: Vec<Track>,
}

struct SuggestCompleted {
    generation: u64,
    query: String,
    items: Vec<String>,
}

enum TrackRowAction {
    Play,
    ToggleLike,
    PlayNext,
    AddToQueue,
    AddToPlaylist,
    StartRadio,
    GoToArtist {
        artist_id: Option<String>,
        artist_name: String,
    },
    RemoveFromPlaylist,
}

#[derive(Clone, PartialEq)]
struct OverlaySyncFingerprint {
    track_id: Option<String>,
    is_playing: bool,
    volume_pct: i32,
    shuffle: bool,
    repeat: RepeatMode,
    active_playlist_id: Option<String>,
    playlist_sig: usize,
    duration_sec: i64,
}

pub struct MioTuneApp {
    rt: Arc<Runtime>,
    provider: Arc<CompositeProvider>,
    store: Arc<LocalStore>,
    cache: Arc<RollingCache>,
    audio: AudioEngine,
    eq_handle: EqHandle,
    user_bitrate_pref: BitrateQuality,
    thumbs: ThumbnailCache,
    fonts: SystemFontManager,
    /// Smoothly interpolated ambient glow RGB derived from the active track's cover art.
    ambient_rgb: [f32; 3],

    // OS integrations
    main_hwnd: Option<isize>,
    _tray: Option<SystemTrayHandle>,
    hotkeys: Option<HotkeyController>,
    overlay: OverlayController,
    platform_rx: mpsc::Receiver<PlatformEvent>,
    window_visible: bool,
    overlay_expanded: bool,
    overlay_typing_active: bool,
    trimmed_while_hidden: bool,
    quitting: bool,
    last_overlay_fp: Option<OverlaySyncFingerprint>,
    last_overlay_pos_sync: Instant,
    tracked_window_state: Option<WindowState>,
    persisted_window_state: Option<WindowState>,
    persisted_view_key: Option<String>,
    persisted_queue_drawer: bool,
    ui_state_dirty_since: Option<Instant>,

    // Navigation & library state
    view: ActiveView,
    nav_history: Vec<ActiveView>,
    queue: QueueState,
    recent_played_ids: VecDeque<String>,
    consecutive_autoplay_errors: u8,
    last_error_track_id: Option<String>,
    last_play_was_autoplay: bool,
    show_queue_drawer: bool,
    right_panel_tab: RightPanelTab,
    // Inline Playlist / Liked Songs Filter & Sort state (resets cleanly when switching scopes)
    playlist_filter_scope: String,
    playlist_filter_query: String,
    playlist_sort_mode: TrackSortMode,
    // On-demand Synced Lyrics state (bounded <= 20 tracks in RAM; fetched only when Lyrics view is open)
    lyrics_cache: LruCache<String, Option<LyricsData>>,
    lyrics_loading_track_id: Option<String>,
    lyrics_generation: u64,
    lyrics_tx: mpsc::Sender<LyricsCompleted>,
    lyrics_rx: mpsc::Receiver<LyricsCompleted>,
    lyrics_last_active_line: Option<(String, usize)>,
    lyrics_user_scrolled_until: Option<Instant>,
    // Zero-cost Polish: Micro Toast & Dynamic Window Title cache
    toast: Option<(String, Instant)>,
    last_window_title: String,
    liked: Vec<Track>,
    liked_ids: HashSet<String>,
    playlists: Vec<SavedPlaylist>,
    recent_tracks: Vec<Track>,
    top_tracks: Vec<Track>,
    recommended_tracks: Vec<Track>,
    recommended_loaded: bool,
    recommended_loading: bool,
    recommended_tx: mpsc::Sender<Vec<Track>>,
    recommended_rx: mpsc::Receiver<Vec<Track>>,
    new_playlist_name: String,
    renaming_playlist_id: Option<String>,
    rename_input: String,
    playlist_feedback: Option<(String, bool)>,

    // Search & autocomplete suggestions state
    search_query: String,
    last_submitted_query: String,
    search_mode: SearchMode,
    search_generation: u64,
    search_loading: bool,
    search_error: Option<String>,
    search_results: Option<SearchResponse>,
    search_cache: LruCache<String, (Instant, SearchResponse)>,
    suggestions: Vec<String>,
    active_suggestion_idx: Option<usize>,
    suggestions_open: bool,
    suggest_pending: Option<(String, Instant)>,
    suggest_generation: u64,
    suggest_tx: mpsc::Sender<SuggestCompleted>,
    suggest_rx: mpsc::Receiver<SuggestCompleted>,
    focus_search_next_frame: bool,
    search_tx: mpsc::Sender<SearchCompleted>,
    search_rx: mpsc::Receiver<SearchCompleted>,

    // Async feeds (Home Catalog / Curated Shelves / Trending, Live, Podcast)
    home_shelves: Vec<HomeShelf>,
    shelf_scroll_offsets: HashMap<String, f32>,
    scroll_home_to_top: bool,
    home_loaded_at: Option<Instant>,
    home_catalog_tx: mpsc::Sender<HomeCatalog>,
    home_catalog_rx: mpsc::Receiver<HomeCatalog>,
    quick_play_loading_card_id: Option<String>,
    quick_play_generation: u64,
    quick_play_tx: mpsc::Sender<QuickPlayCompleted>,
    quick_play_rx: mpsc::Receiver<QuickPlayCompleted>,
    trending_tracks: Vec<Track>,
    trending_loaded: bool,
    trending_loading: bool,
    live_tracks: Vec<Track>,
    live_loaded: bool,
    live_loading: bool,
    podcast_tracks: Vec<Track>,
    podcast_loaded: bool,
    podcast_loading: bool,
    feed_tx: mpsc::Sender<FeedCompleted>,
    feed_rx: mpsc::Receiver<FeedCompleted>,

    // Remote YouTube Music Playlist Preview (opened from Home curated cards)
    remote_playlist_card: Option<HomePlaylistCard>,
    remote_playlist: Option<ImportedPlaylist>,
    remote_playlist_loading: bool,
    remote_playlist_error: Option<String>,
    remote_playlist_saved_msg: Option<String>,
    remote_playlist_generation: u64,
    remote_playlist_tx: mpsc::Sender<RemotePlaylistCompleted>,
    remote_playlist_rx: mpsc::Receiver<RemotePlaylistCompleted>,

    // Artist & Album detail pages
    artist_page: Option<ArtistPage>,
    artist_loading: bool,
    artist_error: Option<String>,
    artist_generation: u64,
    artist_tx: mpsc::Sender<ArtistPageCompleted>,
    artist_rx: mpsc::Receiver<ArtistPageCompleted>,

    album_page: Option<AlbumPage>,
    album_loading: bool,
    album_error: Option<String>,
    album_generation: u64,
    album_tx: mpsc::Sender<AlbumPageCompleted>,
    album_rx: mpsc::Receiver<AlbumPageCompleted>,

    // Interactive Radio Tuner & Live/Podcast Up Next
    radio_seed_video_id: Option<String>,
    radio_playlist_id: Option<String>,
    radio_chips: Vec<RadioChip>,
    active_radio_chip_params: Option<String>,
    radio_loading: bool,
    radio_generation: u64,
    up_next_generation: u64,
    auto_play_next_inflight: bool,
    radio_tx: mpsc::Sender<RadioCompleted>,
    radio_rx: mpsc::Receiver<RadioCompleted>,
    up_next_tx: mpsc::Sender<UpNextCompleted>,
    up_next_rx: mpsc::Receiver<UpNextCompleted>,

    // Native Auto-Updater channels
    update_check_tx: mpsc::Sender<Result<ReleaseUpdateInfo, String>>,
    update_check_rx: mpsc::Receiver<Result<ReleaseUpdateInfo, String>>,
    update_prog_tx: mpsc::Sender<UpdateDownloadProgress>,
    update_prog_rx: mpsc::Receiver<UpdateDownloadProgress>,
    update_done_tx: mpsc::Sender<Result<PathBuf, String>>,
    update_done_rx: mpsc::Receiver<Result<PathBuf, String>>,

    // Modals & Import workflow
    import_ui: ImportPanelUi,
    import_cancel: Option<Arc<AtomicBool>>,
    import_prog_tx: mpsc::Sender<ImportProgressEvent>,
    import_prog_rx: mpsc::Receiver<ImportProgressEvent>,
    import_done_tx: mpsc::Sender<Result<PlaylistImportResult, String>>,
    import_done_rx: mpsc::Receiver<Result<PlaylistImportResult, String>>,
    csv_pick_tx: mpsc::Sender<Option<PathBuf>>,
    csv_pick_rx: mpsc::Receiver<Option<PathBuf>>,
    add_playlist_modal: AddToPlaylistModalState,
    settings_modal: SettingsModalState,
    piped_save_tx: mpsc::Sender<Result<String, String>>,
    piped_save_rx: mpsc::Receiver<Result<String, String>>,

    // Player UI interaction & session persistence state
    dragging_seek_secs: Option<f64>,
    last_nonzero_volume: f32,
    volume_slider_hovered: bool,
    pending_volume_wheel_pct: f32,
    volume_tooltip_until: Option<Instant>,
    pending_resume_track: Option<(Track, f64)>,
    last_session_save: Instant,
    session_dirty: bool,
    _instance_guard: Option<SingleInstanceGuard>,
}

impl MioTuneApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        Self::new_with_instance_guard(cc, None)
    }

    pub fn new_with_instance_guard(
        cc: &eframe::CreationContext<'_>,
        mut instance_guard: Option<SingleInstanceGuard>,
    ) -> Self {
        apply_miotune_theme(&cc.egui_ctx);
        // Startup loads ONLY segoeui.ttf + leelawui.ttf (msyh.ttc loads lazily on first CJK text!)
        let fonts = SystemFontManager::init(&cc.egui_ctx);

        // Extract native Windows HWND for dark titlebar, CSV dialog parent, and Overlay coordination.
        let main_hwnd = cc.window_handle().ok().and_then(|wh| match wh.as_raw() {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
            _ => None,
        });
        if let Some(hwnd) = main_hwnd {
            enable_dark_titlebar(hwnd);
        }

        // Ultra-lean Tokio runtime: 1 worker + bounded blocking threads
        let rt = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .max_blocking_threads(4)
                .thread_stack_size(512 * 1024)
                .thread_name("miotune-async")
                .enable_all()
                .build()
                .expect("failed to start MioTune async runtime"),
        );

        let provider = Arc::new(CompositeProvider::default());
        let store = Arc::new(LocalStore::new(default_data_dir()));
        let saved_settings = store.load_app_settings();
        let cache_limit_mb = sanitize_cache_limit_mb(saved_settings.cache_limit_mb);
        let cache = Arc::new(RollingCache::with_provider(
            default_cache_dir(),
            cache_limit_mb * 1024 * 1024,
            Some(Arc::clone(&provider)),
        ));

        // Pre-warm InnerTube visitorData off the UI thread
        {
            let p = Arc::clone(&provider);
            rt.spawn(async move {
                p.innertube.warm_up().await;
            });
        }

        let (platform_tx, platform_rx) = mpsc::channel();
        let repaint_ctx = cc.egui_ctx.clone();
        let wake_cb: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            repaint_ctx.request_repaint();
        });

        let user_bitrate_pref = saved_settings.preferred_bitrate;
        let eq_handle = EqHandle::new(saved_settings.eq.clone());

        let audio = AudioEngine::with_cache(
            rt.handle().clone(),
            Arc::clone(&provider),
            Some(Arc::clone(&cache)),
        );
        audio.set_bitrate(user_bitrate_pref);
        audio.add_dsp_processor(Box::new(BiquadEqProcessor::new(eq_handle.clone())));
        audio.set_repaint_callback(Arc::clone(&wake_cb));
        {
            let ended_tx = platform_tx.clone();
            let ended_wake = Arc::clone(&wake_cb);
            audio.set_on_ended_callback(Arc::new(move || {
                let _ = ended_tx.send(PlatformEvent::TrackEnded);
                ended_wake();
            }));
        }

        let overlay_cfg = store.load_overlay_config();
        if let Some(ref mut guard) = instance_guard {
            guard.start_activation_listener(platform_tx.clone(), Arc::clone(&wake_cb));
        }
        let tray = SystemTrayHandle::new(platform_tx.clone(), Arc::clone(&wake_cb)).ok();
        let hotkeys = HotkeyController::new(
            overlay_cfg.enabled,
            &overlay_cfg.shortcut,
            platform_tx.clone(),
            Arc::clone(&wake_cb),
        )
        .ok();

        let overlay = OverlayController::new(
            store.dir().to_path_buf(),
            rt.handle().clone(),
            platform_tx.clone(),
            Arc::clone(&wake_cb),
        );
        if let Some(hwnd) = main_hwnd {
            overlay.attach_main_hwnd(hwnd);
        }
        // NOTE: Do NOT call overlay.start() eagerly at startup; OverlayController initializes
        // Direct2D/DirectWrite/WIC lazily on first toggle (saves ~25-30 MB startup RAM!).

        // Cap GPU thumbnail LRU to 50 entries (~2-3 screens of covers; off-screen cards are skipped
        // via `is_rect_visible`, cutting Home GPU/RAM usage without any flicker).
        let thumbs = ThumbnailCache::with_capacity(rt.handle().clone(), 50);
        let liked = store.list_liked();
        let liked_ids: HashSet<String> = liked.iter().map(|t| t.id.clone()).collect();
        let playlists = store.list_playlists();
        let is_regular_song =
            |t: &Track| !matches!(t.media_type.as_deref(), Some("live") | Some("podcast"));
        let recent_tracks: Vec<Track> = store
            .get_recent_tracks(16)
            .into_iter()
            .filter(is_regular_song)
            .take(8)
            .collect();
        let top_tracks: Vec<Track> = store
            .get_top_tracks(16)
            .into_iter()
            .filter(is_regular_song)
            .take(8)
            .collect();

        let initial_instances: Vec<String> = saved_settings
            .piped_instances
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| {
                crate::core::piped::DEFAULT_PIPED_INSTANCES
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect()
            });
        {
            let p = Arc::clone(&provider);
            let inst = initial_instances.clone();
            rt.spawn(async move {
                let _ = p.piped.set_instances(inst).await;
            });
        }
        let mut settings_modal = SettingsModalState::from_config(
            &overlay_cfg,
            saved_settings.eq,
            cache_limit_mb,
            &initial_instances,
        );
        settings_modal.cache_summary = format_cache_summary(&cache);

        let (search_tx, search_rx) = mpsc::channel();
        let (suggest_tx, suggest_rx) = mpsc::channel();
        let (recommended_tx, recommended_rx) = mpsc::channel();
        let (home_catalog_tx, home_catalog_rx) = mpsc::channel();
        let (quick_play_tx, quick_play_rx) = mpsc::channel();
        let (feed_tx, feed_rx) = mpsc::channel();
        let (remote_playlist_tx, remote_playlist_rx) = mpsc::channel();
        let (artist_tx, artist_rx) = mpsc::channel();
        let (album_tx, album_rx) = mpsc::channel();
        let (radio_tx, radio_rx) = mpsc::channel();
        let (up_next_tx, up_next_rx) = mpsc::channel();
        let (update_check_tx, update_check_rx) = mpsc::channel();
        let (update_prog_tx, update_prog_rx) = mpsc::channel();
        let (update_done_tx, update_done_rx) = mpsc::channel();
        let (import_prog_tx, import_prog_rx) = mpsc::channel();
        let (import_done_tx, import_done_rx) = mpsc::channel();
        let (csv_pick_tx, csv_pick_rx) = mpsc::channel();
        let (piped_save_tx, piped_save_rx) = mpsc::channel();
        let (lyrics_tx, lyrics_rx) = mpsc::channel();

        let saved_window_state = saved_settings.window.clone();
        let saved_last_view = saved_settings.last_view.clone();
        let saved_queue_drawer = saved_settings.show_queue_drawer;
        let (initial_view, initial_search_mode) =
            restore_saved_view(saved_last_view.as_deref(), &playlists);
        let initial_view_key = persistable_view_key(&initial_view);

        let saved_session = store.load_session();
        let initial_volume = saved_session
            .as_ref()
            .map(|s| s.volume.clamp(0.0, 1.0))
            .unwrap_or(0.8);
        audio.set_volume(initial_volume);

        let mut initial_queue = QueueState::new();
        let mut initial_recent_played_ids = VecDeque::new();
        let mut pending_resume_track: Option<(Track, f64)> = None;
        if let Some(sess) = saved_session {
            initial_queue.restore_snapshot(sess.queue);
            for id in sess.recent_played_ids.into_iter().take(RECENT_PLAYED_IDS_CAP) {
                initial_recent_played_ids.push_back(id);
            }
            if let Some(track) = sess.track {
                let effective_q = resolve_effective_bitrate(user_bitrate_pref, &track);
                audio.restore_paused_state(track.clone(), sess.position_secs, effective_q);
                pending_resume_track = Some((track, sess.position_secs));
            }
        }

        let mut app = Self {
            rt,
            provider,
            store,
            cache,
            audio,
            eq_handle,
            user_bitrate_pref,
            thumbs,
            fonts,
            ambient_rgb: [0.0, 0.0, 0.0],
            main_hwnd,
            _tray: tray,
            hotkeys,
            overlay,
            platform_rx,
            window_visible: true,
            overlay_expanded: false,
            overlay_typing_active: false,
            trimmed_while_hidden: false,
            quitting: false,
            last_overlay_fp: None,
            last_overlay_pos_sync: Instant::now() - Duration::from_secs(5),
            tracked_window_state: saved_window_state.clone(),
            persisted_window_state: saved_window_state,
            persisted_view_key: initial_view_key,
            persisted_queue_drawer: saved_queue_drawer,
            ui_state_dirty_since: None,
            view: initial_view,
            nav_history: Vec::new(),
            queue: initial_queue,
            recent_played_ids: initial_recent_played_ids,
            consecutive_autoplay_errors: 0,
            last_error_track_id: None,
            last_play_was_autoplay: false,
            show_queue_drawer: saved_queue_drawer,
            right_panel_tab: RightPanelTab::NowPlaying,
            playlist_filter_scope: String::new(),
            playlist_filter_query: String::new(),
            playlist_sort_mode: TrackSortMode::Custom,
            lyrics_cache: LruCache::new(NonZeroUsize::new(LYRICS_CACHE_MAX_ENTRIES).unwrap()),
            lyrics_loading_track_id: None,
            lyrics_generation: 0,
            lyrics_tx,
            lyrics_rx,
            lyrics_last_active_line: None,
            lyrics_user_scrolled_until: None,
            toast: None,
            last_window_title: "MioTune".to_string(),
            liked,
            liked_ids,
            playlists,
            recent_tracks,
            top_tracks,
            recommended_tracks: Vec::new(),
            recommended_loaded: false,
            recommended_loading: false,
            recommended_tx,
            recommended_rx,
            new_playlist_name: String::new(),
            renaming_playlist_id: None,
            rename_input: String::new(),
            playlist_feedback: None,
            search_query: String::new(),
            last_submitted_query: String::new(),
            search_mode: initial_search_mode,
            search_generation: 0,
            search_loading: false,
            search_error: None,
            search_results: None,
            search_cache: LruCache::new(NonZeroUsize::new(SEARCH_CACHE_MAX_ENTRIES).unwrap()),
            suggestions: Vec::new(),
            active_suggestion_idx: None,
            suggestions_open: false,
            suggest_pending: None,
            suggest_generation: 0,
            suggest_tx,
            suggest_rx,
            focus_search_next_frame: false,
            search_tx,
            search_rx,
            home_shelves: Vec::new(),
            shelf_scroll_offsets: HashMap::new(),
            scroll_home_to_top: false,
            home_loaded_at: None,
            home_catalog_tx,
            home_catalog_rx,
            quick_play_loading_card_id: None,
            quick_play_generation: 0,
            quick_play_tx,
            quick_play_rx,
            trending_tracks: Vec::new(),
            trending_loaded: false,
            trending_loading: false,
            live_tracks: Vec::new(),
            live_loaded: false,
            live_loading: false,
            podcast_tracks: Vec::new(),
            podcast_loaded: false,
            podcast_loading: false,
            feed_tx,
            feed_rx,
            remote_playlist_card: None,
            remote_playlist: None,
            remote_playlist_loading: false,
            remote_playlist_error: None,
            remote_playlist_saved_msg: None,
            remote_playlist_generation: 0,
            remote_playlist_tx,
            remote_playlist_rx,
            artist_page: None,
            artist_loading: false,
            artist_error: None,
            artist_generation: 0,
            artist_tx,
            artist_rx,
            album_page: None,
            album_loading: false,
            album_error: None,
            album_generation: 0,
            album_tx,
            album_rx,
            radio_seed_video_id: None,
            radio_playlist_id: None,
            radio_chips: Vec::new(),
            active_radio_chip_params: None,
            radio_loading: false,
            radio_generation: 0,
            up_next_generation: 0,
            auto_play_next_inflight: false,
            radio_tx,
            radio_rx,
            up_next_tx,
            up_next_rx,
            update_check_tx,
            update_check_rx,
            update_prog_tx,
            update_prog_rx,
            update_done_tx,
            update_done_rx,
            import_ui: ImportPanelUi::default(),
            import_cancel: None,
            import_prog_tx,
            import_prog_rx,
            import_done_tx,
            import_done_rx,
            csv_pick_tx,
            csv_pick_rx,
            add_playlist_modal: AddToPlaylistModalState::default(),
            settings_modal,
            piped_save_tx,
            piped_save_rx,
            dragging_seek_secs: None,
            last_nonzero_volume: if initial_volume > 0.01 {
                initial_volume
            } else {
                0.8
            },
            volume_slider_hovered: false,
            pending_volume_wheel_pct: 0.0,
            volume_tooltip_until: None,
            pending_resume_track,
            last_session_save: Instant::now(),
            session_dirty: false,
            _instance_guard: instance_guard,
        };

        // Scan restored session track + library metadata so CJK/Korean fonts load immediately if visible
        if let Some((ref track, _)) = app.pending_resume_track.clone() {
            app.scan_cjk_text(&track.title, &cc.egui_ctx);
            app.scan_cjk_text(&track.artist, &cc.egui_ctx);
        }

        // Load real-time YouTube Music Home curated playlists, Trending & Recommended on startup
        app.request_home_catalog(&cc.egui_ctx);
        app.request_home_recommended(&cc.egui_ctx);
        match app.view {
            ActiveView::Live => app.request_feed(FeedKind::Live, &cc.egui_ctx),
            ActiveView::Podcast => app.request_feed(FeedKind::Podcast, &cc.egui_ctx),
            _ => {}
        }

        // Silent background update check (3s after launch, never slows startup)
        {
            let tx = app.update_check_tx.clone();
            let ctx_clone = cc.egui_ctx.clone();
            app.rt.spawn(async move {
                tokio::time::sleep(Duration::from_secs(3)).await;
                if let Ok(info) = check_github_release(env!("CARGO_PKG_VERSION")).await {
                    let _ = tx.send(Ok(info));
                    ctx_clone.request_repaint();
                }
            });
        }
        app
    }

    fn scan_cjk_text(&mut self, text: &str, ctx: &egui::Context) {
        self.fonts.ensure_cjk_for_text(text, Some(ctx));
    }

    fn scan_cjk_tracks(&mut self, tracks: &[Track], ctx: &egui::Context) {
        if self.fonts.is_cjk_loaded() {
            return;
        }
        let iter = tracks
            .iter()
            .flat_map(|t| [t.title.as_str(), t.artist.as_str()]);
        self.fonts.ensure_cjk_for_iter(iter, Some(ctx));
    }

    fn refresh_library_cache(&mut self) {
        self.liked = self.store.list_liked();
        self.liked_ids = self.liked.iter().map(|t| t.id.clone()).collect();
        self.playlists = self.store.list_playlists();
        let is_regular_song =
            |t: &Track| !matches!(t.media_type.as_deref(), Some("live") | Some("podcast"));
        self.recent_tracks = self
            .store
            .get_recent_tracks(16)
            .into_iter()
            .filter(is_regular_song)
            .take(8)
            .collect();
        self.top_tracks = self
            .store
            .get_top_tracks(16)
            .into_iter()
            .filter(is_regular_song)
            .take(8)
            .collect();
        self.last_overlay_fp = None;
    }

    fn request_home_recommended(&mut self, ctx: &egui::Context) {
        if self.recommended_loading || self.top_tracks.is_empty() {
            return;
        }
        self.recommended_loading = true;

        let provider = Arc::clone(&self.provider);
        let seeds: Vec<String> = self
            .top_tracks
            .iter()
            .take(2)
            .map(|t| t.id.clone())
            .collect();
        let mut seen: HashSet<String> = self
            .recent_tracks
            .iter()
            .chain(self.top_tracks.iter())
            .map(|t| t.id.clone())
            .collect();
        let tx = self.recommended_tx.clone();
        let ctx_clone = ctx.clone();

        self.rt.spawn(async move {
            let mut recommended = Vec::new();
            for seed_id in seeds {
                let rel = provider.innertube.fetch_related(&seed_id).await;
                for track in rel {
                    if seen.insert(track.id.clone()) {
                        recommended.push(track);
                        if recommended.len() >= 15 {
                            break;
                        }
                    }
                }
                if recommended.len() >= 15 {
                    break;
                }
            }
            let _ = tx.send(recommended);
            ctx_clone.request_repaint();
        });
    }

    fn remember_played_id(&mut self, id: &str) {
        if !self.recent_played_ids.iter().any(|x| x == id) {
            self.recent_played_ids.push_back(id.to_string());
            while self.recent_played_ids.len() > RECENT_PLAYED_IDS_CAP {
                self.recent_played_ids.pop_front();
            }
        }
    }

    fn recent_played_set(&self, extra_id: Option<&str>) -> HashSet<String> {
        let mut set: HashSet<String> = self.recent_played_ids.iter().cloned().collect();
        if let Some(id) = extra_id {
            set.insert(id.to_string());
        }
        set
    }

    fn hide_suggestions(&mut self) {
        self.suggestions.clear();
        self.active_suggestion_idx = None;
        self.suggestions_open = false;
        self.suggest_pending = None;
    }

    fn schedule_suggestions(&mut self, input: &str) {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            self.hide_suggestions();
            return;
        }
        self.suggest_pending = Some((trimmed.to_string(), Instant::now()));
    }

    fn dispatch_due_suggestions(&mut self, ctx: &egui::Context) {
        let Some((query, scheduled_at)) = self.suggest_pending.clone() else {
            return;
        };
        if scheduled_at.elapsed() < Duration::from_millis(SUGGEST_DEBOUNCE_MS) {
            return;
        }
        self.suggest_pending = None;
        self.suggest_generation = self.suggest_generation.wrapping_add(1);
        let generation = self.suggest_generation;
        let provider = Arc::clone(&self.provider);
        let tx = self.suggest_tx.clone();
        let ctx_clone = ctx.clone();

        self.rt.spawn(async move {
            let items = provider.innertube.suggest(&query).await;
            let _ = tx.send(SuggestCompleted {
                generation,
                query,
                items,
            });
            ctx_clone.request_repaint();
        });
    }

    /// Smart Home click:
    /// - If already on Home: scroll back to top AND refresh Home (5s anti-spam cooldown).
    /// - If coming from another view: switch back to Home immediately using cache, or quietly
    ///   auto-refresh if the Home catalog is older than 30 minutes.
    fn on_home_button_clicked(&mut self, ctx: &egui::Context) {
        let already_home = self.view == ActiveView::Home;
        self.view = ActiveView::Home;
        self.search_mode = SearchMode::Songs;
        self.hide_suggestions();

        if already_home {
            self.scroll_home_to_top = true;
            let cooldown_ok = self.home_loaded_at.is_none_or(|t| {
                t.elapsed() >= Duration::from_secs(HOME_MANUAL_REFRESH_COOLDOWN_SECS)
            });
            if cooldown_ok && !self.trending_loading {
                self.request_home_catalog(ctx);
                self.request_home_recommended(ctx);
            }
        } else {
            let ttl_expired = self
                .home_loaded_at
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(HOME_AUTO_REFRESH_TTL_SECS));
            if (!self.trending_loaded || ttl_expired) && !self.trending_loading {
                self.request_home_catalog(ctx);
            }
            if (!self.recommended_loaded || ttl_expired) && !self.recommended_loading {
                self.request_home_recommended(ctx);
            }
        }
    }

    fn is_active_view_loading(&self) -> bool {
        match &self.view {
            ActiveView::Home => self.trending_loading || self.recommended_loading,
            ActiveView::SearchResults => self.search_loading,
            ActiveView::Live => self.live_loading,
            ActiveView::Podcast => self.podcast_loading,
            ActiveView::Artist(_) => self.artist_loading,
            ActiveView::Album(_) => self.album_loading,
            ActiveView::RemotePlaylist(_) => self.remote_playlist_loading,
            ActiveView::Lyrics => self.lyrics_loading_track_id.is_some(),
            ActiveView::Liked | ActiveView::Playlists | ActiveView::PlaylistDetail(_) => false,
        }
    }

    fn refresh_active_view(&mut self, ctx: &egui::Context) {
        match self.view.clone() {
            ActiveView::Home => {
                self.scroll_home_to_top = true;
                self.request_home_catalog(ctx);
                self.request_home_recommended(ctx);
            }
            ActiveView::Live => {
                self.request_feed(FeedKind::Live, ctx);
            }
            ActiveView::Podcast => {
                self.request_feed(FeedKind::Podcast, ctx);
            }
            ActiveView::SearchResults => {
                let q = self.search_query.trim().to_ascii_lowercase();
                if !q.is_empty() {
                    let key = format!("{}:{}", self.search_mode.as_str(), q);
                    self.search_cache.pop(&key);
                    self.trigger_search(ctx);
                }
            }
            ActiveView::Artist(id) => {
                self.open_artist_page(id, ctx);
            }
            ActiveView::Album(id) => {
                self.open_album_page(id, ctx);
            }
            ActiveView::RemotePlaylist(card) => {
                self.open_remote_playlist(card, ctx);
            }
            ActiveView::Lyrics => {
                if let Some(track) = self.audio.snapshot().track {
                    self.lyrics_cache.pop(&track.id);
                    self.lyrics_loading_track_id = None;
                    self.lyrics_last_active_line = None;
                    self.ensure_lyrics_for_track(&track, ctx);
                }
            }
            ActiveView::Liked | ActiveView::Playlists | ActiveView::PlaylistDetail(_) => {
                self.refresh_library_cache();
            }
        }
    }

    fn request_home_catalog(&mut self, ctx: &egui::Context) {
        if self.trending_loading {
            return;
        }
        self.trending_loading = true;
        let provider = Arc::clone(&self.provider);
        let tx = self.home_catalog_tx.clone();
        let ctx_clone = ctx.clone();

        self.rt.spawn(async move {
            let catalog = provider.innertube.get_home_catalog().await;
            let _ = tx.send(catalog);
            ctx_clone.request_repaint();
        });
    }

    fn quick_play_home_card(&mut self, card: HomePlaylistCard, ctx: &egui::Context) {
        let id = card.id.trim().to_string();
        if id.is_empty() {
            return;
        }
        self.quick_play_generation = self.quick_play_generation.wrapping_add(1);
        let generation = self.quick_play_generation;
        self.quick_play_loading_card_id = Some(id.clone());

        let provider = Arc::clone(&self.provider);
        let is_album = card.is_album;
        let tx = self.quick_play_tx.clone();
        let ctx_clone = ctx.clone();

        self.rt.spawn(async move {
            let (source, tracks) = if is_album {
                let tracks = provider
                    .innertube
                    .get_album_page(&id)
                    .await
                    .map(|p| p.tracks)
                    .unwrap_or_default();
                (QueueSource::Album, tracks)
            } else {
                let tracks = provider
                    .get_playlist(&id)
                    .await
                    .map(|p| p.tracks)
                    .unwrap_or_default();
                (QueueSource::Playlist, tracks)
            };
            let _ = tx.send(QuickPlayCompleted {
                generation,
                source,
                tracks,
            });
            ctx_clone.request_repaint();
        });
    }

    fn open_remote_playlist(&mut self, card: HomePlaylistCard, ctx: &egui::Context) {
        if card.is_album {
            self.open_album_page(card.id, ctx);
            return;
        }
        let playlist_id = card.id.trim().to_string();
        if playlist_id.is_empty() {
            return;
        }
        self.scan_cjk_text(&card.title, ctx);
        self.scan_cjk_text(&card.subtitle, ctx);

        self.remote_playlist_generation = self.remote_playlist_generation.wrapping_add(1);
        let generation = self.remote_playlist_generation;
        self.remote_playlist_loading = true;
        self.remote_playlist_error = None;
        self.remote_playlist_saved_msg = None;
        self.remote_playlist = None;
        self.remote_playlist_card = Some(card.clone());
        self.navigate_to(ActiveView::RemotePlaylist(card));

        let provider = Arc::clone(&self.provider);
        let tx = self.remote_playlist_tx.clone();
        let ctx_clone = ctx.clone();
        self.rt.spawn(async move {
            let result = provider
                .get_playlist(&playlist_id)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(RemotePlaylistCompleted { generation, result });
            ctx_clone.request_repaint();
        });
    }

    fn request_feed(&mut self, kind: FeedKind, ctx: &egui::Context) {
        match kind {
            FeedKind::Live => {
                if self.live_loading {
                    return;
                }
                self.live_loading = true;
            }
            FeedKind::Podcast => {
                if self.podcast_loading {
                    return;
                }
                self.podcast_loading = true;
            }
        }

        let provider = Arc::clone(&self.provider);
        let top_artists: Vec<String> = self
            .top_tracks
            .iter()
            .map(|t| t.artist.clone())
            .take(5)
            .collect();
        let tx = self.feed_tx.clone();
        let ctx_clone = ctx.clone();

        self.rt.spawn(async move {
            let tracks = match kind {
                FeedKind::Live => provider.innertube.get_live_feed(&top_artists).await,
                FeedKind::Podcast => provider.innertube.get_podcast_feed().await,
            };
            let _ = tx.send(FeedCompleted { kind, tracks });
            ctx_clone.request_repaint();
        });
    }

    fn trigger_search(&mut self, ctx: &egui::Context) {
        let trimmed = self.search_query.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        self.hide_suggestions();
        self.scan_cjk_text(&trimmed, ctx);

        if self.overlay_typing_active {
            self.overlay_typing_active = false;
            self.overlay.set_overlay_typing_focus(false);
        }

        self.search_generation = self.search_generation.wrapping_add(1);
        let generation = self.search_generation;
        self.last_submitted_query = trimmed.clone();
        self.search_error = None;
        self.view = ActiveView::SearchResults;

        // 5-minute in-memory search cache (matches legacy MioTune `search_music`)
        let cache_key = format!(
            "{}:{}",
            self.search_mode.as_str(),
            trimmed.to_ascii_lowercase()
        );
        if let Some((ts, cached)) = self.search_cache.get(&cache_key)
            && ts.elapsed() < Duration::from_secs(SEARCH_CACHE_TTL_SECS)
        {
            let cached_clone = cached.clone();
            if let Some(ref a) = cached_clone.top_artist {
                self.scan_cjk_text(&a.name, ctx);
            }
            for a in &cached_clone.artists {
                self.scan_cjk_text(&a.name, ctx);
            }
            self.scan_cjk_tracks(&cached_clone.songs, ctx);
            self.search_loading = false;
            self.search_results = Some(cached_clone);
            return;
        }

        self.search_loading = true;

        let provider = Arc::clone(&self.provider);
        let mode = self.search_mode;
        let tx = self.search_tx.clone();
        let ctx_clone = ctx.clone();

        self.rt.spawn(async move {
            let result = provider
                .search_rich_with_fallback(&trimmed, mode)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(SearchCompleted {
                generation,
                query: trimmed,
                result,
            });
            ctx_clone.request_repaint();
        });
    }

    fn navigate_to(&mut self, next: ActiveView) {
        if self.view != next {
            self.nav_history.push(self.view.clone());
            if self.nav_history.len() > 24 {
                self.nav_history.remove(0);
            }
            self.view = next;
        }
    }

    fn navigate_back(&mut self) {
        if let Some(prev) = self.nav_history.pop() {
            self.view = prev;
        } else {
            self.view = ActiveView::Home;
        }
    }

    fn open_artist_page(&mut self, artist_id: String, ctx: &egui::Context) {
        let trimmed = artist_id.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        self.artist_generation = self.artist_generation.wrapping_add(1);
        let generation = self.artist_generation;
        self.artist_loading = true;
        self.artist_error = None;
        self.artist_page = None;
        self.navigate_to(ActiveView::Artist(trimmed.clone()));

        let provider = Arc::clone(&self.provider);
        let tx = self.artist_tx.clone();
        let ctx_clone = ctx.clone();
        self.rt.spawn(async move {
            let result = provider
                .innertube
                .get_artist_page(&trimmed)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(ArtistPageCompleted { generation, result });
            ctx_clone.request_repaint();
        });
    }

    fn open_artist_for_track(
        &mut self,
        artist_id: Option<String>,
        artist_name: String,
        ctx: &egui::Context,
    ) {
        if let Some(aid) = artist_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            self.open_artist_page(aid, ctx);
            return;
        }
        let trimmed = artist_name.trim();
        let clean_name = trimmed
            .strip_suffix(" - Topic")
            .unwrap_or(trimmed)
            .trim()
            .to_string();
        if clean_name.is_empty() {
            return;
        }
        self.artist_generation = self.artist_generation.wrapping_add(1);
        let generation = self.artist_generation;
        self.artist_loading = true;
        self.artist_error = None;
        self.artist_page = None;
        self.navigate_to(ActiveView::Artist(clean_name.clone()));

        let provider = Arc::clone(&self.provider);
        let tx = self.artist_tx.clone();
        let ctx_clone = ctx.clone();
        self.rt.spawn(async move {
            let result = match provider.innertube.search_rich(&clean_name).await {
                Ok(resp) => {
                    let resolved_id = resp
                        .top_artist
                        .as_ref()
                        .map(|a| a.id.clone())
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            resp.artists
                                .first()
                                .map(|a| a.id.clone())
                                .filter(|s| !s.is_empty())
                        })
                        .or_else(|| {
                            resp.songs.iter().find_map(|t| {
                                t.artist_id.clone().filter(|s| !s.is_empty())
                            })
                        });
                    if let Some(aid) = resolved_id {
                        provider
                            .innertube
                            .get_artist_page(&aid)
                            .await
                            .map_err(|e| e.to_string())
                    } else {
                        Err(format!("Artist not found: {clean_name}"))
                    }
                }
                Err(e) => Err(e.to_string()),
            };
            let _ = tx.send(ArtistPageCompleted { generation, result });
            ctx_clone.request_repaint();
        });
    }

    fn open_album_page(&mut self, album_id: String, ctx: &egui::Context) {
        let trimmed = album_id.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        self.album_generation = self.album_generation.wrapping_add(1);
        let generation = self.album_generation;
        self.album_loading = true;
        self.album_error = None;
        self.album_page = None;
        self.navigate_to(ActiveView::Album(trimmed.clone()));

        let provider = Arc::clone(&self.provider);
        let tx = self.album_tx.clone();
        let ctx_clone = ctx.clone();
        self.rt.spawn(async move {
            let result = provider
                .innertube
                .get_album_page(&trimmed)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(AlbumPageCompleted { generation, result });
            ctx_clone.request_repaint();
        });
    }

    fn start_playing_track(&mut self, track: Track, from_autoplay: bool, ctx: &egui::Context) {
        self.pending_resume_track = None;
        self.session_dirty = true;
        self.scan_cjk_text(&track.title, ctx);
        self.scan_cjk_text(&track.artist, ctx);
        self.dragging_seek_secs = None;
        self.last_play_was_autoplay = from_autoplay;
        self.last_error_track_id = None;
        if !from_autoplay {
            self.consecutive_autoplay_errors = 0;
        }
        self.remember_played_id(&track.id);

        // Normalize media_type from queue source when missing (matches legacy main.ts)
        let mut active_track = track;
        if active_track.media_type.is_none() {
            match self.queue.source() {
                QueueSource::Live => active_track.media_type = Some("live".to_string()),
                QueueSource::Podcast => active_track.media_type = Some("podcast".to_string()),
                _ => {}
            }
        }

        // Auto-Low bitrate for Podcasts; automatically restores user's preferred bitrate for music!
        let effective_quality = resolve_effective_bitrate(self.user_bitrate_pref, &active_track);
        self.audio
            .play_track_with_bitrate(active_track.clone(), effective_quality);
        self.last_overlay_fp = None;

        // Auto-populates YouTube Music Radio (default seed-matched mix) / Live / Podcast Up Next
        // whenever upcoming tracks run low — never pollutes Playlist / Liked / Album queues!
        self.populate_up_next_if_needed(&active_track, ctx);

        // Record non-podcast play history off the UI thread (100% legacy history.json compatible)
        if active_track.media_type.as_deref() != Some("podcast") {
            let store = Arc::clone(&self.store);
            let t_clone = active_track.clone();
            self.rt.spawn_blocking(move || {
                let _ = store.record_play(t_clone);
            });
            // Optimistically update in-memory recent tracks so Home reflects plays immediately
            if active_track.media_type.as_deref() != Some("live") {
                self.recent_tracks.retain(|t| t.id != active_track.id);
                self.recent_tracks.insert(0, active_track);
                self.recent_tracks.truncate(8);
            }
        }
    }

    fn populate_up_next_if_needed(&mut self, track: &Track, ctx: &egui::Context) {
        let source = self.queue.source();
        if source.is_fixed_list() {
            return;
        }
        let upcoming = self.queue.remaining_upcoming();
        match source {
            QueueSource::Podcast => {
                if upcoming >= 3 {
                    return;
                }
                self.up_next_generation = self.up_next_generation.wrapping_add(1);
                let generation = self.up_next_generation;
                let provider = Arc::clone(&self.provider);
                let tx = self.up_next_tx.clone();
                let ctx_clone = ctx.clone();
                let seed = track.clone();
                self.rt.spawn(async move {
                    let tracks: Vec<Track> = provider
                        .innertube
                        .get_podcast_up_next(&seed.id, &seed.title, &seed.artist)
                        .await
                        .into_iter()
                        .map(|mut t| {
                            t.media_type = Some("podcast".to_string());
                            t
                        })
                        .take(PODCAST_UPNEXT_MAX)
                        .collect();
                    let _ = tx.send(UpNextCompleted {
                        generation,
                        seed_id: seed.id,
                        source: QueueSource::Podcast,
                        auto_play_next: false,
                        tracks,
                    });
                    ctx_clone.request_repaint();
                });
            }
            QueueSource::Live => {
                if upcoming >= 5 {
                    return;
                }
                self.up_next_generation = self.up_next_generation.wrapping_add(1);
                let generation = self.up_next_generation;
                let provider = Arc::clone(&self.provider);
                let tx = self.up_next_tx.clone();
                let ctx_clone = ctx.clone();
                let seed = track.clone();
                self.rt.spawn(async move {
                    let tracks: Vec<Track> = provider
                        .innertube
                        .get_live_up_next(&seed.id, &seed.title, &seed.artist)
                        .await
                        .into_iter()
                        .map(|mut t| {
                            t.media_type = Some("live".to_string());
                            t
                        })
                        .collect();
                    let _ = tx.send(UpNextCompleted {
                        generation,
                        seed_id: seed.id,
                        source: QueueSource::Live,
                        auto_play_next: false,
                        tracks,
                    });
                    ctx_clone.request_repaint();
                });
            }
            QueueSource::Songs | QueueSource::Artist => {
                if upcoming >= 6 {
                    return;
                }
                self.radio_generation = self.radio_generation.wrapping_add(1);
                let generation = self.radio_generation;
                self.radio_seed_video_id = Some(track.id.clone());
                self.radio_playlist_id = None;
                let active_params = self.active_radio_chip_params.clone();
                let provider = Arc::clone(&self.provider);
                let tx = self.radio_tx.clone();
                let ctx_clone = ctx.clone();
                let seed_id = track.id.clone();

                self.rt.spawn(async move {
                    let response = provider
                        .innertube
                        .get_radio(Some(&seed_id), None, active_params.as_deref())
                        .await;

                    let _ = tx.send(RadioCompleted {
                        generation,
                        kind: RadioRequestKind::PopulateUpNext(seed_id),
                        response,
                        selected_chip_params: active_params,
                    });
                    ctx_clone.request_repaint();
                });
            }
            QueueSource::Playlist | QueueSource::Liked | QueueSource::Album => {}
        }
    }

    /// Plays a single track from Search / Home / Live / Podcast and lets YouTube Music Radio /
    /// Up Next algorithm build the continuous queue automatically (matches legacy MioTune!).
    fn play_single_with_autoplay(
        &mut self,
        track: Track,
        source: QueueSource,
        ctx: &egui::Context,
    ) {
        let resolved_source = match track.media_type.as_deref() {
            Some("live") => QueueSource::Live,
            Some("podcast") => QueueSource::Podcast,
            _ => source,
        };
        self.radio_chips.clear();
        self.active_radio_chip_params = None;
        self.radio_seed_video_id = Some(track.id.clone());
        self.radio_playlist_id = None;
        self.auto_play_next_inflight = false;
        self.queue.set_source(resolved_source);
        let first = self.queue.play_single(track);
        self.start_playing_track(first, false, ctx);
    }

    fn play_from_list(
        &mut self,
        tracks: &[Track],
        start_idx: usize,
        playlist_id: Option<String>,
        source: QueueSource,
        ctx: &egui::Context,
    ) {
        self.radio_chips.clear();
        self.active_radio_chip_params = None;
        self.radio_seed_video_id = None;
        self.radio_playlist_id = None;
        self.auto_play_next_inflight = false;
        self.queue.set_source(source);
        if let Some(first) = self
            .queue
            .set_queue(tracks.to_vec(), start_idx, playlist_id)
        {
            self.start_playing_track(first, false, ctx);
        }
    }

    fn play_next_track(&mut self, auto_advance: bool, ctx: &egui::Context) {
        if let Some(next) = self.queue.next_track(auto_advance) {
            self.start_playing_track(next, auto_advance, ctx);
            return;
        }

        // Queue exhausted! For non-fixed queues (Songs / Artist / Live / Podcast), fetch fresh
        // YouTube Music Radio / Up Next tracks and seamlessly auto-play the next track!
        let source = self.queue.source();
        if source.is_fixed_list() || self.auto_play_next_inflight {
            return;
        }
        let Some(cur) = self.queue.current_track().cloned() else {
            return;
        };

        self.auto_play_next_inflight = true;
        match source {
            QueueSource::Live | QueueSource::Podcast => {
                self.up_next_generation = self.up_next_generation.wrapping_add(1);
                let generation = self.up_next_generation;
                let provider = Arc::clone(&self.provider);
                let tx = self.up_next_tx.clone();
                let ctx_clone = ctx.clone();
                let seed = cur.clone();
                self.rt.spawn(async move {
                    let raw = if source == QueueSource::Podcast {
                        provider
                            .innertube
                            .get_podcast_up_next(&seed.id, &seed.title, &seed.artist)
                            .await
                    } else {
                        provider
                            .innertube
                            .get_live_up_next(&seed.id, &seed.title, &seed.artist)
                            .await
                    };
                    let tag = if source == QueueSource::Podcast {
                        "podcast"
                    } else {
                        "live"
                    };
                    let tracks: Vec<Track> = raw
                        .into_iter()
                        .map(|mut t| {
                            t.media_type = Some(tag.to_string());
                            t
                        })
                        .collect();
                    let _ = tx.send(UpNextCompleted {
                        generation,
                        seed_id: seed.id,
                        source,
                        auto_play_next: true,
                        tracks,
                    });
                    ctx_clone.request_repaint();
                });
            }
            QueueSource::Songs | QueueSource::Artist => {
                self.radio_generation = self.radio_generation.wrapping_add(1);
                let generation = self.radio_generation;
                let provider = Arc::clone(&self.provider);
                let tx = self.radio_tx.clone();
                let ctx_clone = ctx.clone();
                let seed_id = cur.id.clone();
                let chip_params = self.active_radio_chip_params.clone();
                self.rt.spawn(async move {
                    let response = provider
                        .innertube
                        .get_radio(Some(&seed_id), None, chip_params.as_deref())
                        .await;
                    let _ = tx.send(RadioCompleted {
                        generation,
                        kind: RadioRequestKind::AutoPlayNext(seed_id),
                        response,
                        selected_chip_params: chip_params,
                    });
                    ctx_clone.request_repaint();
                });
            }
            QueueSource::Playlist | QueueSource::Liked | QueueSource::Album => {
                self.auto_play_next_inflight = false;
            }
        }
    }

    fn play_prev_track(&mut self, current_pos_secs: f64, ctx: &egui::Context) {
        match self.queue.prev_track(current_pos_secs) {
            PrevAction::RestartCurrent => {
                self.dragging_seek_secs = None;
                self.audio.seek(0.0);
                self.last_overlay_fp = None;
            }
            PrevAction::PlayTrack(prev) => {
                self.start_playing_track(prev, false, ctx);
            }
            PrevAction::None => {}
        }
    }

    fn start_radio_from_track(&mut self, seed: Track, ctx: &egui::Context) {
        self.radio_generation = self.radio_generation.wrapping_add(1);
        let generation = self.radio_generation;
        self.radio_seed_video_id = Some(seed.id.clone());
        self.radio_playlist_id = None;
        self.radio_chips.clear();
        self.active_radio_chip_params = None;
        self.radio_loading = true;
        self.auto_play_next_inflight = false;
        self.show_queue_drawer = true;

        self.queue.set_source(QueueSource::Songs);
        self.queue.play_single(seed.clone());
        // Start playback without double-spawning radio since we explicitly start it below
        self.scan_cjk_text(&seed.title, ctx);
        self.scan_cjk_text(&seed.artist, ctx);
        self.dragging_seek_secs = None;
        self.remember_played_id(&seed.id);
        let effective_quality = resolve_effective_bitrate(self.user_bitrate_pref, &seed);
        self.audio
            .play_track_with_bitrate(seed.clone(), effective_quality);
        self.last_overlay_fp = None;

        let provider = Arc::clone(&self.provider);
        let tx = self.radio_tx.clone();
        let ctx_clone = ctx.clone();
        self.rt.spawn(async move {
            let response = provider
                .innertube
                .get_radio(Some(&seed.id), None, None)
                .await;
            let _ = tx.send(RadioCompleted {
                generation,
                kind: RadioRequestKind::StartFromTrack(seed),
                response,
                selected_chip_params: None,
            });
            ctx_clone.request_repaint();
        });
    }

    fn start_radio_from_playlist(&mut self, playlist_id: String, ctx: &egui::Context) {
        self.radio_generation = self.radio_generation.wrapping_add(1);
        let generation = self.radio_generation;
        self.radio_seed_video_id = None;
        self.radio_playlist_id = Some(playlist_id.clone());
        self.radio_chips.clear();
        self.active_radio_chip_params = None;
        self.radio_loading = true;
        self.auto_play_next_inflight = false;
        self.show_queue_drawer = true;

        let provider = Arc::clone(&self.provider);
        let tx = self.radio_tx.clone();
        let ctx_clone = ctx.clone();
        self.rt.spawn(async move {
            let response = provider
                .innertube
                .get_radio(None, Some(&playlist_id), None)
                .await;
            let _ = tx.send(RadioCompleted {
                generation,
                kind: RadioRequestKind::StartFromPlaylist,
                response,
                selected_chip_params: None,
            });
            ctx_clone.request_repaint();
        });
    }

    fn apply_radio_chip(&mut self, chip: RadioChip, ctx: &egui::Context) {
        let seed_vid = self
            .radio_seed_video_id
            .clone()
            .or_else(|| self.queue.current_track().map(|t| t.id.clone()));
        let pl_id = self.radio_playlist_id.clone();
        if seed_vid.is_none() && pl_id.is_none() {
            return;
        }

        self.radio_generation = self.radio_generation.wrapping_add(1);
        let generation = self.radio_generation;
        let selected_params = if chip.label.eq_ignore_ascii_case("all") {
            None
        } else {
            Some(chip.params.clone())
        };
        self.active_radio_chip_params = selected_params.clone();
        self.radio_loading = true;

        let provider = Arc::clone(&self.provider);
        let tx = self.radio_tx.clone();
        let ctx_clone = ctx.clone();
        self.rt.spawn(async move {
            let response = provider
                .innertube
                .get_radio(seed_vid.as_deref(), pl_id.as_deref(), Some(&chip.params))
                .await;
            let _ = tx.send(RadioCompleted {
                generation,
                kind: RadioRequestKind::TuneChip,
                response,
                selected_chip_params: selected_params,
            });
            ctx_clone.request_repaint();
        });
    }

    fn set_user_bitrate_preference(&mut self, quality: BitrateQuality) {
        self.user_bitrate_pref = quality;
        self.audio.set_bitrate(quality);
        let store = Arc::clone(&self.store);
        self.rt.spawn_blocking(move || {
            let mut cfg = store.load_app_settings();
            cfg.preferred_bitrate = quality;
            let _ = store.save_app_settings(&cfg);
        });
    }

    fn check_for_updates_manual(&mut self, ctx: &egui::Context) {
        if self.settings_modal.update_checking || self.settings_modal.update_downloading {
            return;
        }
        self.settings_modal.update_checking = true;
        self.settings_modal.update_error = None;
        self.settings_modal.update_status_msg = None;

        let tx = self.update_check_tx.clone();
        let ctx_clone = ctx.clone();
        self.rt.spawn(async move {
            let res = check_github_release(env!("CARGO_PKG_VERSION"))
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(res);
            ctx_clone.request_repaint();
        });
    }

    fn start_update_download(
        &mut self,
        url: String,
        asset_name: Option<String>,
        ctx: &egui::Context,
    ) {
        if self.settings_modal.update_downloading {
            return;
        }
        self.settings_modal.update_downloading = true;
        self.settings_modal.update_error = None;
        self.settings_modal.update_status_msg = None;
        self.settings_modal.update_progress = Some(UpdateDownloadProgress {
            downloaded_bytes: 0,
            total_bytes: 0,
            percent: 0,
        });

        let updates_dir = self.store.dir().join("updates");
        let prog_tx = self.update_prog_tx.clone();
        let done_tx = self.update_done_tx.clone();
        let ctx_prog = ctx.clone();
        let ctx_done = ctx.clone();

        self.rt.spawn(async move {
            let res = download_update_with_progress(
                &url,
                asset_name.as_deref(),
                &updates_dir,
                |p| {
                    let _ = prog_tx.send(p);
                    ctx_prog.request_repaint();
                },
            )
            .await
            .map_err(|e| e.to_string());
            let _ = done_tx.send(res);
            ctx_done.request_repaint();
        });
    }

    fn show_toast(&mut self, msg: impl Into<String>, ctx: &egui::Context) {
        self.toast = Some((msg.into(), Instant::now()));
        ctx.request_repaint();
    }

    fn toggle_like(&mut self, track: &Track, ctx: &egui::Context) {
        if let Ok((now_liked, updated)) = self.store.toggle_like(track.clone()) {
            self.liked_ids = updated.iter().map(|t| t.id.clone()).collect();
            self.liked = updated;
            self.last_overlay_fp = None;
            self.show_toast(
                if now_liked {
                    "Added to Liked Songs"
                } else {
                    "Removed from Liked Songs"
                },
                ctx,
            );
        }
    }

    /// Triggers an on-demand Lyrics lookup when the user is viewing `ActiveView::Lyrics`.
    fn ensure_lyrics_for_track(&mut self, track: &Track, ctx: &egui::Context) {
        if self.lyrics_cache.contains(&track.id) {
            return;
        }
        if self.lyrics_loading_track_id.as_deref() == Some(track.id.as_str()) {
            return;
        }

        self.lyrics_generation = self.lyrics_generation.wrapping_add(1);
        let generation = self.lyrics_generation;
        self.lyrics_loading_track_id = Some(track.id.clone());

        let provider = Arc::clone(&self.provider);
        let tx = self.lyrics_tx.clone();
        let ctx_clone = ctx.clone();
        let track_id = track.id.clone();
        let title = track.title.clone();
        let artist = track.artist.clone();
        let duration_secs = track.duration_secs;

        self.rt.spawn(async move {
            let data = fetch_lyrics(
                &provider.innertube,
                &track_id,
                &title,
                &artist,
                duration_secs,
            )
            .await;
            let _ = tx.send(LyricsCompleted {
                generation,
                track_id,
                data,
            });
            ctx_clone.request_repaint();
        });
    }

    fn track_window_and_view_state(&mut self, ctx: &egui::Context) {
        if self.window_visible && !self.overlay_expanded {
            let (inner_rect, outer_rect, maximized, minimized) = ctx.input(|i| {
                let vp = i.viewport();
                (vp.inner_rect, vp.outer_rect, vp.maximized, vp.minimized)
            });
            if !minimized.unwrap_or(false) {
                let is_max = maximized.unwrap_or(false);
                let mut next = self.tracked_window_state.clone().unwrap_or(WindowState {
                    x: None,
                    y: None,
                    width: 1080.0,
                    height: 700.0,
                    maximized: false,
                });
                next.maximized = is_max;
                if !is_max
                    && let Some(ir) = inner_rect
                    && ir.width() >= 700.0
                    && ir.height() >= 480.0
                {
                    next.width = ir.width().round();
                    next.height = ir.height().round();
                    if let Some(or) = outer_rect
                        && or.min.x > -10_000.0
                        && or.min.y > -10_000.0
                    {
                        next.x = Some(or.min.x.round());
                        next.y = Some(or.min.y.round());
                    }
                }
                if self.tracked_window_state.as_ref() != Some(&next) {
                    self.tracked_window_state = Some(next);
                }
            }
        }

        let cur_view_key = persistable_view_key(&self.view).or_else(|| self.persisted_view_key.clone());
        let dirty = self.tracked_window_state != self.persisted_window_state
            || cur_view_key != self.persisted_view_key
            || self.show_queue_drawer != self.persisted_queue_drawer;

        if dirty {
            let since = *self.ui_state_dirty_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_secs(1) {
                self.flush_window_and_view_state(false);
            } else {
                ctx.request_repaint_after(Duration::from_millis(1050));
            }
        } else {
            self.ui_state_dirty_since = None;
        }
    }

    fn flush_window_and_view_state(&mut self, synchronous: bool) {
        let cur_view_key =
            persistable_view_key(&self.view).or_else(|| self.persisted_view_key.clone());
        let dirty = self.tracked_window_state != self.persisted_window_state
            || cur_view_key != self.persisted_view_key
            || self.show_queue_drawer != self.persisted_queue_drawer;
        if !dirty {
            self.ui_state_dirty_since = None;
            return;
        }

        self.persisted_window_state = self.tracked_window_state.clone();
        self.persisted_view_key = cur_view_key.clone();
        self.persisted_queue_drawer = self.show_queue_drawer;
        self.ui_state_dirty_since = None;

        let store = Arc::clone(&self.store);
        let win_state = self.persisted_window_state.clone();
        let queue_drawer = self.persisted_queue_drawer;

        let persist = move || {
            let mut cfg = store.load_app_settings();
            cfg.window = win_state;
            cfg.last_view = cur_view_key;
            cfg.show_queue_drawer = queue_drawer;
            let _ = store.save_app_settings(&cfg);
        };

        if synchronous {
            persist();
        } else {
            self.rt.spawn_blocking(persist);
        }
    }

    fn toggle_play_pause_or_resume(&mut self, ctx: &egui::Context) {
        if let Some((track, pos)) = self.pending_resume_track.take() {
            self.scan_cjk_text(&track.title, ctx);
            self.scan_cjk_text(&track.artist, ctx);
            self.dragging_seek_secs = None;
            let effective_quality = resolve_effective_bitrate(self.user_bitrate_pref, &track);
            self.audio
                .play_track_at(track.clone(), effective_quality, pos, true);
            self.populate_up_next_if_needed(&track, ctx);
            self.last_overlay_fp = None;
            self.session_dirty = true;
            return;
        }
        let snap = self.audio.snapshot();
        if snap.track.is_some() {
            self.audio.toggle_play_pause();
            self.session_dirty = true;
        } else if let Some(first) = self.queue.current_track().cloned() {
            self.start_playing_track(first, false, ctx);
        }
    }

    fn seek_or_update_resume(&mut self, target_secs: f64, ctx: &egui::Context) {
        self.dragging_seek_secs = None;
        let target = target_secs.max(0.0);
        if let Some((track, _)) = self.pending_resume_track.take() {
            self.scan_cjk_text(&track.title, ctx);
            self.scan_cjk_text(&track.artist, ctx);
            let effective_quality = resolve_effective_bitrate(self.user_bitrate_pref, &track);
            self.audio
                .play_track_at(track.clone(), effective_quality, target, true);
            self.populate_up_next_if_needed(&track, ctx);
        } else {
            self.audio.seek(target);
        }
        self.last_overlay_fp = None;
        self.session_dirty = true;
    }

    fn save_playback_session(&mut self, synchronous: bool) {
        let snap = self.audio.snapshot();
        let (track, position_secs) = if let Some((ref t, pos)) = self.pending_resume_track {
            (Some(t.clone()), pos)
        } else {
            (snap.track.clone(), snap.position_secs)
        };
        let session = PlaybackSession {
            track,
            position_secs,
            volume: snap.volume.clamp(0.0, 1.0),
            queue: self.queue.snapshot_capped(100),
            recent_played_ids: self.recent_played_ids.iter().cloned().collect(),
        };
        self.last_session_save = Instant::now();
        self.session_dirty = false;

        let store = Arc::clone(&self.store);
        let persist = move || {
            let _ = store.save_session(&session);
        };
        if synchronous {
            persist();
        } else {
            self.rt.spawn_blocking(persist);
        }
    }

    fn hide_to_tray(
        &mut self,
        ctx: &egui::Context,
        restore_prev_fg_if_overlay_opened: bool,
        clear_overlay_session: bool,
    ) {
        self.flush_window_and_view_state(false);
        self.save_playback_session(false);
        self.window_visible = false;
        self.overlay_typing_active = false;
        self.hide_suggestions();
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        if clear_overlay_session {
            self.overlay.on_main_hidden(restore_prev_fg_if_overlay_opened);
        } else {
            self.overlay.set_main_overlay_styles(false, false);
        }
        // RAM discipline: drop all GPU thumbnail textures and trim Windows working set ONCE.
        self.thumbs.clear();
        if !self.trimmed_while_hidden {
            self.trimmed_while_hidden = true;
            trim_working_set_once();
        }
    }

    fn show_main_window(
        &mut self,
        ctx: &egui::Context,
        focus_search: bool,
        overlay_browse: bool,
        from_overlay: bool,
    ) {
        self.window_visible = true;
        self.trimmed_while_hidden = false;
        self.overlay_typing_active = from_overlay && focus_search;
        if !from_overlay {
            self.overlay.set_main_overlay_styles(false, false);
            self.overlay.on_main_shown_externally();
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        if !overlay_browse {
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        if focus_search {
            self.focus_search_next_frame = true;
        }
    }

    fn drain_platform_events(&mut self, ctx: &egui::Context) {
        let events: Vec<PlatformEvent> = self.platform_rx.try_iter().collect();
        for ev in events {
            match ev {
                PlatformEvent::TogglePlayPause => {
                    self.toggle_play_pause_or_resume(ctx);
                }
                PlatformEvent::NextTrack => {
                    self.play_next_track(false, ctx);
                }
                PlatformEvent::PrevTrack => {
                    let pos = self.audio.snapshot().position_secs;
                    self.play_prev_track(pos, ctx);
                }
                PlatformEvent::StopPlayback => {
                    self.pending_resume_track = None;
                    self.dragging_seek_secs = None;
                    self.audio.stop();
                    self.session_dirty = true;
                }
                PlatformEvent::TrackEnded => {
                    self.play_next_track(true, ctx);
                }
                PlatformEvent::Seek(secs) => {
                    self.seek_or_update_resume(secs, ctx);
                }
                PlatformEvent::SetVolume(v) => {
                    let clamped = v.clamp(0.0, 1.0);
                    if clamped > 0.01 {
                        self.last_nonzero_volume = clamped;
                    }
                    self.audio.set_volume(clamped);
                    self.last_overlay_fp = None;
                    self.session_dirty = true;
                }
                PlatformEvent::ToggleShuffle => {
                    self.queue.toggle_shuffle();
                    self.last_overlay_fp = None;
                    self.session_dirty = true;
                }
                PlatformEvent::CycleRepeat => {
                    self.queue.cycle_repeat();
                    self.last_overlay_fp = None;
                    self.session_dirty = true;
                }
                PlatformEvent::PlayPlaylist(id) => {
                    if id == LIKED_PLAYLIST_ID {
                        let tracks = self.liked.clone();
                        if !tracks.is_empty() {
                            self.play_from_list(
                                &tracks,
                                0,
                                Some(LIKED_PLAYLIST_ID.to_string()),
                                QueueSource::Liked,
                                ctx,
                            );
                        }
                    } else if let Some(pl) = self.playlists.iter().find(|p| p.id == id).cloned()
                        && !pl.tracks.is_empty()
                    {
                        self.play_from_list(
                            &pl.tracks,
                            0,
                            Some(pl.id),
                            QueueSource::Playlist,
                            ctx,
                        );
                    }
                }
                PlatformEvent::ToggleOverlay => {
                    self.overlay.toggle_from_hotkey();
                    self.last_overlay_fp = None;
                }
                PlatformEvent::OverlayOpacityChanged(op) => {
                    self.settings_modal.overlay_opacity = op;
                }
                PlatformEvent::ShowMainWindow {
                    focus_search,
                    overlay_browse,
                } => {
                    self.show_main_window(ctx, focus_search, overlay_browse, true);
                }
                PlatformEvent::ActivateMainWindow => {
                    self.show_main_window(ctx, false, false, false);
                    if let Some(hwnd) = self.main_hwnd {
                        focus_main_window_hwnd(hwnd);
                    }
                }
                PlatformEvent::HideMainWindowToTray => {
                    self.hide_to_tray(ctx, false, false);
                }
                PlatformEvent::ToggleMainWindow => {
                    if self.window_visible {
                        self.hide_to_tray(ctx, false, true);
                    } else {
                        self.show_main_window(ctx, false, false, false);
                    }
                }
                PlatformEvent::Quit => {
                    self.flush_window_and_view_state(true);
                    self.save_playback_session(true);
                    self.quitting = true;
                    self.audio.stop();
                    self.overlay.destroy();
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }

    fn poll_background(&mut self, ctx: &egui::Context) {
        if self.window_visible {
            self.thumbs.poll_uploads(ctx);
        }

        while let Ok(done) = self.search_rx.try_recv() {
            if done.generation != self.search_generation {
                continue;
            }
            self.search_loading = false;
            match done.result {
                Ok(resp) => {
                    if let Some(ref a) = resp.top_artist {
                        self.scan_cjk_text(&a.name, ctx);
                    }
                    for a in &resp.artists {
                        self.scan_cjk_text(&a.name, ctx);
                    }
                    self.scan_cjk_tracks(&resp.songs, ctx);
                    let cache_key = format!(
                        "{}:{}",
                        self.search_mode.as_str(),
                        done.query.to_ascii_lowercase()
                    );
                    self.search_cache
                        .put(cache_key, (Instant::now(), resp.clone()));
                    self.search_error = None;
                    self.search_results = Some(resp);
                }
                Err(err) => {
                    self.search_error = Some(format!("Search failed for \"{}\": {err}", done.query));
                }
            }
        }

        while let Ok(sug) = self.suggest_rx.try_recv() {
            if sug.generation != self.suggest_generation {
                continue;
            }
            if self.search_query.trim().eq_ignore_ascii_case(&sug.query) {
                for s in &sug.items {
                    self.scan_cjk_text(s, ctx);
                }
                self.suggestions = sug.items;
                self.active_suggestion_idx = None;
                self.suggestions_open = !self.suggestions.is_empty();
            }
        }

        while let Ok(rec) = self.recommended_rx.try_recv() {
            self.recommended_loading = false;
            self.recommended_loaded = true;
            self.scan_cjk_tracks(&rec, ctx);
            self.recommended_tracks = rec;
        }

        while let Ok(feed) = self.feed_rx.try_recv() {
            self.scan_cjk_tracks(&feed.tracks, ctx);
            match feed.kind {
                FeedKind::Live => {
                    self.live_loading = false;
                    self.live_loaded = true;
                    self.live_tracks = feed.tracks;
                }
                FeedKind::Podcast => {
                    self.podcast_loading = false;
                    self.podcast_loaded = true;
                    self.podcast_tracks = feed.tracks;
                }
            }
        }

        while let Ok(done) = self.lyrics_rx.try_recv() {
            if self.lyrics_loading_track_id.as_deref() == Some(done.track_id.as_str())
                && done.generation == self.lyrics_generation
            {
                self.lyrics_loading_track_id = None;
            }
            if let Some(ref lyr) = done.data {
                for line in &lyr.lines {
                    self.scan_cjk_text(&line.text, ctx);
                }
            }
            self.lyrics_cache.put(done.track_id, done.data);
        }

        while let Ok(done) = self.artist_rx.try_recv() {
            if done.generation != self.artist_generation {
                continue;
            }
            self.artist_loading = false;
            match done.result {
                Ok(page) => {
                    self.scan_cjk_text(&page.name, ctx);
                    self.scan_cjk_tracks(&page.top_songs, ctx);
                    for alb in &page.albums {
                        self.scan_cjk_text(&alb.title, ctx);
                    }
                    for rel in &page.related_artists {
                        self.scan_cjk_text(&rel.name, ctx);
                    }
                    self.artist_error = None;
                    self.artist_page = Some(page);
                }
                Err(err) => {
                    self.artist_error = Some(format!("Failed loading artist page: {err}"));
                }
            }
        }

        while let Ok(catalog) = self.home_catalog_rx.try_recv() {
            self.trending_loading = false;
            self.trending_loaded = true;
            self.home_loaded_at = Some(Instant::now());
            for shelf in &catalog.shelves {
                self.scan_cjk_text(&shelf.title, ctx);
                for card in &shelf.items {
                    self.scan_cjk_text(&card.title, ctx);
                    self.scan_cjk_text(&card.subtitle, ctx);
                }
            }
            self.scan_cjk_tracks(&catalog.trending, ctx);
            self.home_shelves = catalog.shelves;
            self.trending_tracks = catalog.trending;
        }

        while let Ok(done) = self.quick_play_rx.try_recv() {
            if done.generation != self.quick_play_generation {
                continue;
            }
            self.quick_play_loading_card_id = None;
            if !done.tracks.is_empty() {
                self.scan_cjk_tracks(&done.tracks, ctx);
                self.play_from_list(&done.tracks, 0, None, done.source, ctx);
            }
        }

        while let Ok(done) = self.remote_playlist_rx.try_recv() {
            if done.generation != self.remote_playlist_generation {
                continue;
            }
            self.remote_playlist_loading = false;
            match done.result {
                Ok(pl) => {
                    self.scan_cjk_text(&pl.name, ctx);
                    self.scan_cjk_tracks(&pl.tracks, ctx);
                    self.remote_playlist_error = None;
                    self.remote_playlist = Some(pl);
                }
                Err(err) => {
                    self.remote_playlist_error =
                        Some(format!("Failed loading YouTube Music playlist: {err}"));
                }
            }
        }

        while let Ok(done) = self.album_rx.try_recv() {
            if done.generation != self.album_generation {
                continue;
            }
            self.album_loading = false;
            match done.result {
                Ok(page) => {
                    self.scan_cjk_text(&page.title, ctx);
                    self.scan_cjk_text(&page.artist, ctx);
                    self.scan_cjk_tracks(&page.tracks, ctx);
                    self.album_error = None;
                    self.album_page = Some(page);
                }
                Err(err) => {
                    self.album_error = Some(format!("Failed loading album page: {err}"));
                }
            }
        }

        while let Ok(done) = self.radio_rx.try_recv() {
            if done.generation != self.radio_generation {
                continue;
            }
            self.radio_loading = false;
            self.scan_cjk_tracks(&done.response.tracks, ctx);
            if !done.response.chips.is_empty() {
                for c in &done.response.chips {
                    self.scan_cjk_text(&c.label, ctx);
                }
                self.radio_chips = done.response.chips;
            }
            match done.kind {
                RadioRequestKind::StartFromTrack(seed) => {
                    if self
                        .queue
                        .current_track()
                        .is_some_and(|cur| cur.id == seed.id)
                    {
                        let exclude = self.recent_played_set(Some(&seed.id));
                        let added =
                            self.queue
                                .append_filtered(done.response.tracks.clone(), &exclude, true, None);
                        if added == 0 {
                            self.queue.append_unique(done.response.tracks);
                        }
                    }
                }
                RadioRequestKind::StartFromPlaylist => {
                    if let Some(first) = done.response.tracks.first().cloned() {
                        self.radio_seed_video_id = Some(first.id.clone());
                        self.queue.set_source(QueueSource::Songs);
                        if let Some(started) =
                            self.queue.set_queue(done.response.tracks, 0, None)
                        {
                            self.start_playing_track(started, false, ctx);
                        }
                    }
                }
                RadioRequestKind::TuneChip => {
                    self.active_radio_chip_params = done.selected_chip_params;
                    self.queue.replace_upcoming(done.response.tracks);
                }
                RadioRequestKind::PopulateUpNext(seed_id) => {
                    if let Some(params) = done.selected_chip_params {
                        self.active_radio_chip_params = Some(params);
                    }
                    if self
                        .queue
                        .current_track()
                        .is_some_and(|cur| cur.id == seed_id)
                    {
                        let exclude = self.recent_played_set(Some(&seed_id));
                        let added =
                            self.queue
                                .append_filtered(done.response.tracks.clone(), &exclude, true, None);
                        if added == 0 {
                            self.queue.append_unique(done.response.tracks);
                        }
                    }
                }
                RadioRequestKind::AutoPlayNext(seed_id) => {
                    self.auto_play_next_inflight = false;
                    if self
                        .queue
                        .current_track()
                        .is_some_and(|cur| cur.id == seed_id)
                    {
                        let exclude = self.recent_played_set(Some(&seed_id));
                        let added = self.queue.append_filtered(
                            done.response.tracks.clone(),
                            &exclude,
                            true,
                            None,
                        );
                        if added == 0 {
                            let fallback: Vec<Track> = done
                                .response
                                .tracks
                                .into_iter()
                                .filter(|t| t.id != seed_id)
                                .collect();
                            self.queue.append_unique(fallback);
                        }
                        if let Some(next) = self.queue.next_track(true) {
                            self.start_playing_track(next, true, ctx);
                        }
                    }
                }
            }
        }

        while let Ok(up) = self.up_next_rx.try_recv() {
            if up.generation != self.up_next_generation {
                continue;
            }
            if up.auto_play_next {
                self.auto_play_next_inflight = false;
            }
            self.scan_cjk_tracks(&up.tracks, ctx);
            if self
                .queue
                .current_track()
                .is_some_and(|cur| cur.id == up.seed_id)
            {
                let exclude = self.recent_played_set(Some(&up.seed_id));
                let cap = if up.source == QueueSource::Podcast {
                    Some(PODCAST_UPNEXT_MAX)
                } else {
                    None
                };
                let shuffle_ok = up.source == QueueSource::Live;
                let added = self.queue.append_filtered(
                    up.tracks.clone(),
                    &exclude,
                    shuffle_ok,
                    cap,
                );
                if added == 0 && up.auto_play_next {
                    let fallback: Vec<Track> = up
                        .tracks
                        .into_iter()
                        .filter(|t| t.id != up.seed_id)
                        .collect();
                    self.queue.append_unique(fallback);
                }
                if up.auto_play_next
                    && let Some(next) = self.queue.next_track(true)
                {
                    self.start_playing_track(next, true, ctx);
                }
            }
        }

        while let Ok(res) = self.update_check_rx.try_recv() {
            self.settings_modal.update_checking = false;
            match res {
                Ok(info) => {
                    self.settings_modal.update_error = None;
                    self.settings_modal.update_info = Some(info);
                }
                Err(err) => {
                    self.settings_modal.update_error = Some(err);
                }
            }
        }

        while let Ok(prog) = self.update_prog_rx.try_recv() {
            self.settings_modal.update_progress = Some(prog);
        }

        while let Ok(done) = self.update_done_rx.try_recv() {
            self.settings_modal.update_downloading = false;
            self.settings_modal.update_progress = None;
            match done {
                Ok(path) => match launch_downloaded_update(&path) {
                    Ok(()) => {
                        self.settings_modal.update_error = None;
                        let is_exe = path
                            .extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
                        if is_exe {
                            // Exit cleanly immediately so the silent installer can overwrite
                            // MioTune.exe without a file lock and auto-relaunch the new version.
                            self.quitting = true;
                            self.audio.stop();
                            self.overlay.destroy();
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        } else {
                            self.settings_modal.update_status_msg = Some(format!(
                                "Opened update package: {}",
                                path.file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("update")
                            ));
                        }
                    }
                    Err(e) => {
                        self.settings_modal.update_error = Some(e.to_string());
                    }
                },
                Err(err) => {
                    self.settings_modal.update_error = Some(err);
                }
            }
        }

        while let Ok(prog) = self.import_prog_rx.try_recv() {
            self.scan_cjk_text(&prog.playlist_name, ctx);
            self.scan_cjk_text(&prog.current_track, ctx);
            self.import_ui.progress = Some(prog);
        }

        while let Ok(done) = self.import_done_rx.try_recv() {
            self.import_ui.is_importing = false;
            self.import_ui.progress = None;
            self.import_cancel = None;
            match done {
                Ok(res) => {
                    self.import_ui.last_error = None;
                    self.import_ui.show_unmatched = !res.unmatched.is_empty();
                    self.import_ui.last_result = Some(res);
                    self.refresh_library_cache();
                }
                Err(err) => {
                    self.import_ui.last_error = Some(err);
                }
            }
        }

        while let Ok(picked) = self.csv_pick_rx.try_recv() {
            if let Some(path) = picked {
                if self.import_ui.csv_playlist_name.trim().is_empty()
                    && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                {
                    let clean = stem.replace(['_', '-'], " ");
                    self.import_ui.csv_playlist_name = clean;
                }
                self.import_ui.csv_path = Some(path);
            }
        }

        while let Ok(fb) = self.piped_save_rx.try_recv() {
            self.settings_modal.piped_feedback = Some(fb);
        }
    }

    fn sync_overlay(&mut self, snap: &PlaybackSnapshot) {
        let playlist_sig = self.liked.len() * 131
            + self
                .playlists
                .iter()
                .map(|p| p.id.len() + p.name.len() * 7 + p.tracks.len() * 17)
                .sum::<usize>();

        let fp = OverlaySyncFingerprint {
            track_id: snap.track.as_ref().map(|t| t.id.clone()),
            is_playing: matches!(snap.status, PlaybackStatus::Playing),
            volume_pct: (snap.volume * 100.0).round() as i32,
            shuffle: self.queue.shuffle_enabled(),
            repeat: self.queue.repeat_mode(),
            active_playlist_id: self.queue.active_playlist_id().map(ToString::to_string),
            playlist_sig,
            duration_sec: snap.duration_secs.round() as i64,
        };

        let periodic_sync = self.overlay.is_visible()
            && fp.is_playing
            && self.last_overlay_pos_sync.elapsed() >= Duration::from_secs(2);

        if self.last_overlay_fp.as_ref() == Some(&fp) && !periodic_sync {
            return;
        }

        let mut overlay_playlists = Vec::with_capacity(self.playlists.len() + 1);
        if !self.liked.is_empty() {
            overlay_playlists.push(OverlayPlaylistItem {
                id: LIKED_PLAYLIST_ID.to_string(),
                name: "Liked Songs".to_string(),
                track_count: self.liked.len(),
                is_liked: true,
            });
        }
        for pl in &self.playlists {
            overlay_playlists.push(OverlayPlaylistItem {
                id: pl.id.clone(),
                name: pl.name.clone(),
                track_count: pl.tracks.len(),
                is_liked: false,
            });
        }

        let (title, artist, thumbnail) = match &snap.track {
            Some(t) => (t.title.clone(), t.artist.clone(), t.thumbnail.clone()),
            None => (String::new(), String::new(), String::new()),
        };

        self.overlay.sync_playback(OverlaySyncPayload {
            title,
            artist,
            thumbnail,
            duration_secs: snap.duration_secs.max(0.0),
            position_secs: snap.position_secs.max(0.0),
            is_playing: fp.is_playing,
            volume: snap.volume,
            shuffle_enabled: fp.shuffle,
            repeat_mode: fp.repeat.as_str().to_string(),
            active_playlist_id: fp.active_playlist_id.clone(),
            playlists: overlay_playlists,
        });

        self.last_overlay_fp = Some(fp);
        self.last_overlay_pos_sync = Instant::now();
    }

    fn handle_modal_actions(&mut self, actions: Vec<ModalAction>, ctx: &egui::Context) {
        for act in actions {
            match act {
                ModalAction::ToggleTrackInPlaylist { playlist_id, track } => {
                    if let Ok((added, updated)) =
                        self.store.toggle_track_in_playlist(&playlist_id, track)
                    {
                        let pl_name = updated
                            .iter()
                            .find(|p| p.id == playlist_id)
                            .map(|p| p.name.clone())
                            .unwrap_or_else(|| "playlist".to_string());
                        self.playlists = updated;
                        self.last_overlay_fp = None;
                        self.show_toast(
                            if added {
                                format!("Added to \"{pl_name}\"")
                            } else {
                                format!("Removed from \"{pl_name}\"")
                            },
                            ctx,
                        );
                    }
                }
                ModalAction::CreatePlaylistAndAdd { name, track } => {
                    if let Ok((created, updated)) = self.store.create_playlist(&name, Some(track)) {
                        self.playlists = updated;
                        self.last_overlay_fp = None;
                        self.show_toast(format!("Created & added to \"{}\"", created.name), ctx);
                    }
                }
                ModalAction::ApplyOverlaySettings { enabled, shortcut } => {
                    match normalize_and_validate_shortcut(&shortcut) {
                        Ok(norm) => {
                            let reg_res = if let Some(ref mut hk) = self.hotkeys {
                                hk.set_overlay_hotkey(enabled, &norm)
                            } else {
                                Ok(())
                            };
                            match reg_res {
                                Ok(()) => {
                                    let cfg = self
                                        .overlay
                                        .update_config_settings(enabled, norm.clone());
                                    self.settings_modal.overlay_enabled = cfg.enabled;
                                    self.settings_modal.overlay_shortcut_input = cfg.shortcut;
                                    self.settings_modal.shortcut_feedback = Some(Ok(if enabled {
                                        format!("Overlay shortcut active: {norm}")
                                    } else {
                                        "Native Overlay disabled".to_string()
                                    }));
                                }
                                Err(err) => {
                                    self.settings_modal.shortcut_feedback = Some(Err(err));
                                }
                            }
                        }
                        Err(err) => {
                            self.settings_modal.shortcut_feedback = Some(Err(err));
                        }
                    }
                }
                ModalAction::SetOverlayOpacity(op) => {
                    let cfg = self.overlay.set_opacity(op);
                    self.settings_modal.overlay_opacity = cfg.opacity;
                }
                ModalAction::SetCacheLimitMb(mb) => {
                    let clean_mb = sanitize_cache_limit_mb(mb);
                    self.cache.set_max_bytes(clean_mb * 1024 * 1024);
                    self.settings_modal.cache_limit_mb = clean_mb;
                    self.settings_modal.cache_summary = format_cache_summary(&self.cache);
                    let store = Arc::clone(&self.store);
                    self.rt.spawn_blocking(move || {
                        let mut app_cfg = store.load_app_settings();
                        app_cfg.cache_limit_mb = clean_mb;
                        let _ = store.save_app_settings(&app_cfg);
                    });
                }
                ModalAction::ClearAudioCache => {
                    self.cache.clear();
                    self.settings_modal.cache_summary = format_cache_summary(&self.cache);
                }
                ModalAction::SavePipedInstances(text) => {
                    let urls: Vec<String> = text
                        .lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .map(ToString::to_string)
                        .collect();
                    let provider = Arc::clone(&self.provider);
                    let store = Arc::clone(&self.store);
                    let tx = self.piped_save_tx.clone();
                    let ctx_clone = ctx.clone();
                    self.rt.spawn(async move {
                        let res = match provider.piped.set_instances(urls).await {
                            Ok(saved) => {
                                let count = saved.len();
                                let mut app_cfg = store.load_app_settings();
                                app_cfg.piped_instances = Some(saved);
                                let _ = store.save_app_settings(&app_cfg);
                                Ok(format!("Saved {count} Piped instance(s)"))
                            }
                            Err(e) => Err(e.to_string()),
                        };
                        let _ = tx.send(res);
                        ctx_clone.request_repaint();
                    });
                }
                ModalAction::StartLinkImport { url, target } => {
                    self.start_link_import(url, target, ctx);
                }
                ModalAction::PickCsvFile => {
                    let tx = self.csv_pick_tx.clone();
                    let hwnd = self.main_hwnd;
                    let ctx_clone = ctx.clone();
                    std::thread::spawn(move || {
                        let picked = pick_csv_file_dialog(hwnd);
                        let _ = tx.send(picked);
                        ctx_clone.request_repaint();
                    });
                }
                ModalAction::StartCsvImport {
                    path,
                    playlist_name,
                    target,
                } => {
                    self.start_csv_import(path, playlist_name, target, ctx);
                }
                ModalAction::CancelImport => {
                    if let Some(ref flag) = self.import_cancel {
                        flag.store(true, Ordering::SeqCst);
                    }
                }
                ModalAction::SearchUnmatchedQuery(query) => {
                    self.search_query = query;
                    self.search_mode = SearchMode::Songs;
                    self.trigger_search(ctx);
                }
                ModalAction::DismissImportResult => {
                    self.import_ui.last_result = None;
                    self.import_ui.show_unmatched = false;
                }
                ModalAction::UpdateEq(eq_cfg) => {
                    let clean = eq_cfg.sanitized();
                    self.settings_modal.eq = clean.clone();
                    self.eq_handle.set(clean.clone());
                    let store = Arc::clone(&self.store);
                    self.rt.spawn_blocking(move || {
                        let mut app_cfg = store.load_app_settings();
                        app_cfg.eq = clean;
                        let _ = store.save_app_settings(&app_cfg);
                    });
                }
                ModalAction::CheckForUpdates => {
                    self.check_for_updates_manual(ctx);
                }
                ModalAction::DownloadAndInstallUpdate { url, asset_name } => {
                    self.start_update_download(url, asset_name, ctx);
                }
                ModalAction::OpenExternalUrl(url) => {
                    open_url_in_browser(&url);
                }
            }
        }
    }

    fn start_link_import(&mut self, url: String, target: ImportTarget, ctx: &egui::Context) {
        if self.import_ui.is_importing {
            return;
        }
        let cancel = new_cancel_flag();
        self.import_cancel = Some(Arc::clone(&cancel));
        self.import_ui.is_importing = true;
        self.import_ui.last_error = None;
        self.import_ui.last_result = None;
        self.import_ui.show_link_panel = false;

        let provider = Arc::clone(&self.provider);
        let store = Arc::clone(&self.store);
        let prog_tx = self.import_prog_tx.clone();
        let done_tx = self.import_done_tx.clone();
        let ctx_prog = ctx.clone();
        let ctx_done = ctx.clone();

        self.rt.spawn(async move {
            let res = import_external_link(&provider, &store, &url, target, &cancel, |ev| {
                let _ = prog_tx.send(ev);
                ctx_prog.request_repaint();
            })
            .await
            .map_err(|e| e.to_string());
            let _ = done_tx.send(res);
            ctx_done.request_repaint();
        });
    }

    fn start_csv_import(
        &mut self,
        path: PathBuf,
        playlist_name: String,
        target: ImportTarget,
        ctx: &egui::Context,
    ) {
        if self.import_ui.is_importing {
            return;
        }
        let cancel = new_cancel_flag();
        self.import_cancel = Some(Arc::clone(&cancel));
        self.import_ui.is_importing = true;
        self.import_ui.last_error = None;
        self.import_ui.last_result = None;
        self.import_ui.show_csv_panel = false;

        let provider = Arc::clone(&self.provider);
        let store = Arc::clone(&self.store);
        let prog_tx = self.import_prog_tx.clone();
        let done_tx = self.import_done_tx.clone();
        let ctx_prog = ctx.clone();
        let ctx_done = ctx.clone();

        self.rt.spawn(async move {
            let text_res = tokio::fs::read_to_string(&path)
                .await
                .map_err(|e| format!("Failed reading CSV file: {e}"));
            let res = match text_res {
                Ok(csv_text) => import_csv_content(
                    &provider,
                    &store,
                    &csv_text,
                    playlist_name,
                    target,
                    &cancel,
                    |ev| {
                        let _ = prog_tx.send(ev);
                        ctx_prog.request_repaint();
                    },
                )
                .await
                .map_err(|e| e.to_string()),
                Err(e) => Err(e),
            };
            let _ = done_tx.send(res);
            ctx_done.request_repaint();
        });
    }

    // -------------------------------------------------------------------------
    // Topbar (100% edge-to-edge, `#030303`)
    // -------------------------------------------------------------------------
    fn render_top_bar(&mut self, ui: &mut egui::Ui, snap: &PlaybackSnapshot) {
        let ctx = ui.ctx().clone();
        ui.set_min_width(ui.available_width());
        let bar_w = ui.available_width();
        let search_input_id = ui.make_persistent_id("miotune_global_search_input");
        let had_search_focus = ctx.memory(|m| m.has_focus(search_input_id));
        let enter_pressed = ui.input(|i| i.key_pressed(Key::Enter));
        let down_pressed = had_search_focus && ui.input(|i| i.key_pressed(Key::ArrowDown));
        let up_pressed = had_search_focus && ui.input(|i| i.key_pressed(Key::ArrowUp));
        let esc_pressed = had_search_focus && ui.input(|i| i.key_pressed(Key::Escape));

        if self.suggestions_open && !self.suggestions.is_empty() {
            if down_pressed {
                let next = match self.active_suggestion_idx {
                    None => 0,
                    Some(i) => (i + 1) % self.suggestions.len(),
                };
                self.active_suggestion_idx = Some(next);
                self.search_query = self.suggestions[next].clone();
            } else if up_pressed {
                let prev = match self.active_suggestion_idx {
                    None | Some(0) => self.suggestions.len() - 1,
                    Some(i) => i - 1,
                };
                self.active_suggestion_idx = Some(prev);
                self.search_query = self.suggestions[prev].clone();
            } else if esc_pressed {
                self.hide_suggestions();
            }
        }

        let mut search_pill_rect = egui::Rect::NOTHING;
        let mut submit_search = false;
        let mut search_has_focus_now = false;

        ui.horizontal_centered(|ui| {
            ui.set_min_width(bar_w);

            // LEFT: Red brand dot + MioTune wordmark (NO "NATIVE" badge)
            let (brand_rect, brand_resp) =
                ui.allocate_exact_size(vec2(118.0, 34.0), Sense::click());
            let painter = ui.painter();
            paint_brand_dot(painter, pos2(brand_rect.min.x + 12.0, brand_rect.center().y), 10.5);
            painter.text(
                pos2(brand_rect.min.x + 30.0, brand_rect.center().y),
                egui::Align2::LEFT_CENTER,
                "MioTune",
                egui::FontId::proportional(17.5),
                TEXT_PRIMARY,
            );
            if brand_resp.clicked() {
                self.on_home_button_clicked(&ctx);
            }
            if brand_resp.hovered() {
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            }

            ui.add_space(12.0);

            // CENTER: Rounded pill Search box with inline search icon (NO giant red Search button)
            let has_update_badge = self
                .settings_modal
                .update_info
                .as_ref()
                .is_some_and(|i| i.has_update);
            let eq_active = self.settings_modal.eq.preset != EqPreset::Off;
            let is_podcast_auto_low = snap
                .track
                .as_ref()
                .is_some_and(|t| t.media_type.as_deref() == Some("podcast"))
                && self.user_bitrate_pref == BitrateQuality::Normal
                && snap.bitrate == BitrateQuality::Low;
            let overlay_badge_w = if self.overlay_expanded { 186.0 } else { 0.0 };
            let extra_badges_w = overlay_badge_w
                + if has_update_badge { 104.0 } else { 0.0 }
                + if eq_active { 78.0 } else { 0.0 }
                + if is_podcast_auto_low { 76.0 } else { 0.0 };
            let right_controls_w = 186.0 + extra_badges_w;
            let pill_w = (bar_w - 130.0 - right_controls_w - 60.0).clamp(150.0, 440.0);

            let pill_frame = Frame::new()
                .fill(BG_SURFACE_ELEVATED)
                .stroke(Stroke::new(
                    1.0,
                    if had_search_focus {
                        BORDER_STRONG
                    } else {
                        BORDER_SUBTLE
                    },
                ))
                .corner_radius(CornerRadius::same(18))
                .inner_margin(Margin::symmetric(12, 4))
                .show(ui, |ui| {
                    ui.set_width(pill_w);
                    ui.set_height(26.0);
                    ui.horizontal_centered(|ui| {
                        // Subtle mode badge button (cycles Songs / Live / Podcast)
                        let (mode_label, mode_bg, mode_fg) = match self.search_mode {
                            SearchMode::Songs => ("Songs", BG_SURFACE_HOVER, TEXT_SECONDARY),
                            SearchMode::Live => ("Live", ACCENT_RED_SOFT, ACCENT_RED),
                            SearchMode::Podcast => ("Podcast", PODCAST_BLUE_SOFT, PODCAST_BLUE),
                        };
                        let mode_btn = egui::Button::new(
                            RichText::new(mode_label).size(11.0).strong().color(mode_fg),
                        )
                        .fill(mode_bg)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(10))
                        .min_size(vec2(50.0, 20.0));
                        if ui
                            .add(mode_btn)
                            .on_hover_text("Click to switch search category (Songs / Live / Podcast)")
                            .clicked()
                        {
                            self.search_mode = match self.search_mode {
                                SearchMode::Songs => SearchMode::Live,
                                SearchMode::Live => SearchMode::Podcast,
                                SearchMode::Podcast => SearchMode::Songs,
                            };
                            if !self.search_query.trim().is_empty() {
                                submit_search = true;
                            }
                        }

                        let has_text = !self.search_query.is_empty();
                        let trailing_w = if has_text { 50.0 } else { 28.0 };
                        let input_w = (ui.available_width() - trailing_w).max(80.0);
                        let hint = match self.search_mode {
                            SearchMode::Songs => "Search songs, artists, albums... (Ctrl+K)",
                            SearchMode::Live => "Search live sessions & acoustic covers...",
                            SearchMode::Podcast => "Search podcasts & episodes...",
                        };
                        let search_resp = ui.add_sized(
                            vec2(input_w, 24.0),
                            TextEdit::singleline(&mut self.search_query)
                                .id(search_input_id)
                                .frame(Frame::NONE)
                                .hint_text(hint),
                        );
                        if self.focus_search_next_frame {
                            search_resp.request_focus();
                            self.focus_search_next_frame = false;
                        }
                        search_has_focus_now = search_resp.has_focus();

                        // Overlay-expanded typing support: acquire Win32 focus on click/focus
                        if self.overlay_expanded
                            && (search_resp.clicked() || search_resp.gained_focus())
                            && !self.overlay_typing_active
                        {
                            self.overlay_typing_active = true;
                            self.overlay.set_overlay_typing_focus(true);
                        }

                        if search_resp.changed() {
                            let q = self.search_query.clone();
                            self.scan_cjk_text(&q, &ctx);
                            self.schedule_suggestions(&q);
                        }

                        // Robust Enter detection (works even if TextEdit surrenders focus on the same frame)
                        if enter_pressed
                            && (had_search_focus
                                || search_resp.lost_focus()
                                || search_resp.has_focus())
                            && !self.search_query.trim().is_empty()
                        {
                            submit_search = true;
                        }

                        // Clear (×) button when query is non-empty
                        if has_text {
                            let (clr_rect, clr_resp) =
                                ui.allocate_exact_size(vec2(18.0, 22.0), Sense::click());
                            ui.painter().text(
                                clr_rect.center(),
                                egui::Align2::CENTER_CENTER,
                                "×",
                                egui::FontId::proportional(14.0),
                                if clr_resp.hovered() {
                                    TEXT_PRIMARY
                                } else {
                                    TEXT_MUTED
                                },
                            );
                            if clr_resp.hovered() {
                                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if clr_resp.clicked() {
                                self.search_query.clear();
                                self.hide_suggestions();
                                search_resp.request_focus();
                            }
                        }

                        // Inline magnifying glass / spinner button
                        if self.search_loading {
                            ui.spinner();
                        } else {
                            let (icon_rect, icon_resp) =
                                ui.allocate_exact_size(vec2(24.0, 24.0), Sense::click());
                            let col = if icon_resp.hovered() {
                                TEXT_PRIMARY
                            } else {
                                TEXT_SECONDARY
                            };
                            paint_search_icon(ui.painter(), icon_rect.center(), col);
                            if icon_resp.clicked() && !self.search_query.trim().is_empty() {
                                submit_search = true;
                            }
                            if icon_resp.hovered() {
                                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                        }
                    });
                });
            search_pill_rect = pill_frame.response.rect;

            ui.add_space(6.0);

            // Compact circular Refresh button right next to Search pill (refreshes active view)
            let active_loading = self.is_active_view_loading();
            let (ref_rect, ref_resp) =
                ui.allocate_exact_size(vec2(30.0, 30.0), Sense::click());
            if active_loading {
                let mut sp_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(ref_rect)
                        .layout(Layout::centered_and_justified(egui::Direction::LeftToRight)),
                );
                sp_ui.spinner();
            } else {
                if ref_resp.hovered() {
                    ui.painter()
                        .circle_filled(ref_rect.center(), 14.0, BG_SURFACE_HOVER);
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                paint_refresh_icon(
                    ui.painter(),
                    ref_rect.center(),
                    if ref_resp.hovered() {
                        TEXT_PRIMARY
                    } else {
                        TEXT_SECONDARY
                    },
                );
                if ref_resp.on_hover_text("Refresh current page").clicked() {
                    self.refresh_active_view(&ctx);
                }
            }

            // RIGHT: Overlay Mode red indicator (right next to window minimize/close) + Settings + Bitrate
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                // Red OVERLAY MODE badge + quick Mini button at far top-right (right below Minimize/Close)
                if self.overlay_expanded {
                    let mini_btn = egui::Button::new(
                        RichText::new("Mini")
                            .size(11.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    )
                    .fill(ACCENT_RED_SOFT)
                    .stroke(Stroke::new(1.0, ACCENT_RED))
                    .corner_radius(CornerRadius::same(12))
                    .min_size(vec2(44.0, 24.0));
                    if ui
                        .add(mini_btn)
                        .on_hover_text("Collapse back to compact Mini Overlay")
                        .clicked()
                    {
                        self.overlay_typing_active = false;
                        self.overlay.return_to_mini_overlay();
                    }

                    ui.add_space(4.0);

                    Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(0xFF, 0x00, 0x33, 30))
                        .stroke(Stroke::new(1.0, ACCENT_RED))
                        .corner_radius(CornerRadius::same(12))
                        .inner_margin(Margin::symmetric(9, 4))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0;
                                let (dot_rect, _) =
                                    ui.allocate_exact_size(vec2(7.0, 7.0), Sense::hover());
                                ui.painter()
                                    .circle_filled(dot_rect.center(), 3.5, ACCENT_RED);
                                ui.label(
                                    RichText::new("OVERLAY MODE")
                                        .size(11.0)
                                        .strong()
                                        .color(ACCENT_RED),
                                );
                            });
                        })
                        .response
                        .on_hover_text(
                            "Overlay Mode active — always on top. Press Alt+M or close (×) to return.",
                        );

                    ui.add_space(8.0);
                }

                // Settings gear icon button
                let (gear_rect, gear_resp) =
                    ui.allocate_exact_size(vec2(32.0, 32.0), Sense::click());
                if gear_resp.hovered() {
                    ui.painter().circle_filled(gear_rect.center(), 15.0, BG_SURFACE_HOVER);
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                paint_settings_icon(
                    ui.painter(),
                    gear_rect.center(),
                    if self.settings_modal.open || gear_resp.hovered() {
                        TEXT_PRIMARY
                    } else {
                        TEXT_SECONDARY
                    },
                );
                if gear_resp.on_hover_text("Settings").clicked() {
                    self.settings_modal.open = !self.settings_modal.open;
                    self.settings_modal.cache_summary = format_cache_summary(&self.cache);
                    self.settings_modal.shortcut_feedback = None;
                    self.settings_modal.piped_feedback = None;
                }

                ui.add_space(6.0);

                // Segmented Low / Normal quality pill (matches legacy `.quality-toggle`)
                Frame::new()
                    .fill(BG_SURFACE)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(16))
                    .inner_margin(Margin::same(3))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 2.0;
                            let is_normal = snap.bitrate == BitrateQuality::Normal;
                            if ui
                                .add(segmented_quality_btn("Low", !is_normal))
                                .on_hover_text("Low bitrate (~64 kbps, saves bandwidth)")
                                .clicked()
                            {
                                self.set_user_bitrate_preference(BitrateQuality::Low);
                            }
                            if ui
                                .add(segmented_quality_btn("Normal", is_normal))
                                .on_hover_text("Normal bitrate (~128 kbps)")
                                .clicked()
                            {
                                self.set_user_bitrate_preference(BitrateQuality::Normal);
                            }
                        });
                    });

                // Auto-Low indicator when playing a podcast while user's preference is Normal
                if is_podcast_auto_low {
                    ui.add_space(4.0);
                    Frame::new()
                        .fill(PODCAST_BLUE_SOFT)
                        .corner_radius(CornerRadius::same(12))
                        .inner_margin(Margin::symmetric(8, 3))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new("Auto Low")
                                    .size(10.5)
                                    .strong()
                                    .color(PODCAST_BLUE),
                            )
                            .on_hover_text("Podcasts automatically stream in Low bitrate (~64k) and restore Normal for music");
                        });
                }

                // Active EQ quick-jump pill
                if eq_active {
                    ui.add_space(4.0);
                    let eq_btn = egui::Button::new(
                        RichText::new(format!("EQ: {}", self.settings_modal.eq.preset.label()))
                            .size(11.0)
                            .strong()
                            .color(ACCENT_RED),
                    )
                    .fill(ACCENT_RED_SOFT)
                    .stroke(Stroke::new(1.0, ACCENT_RED_DIM))
                    .corner_radius(CornerRadius::same(12));
                    if ui
                        .add(eq_btn)
                        .on_hover_text("Click to configure Sound Equalizer")
                        .clicked()
                    {
                        self.settings_modal.open = true;
                        self.settings_modal.cache_summary = format_cache_summary(&self.cache);
                    }
                }

                // Non-intrusive GitHub Update available pill
                if let Some(ver) = self
                    .settings_modal
                    .update_info
                    .as_ref()
                    .filter(|i| i.has_update)
                    .map(|i| i.latest_version.clone())
                {
                    ui.add_space(4.0);
                    let upd_btn = egui::Button::new(
                        RichText::new(format!("Update v{ver}"))
                            .size(11.0)
                            .strong()
                            .color(SPOTIFY_GREEN_BRIGHT),
                    )
                    .fill(SPOTIFY_GREEN_SOFT)
                    .stroke(Stroke::new(1.0, SPOTIFY_GREEN))
                    .corner_radius(CornerRadius::same(12));
                    if ui.add(upd_btn).clicked() {
                        self.settings_modal.open = true;
                        self.settings_modal.cache_summary = format_cache_summary(&self.cache);
                    }
                }
            });
        });

        // Floating YouTube Music Search Autocomplete Suggestions Dropdown
        let mut clicked_suggestion: Option<String> = None;
        if self.suggestions_open && !self.suggestions.is_empty() && search_pill_rect.width() > 60.0
        {
            let drop_pos = pos2(search_pill_rect.min.x, search_pill_rect.max.y + 4.0);
            let drop_w = search_pill_rect.width();
            let area_resp = egui::Area::new(ui.make_persistent_id("miotune_search_suggestions_dropdown"))
                .order(egui::Order::Foreground)
                .fixed_pos(drop_pos)
                .show(&ctx, |ui| {
                    Frame::new()
                        .fill(BG_SURFACE)
                        .stroke(Stroke::new(1.0, BORDER_STRONG))
                        .corner_radius(CornerRadius::same(12))
                        .inner_margin(Margin::symmetric(6, 6))
                        .show(ui, |ui| {
                            ui.set_width(drop_w - 12.0);
                            for (idx, text) in self.suggestions.iter().enumerate() {
                                let is_sel = self.active_suggestion_idx == Some(idx);
                                let (row_rect, row_resp) = ui.allocate_exact_size(
                                    vec2(ui.available_width(), 32.0),
                                    Sense::click(),
                                );
                                if is_sel || row_resp.hovered() {
                                    ui.painter().rect_filled(
                                        row_rect,
                                        CornerRadius::same(8),
                                        BG_SURFACE_ELEVATED,
                                    );
                                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                paint_search_icon(
                                    ui.painter(),
                                    pos2(row_rect.min.x + 14.0, row_rect.center().y),
                                    TEXT_MUTED,
                                );
                                let text_rect = egui::Rect::from_min_max(
                                    pos2(row_rect.min.x + 30.0, row_rect.min.y),
                                    pos2(row_rect.max.x - 8.0, row_rect.max.y),
                                );
                                let mut text_ui = ui.new_child(
                                    egui::UiBuilder::new()
                                        .max_rect(text_rect)
                                        .layout(Layout::left_to_right(Align::Center)),
                                );
                                text_ui.add(
                                    egui::Label::new(
                                        RichText::new(text).size(13.0).color(TEXT_PRIMARY),
                                    )
                                    .truncate(),
                                );
                                if row_resp.clicked() {
                                    clicked_suggestion = Some(text.clone());
                                }
                            }
                        });
                });

            // Close dropdown if the user clicks outside both the search pill and the dropdown
            if clicked_suggestion.is_none()
                && !search_has_focus_now
                && ctx.input(|i| i.pointer.any_pressed())
            {
                let pointer_pos = ctx.input(|i| i.pointer.interact_pos());
                let inside = pointer_pos.is_some_and(|p| {
                    search_pill_rect.contains(p) || area_resp.response.rect.contains(p)
                });
                if !inside {
                    self.hide_suggestions();
                }
            }
        }

        if let Some(chosen) = clicked_suggestion {
            self.search_query = chosen;
            submit_search = true;
        }
        if submit_search {
            self.trigger_search(&ctx);
        }
    }

    // -------------------------------------------------------------------------
    // Left Sidebar (`196px`, `#080808`)
    // -------------------------------------------------------------------------
    fn render_sidebar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.set_min_width(ui.available_width());

        ui.add_space(8.0);
        if self.sidebar_nav_item(ui, "Home", self.view == ActiveView::Home, None, paint_home_icon) {
            self.on_home_button_clicked(&ctx);
        }
        if self.sidebar_nav_item(ui, "Live", self.view == ActiveView::Live, None, paint_live_icon) {
            self.view = ActiveView::Live;
            self.search_mode = SearchMode::Live;
            self.hide_suggestions();
            if !self.live_loaded && !self.live_loading {
                self.request_feed(FeedKind::Live, &ctx);
            }
        }
        if self.sidebar_nav_item(
            ui,
            "Podcast",
            self.view == ActiveView::Podcast,
            None,
            paint_podcast_icon,
        ) {
            self.view = ActiveView::Podcast;
            self.search_mode = SearchMode::Podcast;
            self.hide_suggestions();
            if !self.podcast_loaded && !self.podcast_loading {
                self.request_feed(FeedKind::Podcast, &ctx);
            }
        }

        ui.add_space(8.0);
        ui.separator();
        ui.add_space(6.0);

        ui.label(
            RichText::new("LIBRARY")
                .size(10.5)
                .strong()
                .color(TEXT_MUTED),
        );
        ui.add_space(4.0);

        let liked_active = self.view == ActiveView::Liked;
        if self.sidebar_nav_item(
            ui,
            "Liked Songs",
            liked_active,
            Some(self.liked.len()),
            |p, c, col| paint_heart_icon(p, c, 15.0, if liked_active { ACCENT_RED } else { col }, true),
        ) {
            self.view = ActiveView::Liked;
            let tracks = self.liked.clone();
            self.scan_cjk_tracks(&tracks, &ctx);
        }

        let playlists_active = self.view == ActiveView::Playlists;
        if self.sidebar_nav_item(
            ui,
            "Playlists",
            playlists_active,
            Some(self.playlists.len()),
            paint_playlist_icon,
        ) {
            self.view = ActiveView::Playlists;
        }

        ui.add_space(8.0);
        ui.separator();
        ui.add_space(6.0);

        ui.horizontal(|ui| {
            ui.label(
                RichText::new("YOUR PLAYLISTS")
                    .size(10.5)
                    .strong()
                    .color(TEXT_MUTED),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (plus_rect, plus_resp) =
                    ui.allocate_exact_size(vec2(20.0, 20.0), Sense::click());
                paint_plus_icon(
                    ui.painter(),
                    plus_rect.center(),
                    if plus_resp.hovered() {
                        TEXT_PRIMARY
                    } else {
                        TEXT_SECONDARY
                    },
                );
                if plus_resp.on_hover_text("Create or Import Playlist").clicked() {
                    self.view = ActiveView::Playlists;
                }
            });
        });
        ui.add_space(4.0);

        let mut selected_pl_id: Option<String> = None;
        ScrollArea::vertical()
            .id_salt("sidebar_playlists")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.playlists.is_empty() {
                    ui.label(
                        RichText::new("No playlists yet")
                            .size(11.5)
                            .color(TEXT_MUTED),
                    );
                }
                for pl in &self.playlists {
                    let is_active =
                        matches!(&self.view, ActiveView::PlaylistDetail(id) if id == &pl.id);
                    let (rect, resp) =
                        ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::click());
                    if is_active {
                        ui.painter()
                            .rect_filled(rect, CornerRadius::same(6), BG_SURFACE_ELEVATED);
                    } else if resp.hovered() {
                        ui.painter()
                            .rect_filled(rect, CornerRadius::same(6), BG_SURFACE);
                    }
                    let inner = rect.shrink2(vec2(8.0, 4.0));
                    let mut child = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(inner)
                            .layout(Layout::left_to_right(Align::Center)),
                    );
                    child.add(
                        egui::Label::new(
                            RichText::new(&pl.name).size(12.5).color(if is_active {
                                TEXT_PRIMARY
                            } else {
                                TEXT_SECONDARY
                            }),
                        )
                        .truncate(),
                    );
                    if resp.clicked() {
                        selected_pl_id = Some(pl.id.clone());
                    }
                    if resp.hovered() {
                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                }
            });

        if let Some(id) = selected_pl_id {
            if let Some(pl) = self.playlists.iter().find(|p| p.id == id).cloned() {
                self.scan_cjk_text(&pl.name, &ctx);
                self.scan_cjk_tracks(&pl.tracks, &ctx);
            }
            self.view = ActiveView::PlaylistDetail(id);
        }
    }

    fn sidebar_nav_item(
        &self,
        ui: &mut egui::Ui,
        label: &str,
        active: bool,
        badge: Option<usize>,
        paint_icon: impl FnOnce(&egui::Painter, egui::Pos2, Color32),
    ) -> bool {
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 36.0), Sense::click());
        let bg = if active {
            BG_SURFACE_ELEVATED
        } else if resp.hovered() {
            BG_SURFACE
        } else {
            Color32::TRANSPARENT
        };
        ui.painter().rect_filled(rect, CornerRadius::same(8), bg);

        let fg = if active { TEXT_PRIMARY } else { TEXT_SECONDARY };
        paint_icon(ui.painter(), pos2(rect.min.x + 18.0, rect.center().y), fg);
        ui.painter().text(
            pos2(rect.min.x + 38.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            egui::FontId::proportional(13.5),
            fg,
        );
        if let Some(count) = badge
            && count > 0
        {
            ui.painter().text(
                pos2(rect.max.x - 10.0, rect.center().y),
                egui::Align2::RIGHT_CENTER,
                count.to_string(),
                egui::FontId::proportional(11.0),
                TEXT_MUTED,
            );
        }
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        resp.clicked()
    }

    // -------------------------------------------------------------------------
    // Optional Right Sidebar (`296px`) — Spotify-style `Now Playing` | `Queue` Tabs
    // -------------------------------------------------------------------------
    fn render_queue_drawer(&mut self, ui: &mut egui::Ui, snap: &PlaybackSnapshot) {
        let ctx = ui.ctx().clone();
        ui.set_min_width(ui.available_width());
        ui.add_space(4.0);

        // Tabbed Header: `Now Playing` | `Queue` + Close `×`
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 14.0;
            for (tab, label) in [
                (RightPanelTab::NowPlaying, "Now Playing".to_string()),
                (
                    RightPanelTab::Queue,
                    if self.queue.is_empty() {
                        "Queue".to_string()
                    } else {
                        format!("Queue ({})", self.queue.len())
                    },
                ),
            ] {
                let active = self.right_panel_tab == tab;
                let resp = ui.add(
                    egui::Label::new(
                        RichText::new(label)
                            .size(13.5)
                            .strong()
                            .color(if active { TEXT_PRIMARY } else { TEXT_SECONDARY }),
                    )
                    .sense(Sense::click()),
                );
                if resp.hovered() {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if active {
                    let y = resp.rect.max.y + 4.0;
                    ui.painter().line_segment(
                        [pos2(resp.rect.min.x, y), pos2(resp.rect.max.x, y)],
                        Stroke::new(2.0, ACCENT_RED),
                    );
                }
                if resp.clicked() {
                    self.right_panel_tab = tab;
                }
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let close_btn = ui.add(
                    egui::Button::new(RichText::new("×").size(16.0).color(TEXT_SECONDARY))
                        .frame(false),
                );
                if close_btn.hovered() {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if close_btn.on_hover_text("Close panel").clicked() {
                    self.show_queue_drawer = false;
                }
                if self.right_panel_tab == RightPanelTab::Queue
                    && self.queue.len() > 1
                    && ui.small_button("Clear").clicked()
                {
                    self.queue.clear_upcoming();
                    self.show_toast("Cleared upcoming queue", &ctx);
                }
            });
        });
        ui.add_space(6.0);
        ui.separator();
        ui.add_space(8.0);

        if self.right_panel_tab == RightPanelTab::NowPlaying {
            self.render_now_playing_tab(ui, snap);
            return;
        }

        // Interactive Radio Tuner Chips (visible whenever playing Radio)
        if !self.radio_chips.is_empty() || self.radio_loading {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("RADIO TUNER")
                        .size(10.5)
                        .strong()
                        .color(TEXT_MUTED),
                );
                if self.radio_loading {
                    ui.spinner();
                }
            });
            ui.add_space(4.0);
            let chips_snap = self.radio_chips.clone();
            let mut clicked_chip: Option<RadioChip> = None;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(5.0, 5.0);
                for chip in &chips_snap {
                    let is_active = (self.active_radio_chip_params.is_none()
                        && chip.label.eq_ignore_ascii_case("all"))
                        || self.active_radio_chip_params.as_deref() == Some(chip.params.as_str());
                    let btn = egui::Button::new(
                        RichText::new(&chip.label)
                            .size(11.0)
                            .strong()
                            .color(if is_active { BG_PRIMARY } else { TEXT_PRIMARY }),
                    )
                    .fill(if is_active {
                        TEXT_PRIMARY
                    } else {
                        BG_SURFACE_ELEVATED
                    })
                    .stroke(Stroke::new(
                        1.0,
                        if is_active { TEXT_PRIMARY } else { BORDER_SUBTLE },
                    ))
                    .corner_radius(CornerRadius::same(12));
                    if ui.add_enabled(!self.radio_loading, btn).clicked() {
                        clicked_chip = Some(chip.clone());
                    }
                }
            });
            if let Some(chip) = clicked_chip {
                self.apply_radio_chip(chip, &ctx);
            }
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(6.0);
        }

        let items = self.queue.ordered_items();
        let cur_pos = self.queue.current_order_pos();
        let active_id = snap.track.as_ref().map(|t| t.id.as_str());
        let mut jump_to: Option<usize> = None;
        let mut remove_pos: Option<usize> = None;
        let mut open_artist: Option<(Option<String>, String)> = None;

        ScrollArea::vertical()
            .id_salt("up_next_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if items.is_empty() {
                    ui.label(
                        RichText::new("Queue is empty.\nClick any track to start playing.")
                            .size(12.5)
                            .color(TEXT_MUTED),
                    );
                    return;
                }

                for (pos, track) in &items {
                    let is_cur = cur_pos == Some(*pos) && active_id == Some(track.id.as_str());
                    let (rect, resp) =
                        ui.allocate_exact_size(vec2(ui.available_width(), 50.0), Sense::click());
                    let bg = if is_cur {
                        ACCENT_RED_SOFT
                    } else if resp.hovered() {
                        BG_SURFACE_ELEVATED
                    } else {
                        Color32::TRANSPARENT
                    };
                    ui.painter().rect_filled(rect, CornerRadius::same(6), bg);

                    let inner = rect.shrink2(vec2(6.0, 5.0));
                    let mut child = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(inner)
                            .layout(Layout::left_to_right(Align::Center)),
                    );

                    self.render_track_thumbnail(&mut child, track, vec2(36.0, 36.0));
                    child.add_space(8.0);

                    let text_w = (child.available_width() - 26.0).max(60.0);
                    child.allocate_ui_with_layout(
                        vec2(text_w, 38.0),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&track.title)
                                        .size(12.5)
                                        .strong()
                                        .color(if is_cur { ACCENT_RED } else { TEXT_PRIMARY }),
                                )
                                .truncate(),
                            );
                            if !track.artist.trim().is_empty() {
                                let hover_id = ui.make_persistent_id(("queue_artist_hover", *pos, &track.id));
                                let was_hovered = ui.ctx().data(|d| d.get_temp::<bool>(hover_id).unwrap_or(false));
                                let mut rt = RichText::new(&track.artist)
                                    .size(11.0)
                                    .color(if was_hovered { TEXT_PRIMARY } else { TEXT_SECONDARY });
                                if was_hovered {
                                    rt = rt.underline();
                                }
                                let artist_resp = ui.add(
                                    egui::Label::new(rt).truncate().sense(Sense::click()),
                                );
                                let is_hovered = artist_resp.hovered();
                                if is_hovered != was_hovered {
                                    ui.ctx().data_mut(|d| d.insert_temp(hover_id, is_hovered));
                                    ui.ctx().request_repaint();
                                }
                                if is_hovered {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                if artist_resp.clicked() {
                                    open_artist = Some((track.artist_id.clone(), track.artist.clone()));
                                }
                            }
                        },
                    );

                    if !is_cur {
                        child.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("×").size(14.0).color(TEXT_MUTED),
                                    )
                                    .frame(false),
                                )
                                .on_hover_text("Remove from queue")
                                .clicked()
                            {
                                remove_pos = Some(*pos);
                            }
                        });
                    }

                    if resp.clicked() && remove_pos != Some(*pos) && open_artist.is_none() {
                        jump_to = Some(*pos);
                    }
                }
            });

        if let Some((aid, name)) = open_artist {
            self.open_artist_for_track(aid, name, &ctx);
        } else if let Some(pos) = remove_pos {
            self.queue.remove_order_pos(pos);
        } else if let Some(pos) = jump_to
            && let Some(track) = self.queue.jump_to_order_pos(pos)
        {
            self.start_playing_track(track, false, &ctx);
        }
    }

    /// Spotify-inspired Right Sidebar "Now Playing View": crisp large cover with ambient halo,
    /// track metadata, codec badge, Like button, and interactive "Next in Queue" card.
    fn render_now_playing_tab(&mut self, ui: &mut egui::Ui, snap: &PlaybackSnapshot) {
        let ctx = ui.ctx().clone();
        let Some(track) = snap.track.clone() else {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new("Nothing playing yet")
                        .size(14.0)
                        .strong()
                        .color(TEXT_SECONDARY),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Pick any song or playlist to view cover art and queue details.")
                        .size(12.0)
                        .color(TEXT_MUTED),
                );
            });
            return;
        };

        let mut open_artist: Option<(Option<String>, String)> = None;
        let mut toggle_like_now = false;
        let mut open_lyrics_now = false;
        let mut switch_to_queue = false;
        let mut jump_to_next_pos: Option<usize> = None;

        ScrollArea::vertical()
            .id_salt("now_playing_panel_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let panel_w = ui.available_width();
                let cover_dim = (panel_w - 4.0).clamp(180.0, 264.0);
                let fallback = if !track.id.trim().is_empty() {
                    Some(format!("https://i.ytimg.com/vi/{}/hqdefault.jpg", track.id))
                } else {
                    None
                };

                // Large square cover art (`256px` Banner tier for sharpness) with subtle ambient halo
                ui.vertical_centered(|ui| {
                    let (cover_rect, _) =
                        ui.allocate_exact_size(vec2(cover_dim, cover_dim), Sense::hover());
                    let r = self.ambient_rgb[0].round().clamp(0.0, 255.0) as u8;
                    let g = self.ambient_rgb[1].round().clamp(0.0, 255.0) as u8;
                    let b = self.ambient_rgb[2].round().clamp(0.0, 255.0) as u8;
                    if r > 0 || g > 0 || b > 0 {
                        ui.painter().rect_filled(
                            cover_rect.expand(6.0),
                            CornerRadius::same(14),
                            Color32::from_rgba_unmultiplied(r, g, b, 34),
                        );
                    }
                    if let Some(tex) = self.thumbs.get_or_request_with_fallback(
                        &track.thumbnail,
                        fallback.as_deref(),
                        ImageKind::Banner,
                        &ctx,
                    ) {
                        paint_rounded_texture(ui.painter(), cover_rect, tex.id(), 10);
                    } else {
                        ui.painter().rect_filled(
                            cover_rect,
                            CornerRadius::same(10),
                            BG_SURFACE_ELEVATED,
                        );
                        paint_music_note_icon(
                            ui.painter(),
                            cover_rect.center(),
                            cover_dim * 0.25,
                            TEXT_MUTED,
                        );
                    }
                });

                ui.add_space(14.0);

                // Title + Artist on left, Heart button on right
                let is_liked = self.liked_ids.contains(&track.id);
                ui.horizontal(|ui| {
                    let title_w = (ui.available_width() - 36.0).max(120.0);
                    ui.allocate_ui_with_layout(
                        vec2(title_w, 46.0),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&track.title)
                                        .size(16.0)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                )
                                .truncate(),
                            );
                            if !track.artist.trim().is_empty() {
                                let hover_id = ui.make_persistent_id("np_panel_artist_hover");
                                let was_hovered = ui
                                    .ctx()
                                    .data(|d| d.get_temp::<bool>(hover_id).unwrap_or(false));
                                let mut rt = RichText::new(&track.artist).size(13.0).color(
                                    if was_hovered {
                                        TEXT_PRIMARY
                                    } else {
                                        TEXT_SECONDARY
                                    },
                                );
                                if was_hovered {
                                    rt = rt.underline();
                                }
                                let resp =
                                    ui.add(egui::Label::new(rt).truncate().sense(Sense::click()));
                                let hov = resp.hovered();
                                if hov != was_hovered {
                                    ui.ctx().data_mut(|d| d.insert_temp(hover_id, hov));
                                    ctx.request_repaint();
                                }
                                if hov {
                                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                if resp.clicked() {
                                    open_artist =
                                        Some((track.artist_id.clone(), track.artist.clone()));
                                }
                            }
                        },
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let (h_rect, h_resp) =
                            ui.allocate_exact_size(vec2(30.0, 30.0), Sense::click());
                        if h_resp.hovered() {
                            ui.painter()
                                .circle_filled(h_rect.center(), 14.0, BG_SURFACE_HOVER);
                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        paint_heart_icon(
                            ui.painter(),
                            h_rect.center(),
                            16.5,
                            if is_liked {
                                ACCENT_RED
                            } else if h_resp.hovered() {
                                TEXT_PRIMARY
                            } else {
                                TEXT_SECONDARY
                            },
                            is_liked,
                        );
                        if h_resp
                            .on_hover_text(if is_liked { "Unlike" } else { "Like" })
                            .clicked()
                        {
                            toggle_like_now = true;
                        }
                    });
                });

                ui.add_space(6.0);

                // Stream quality pill + quick "Lyrics" shortcut pill
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                    if !snap.stream_label.is_empty() {
                        Frame::new()
                            .fill(BG_SURFACE_ELEVATED)
                            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                            .corner_radius(CornerRadius::same(10))
                            .inner_margin(Margin::symmetric(8, 3))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(&snap.stream_label)
                                        .size(11.0)
                                        .color(TEXT_SECONDARY),
                                );
                            });
                    }
                    let lyr_active = self.view == ActiveView::Lyrics;
                    let lyr_btn = ui.add(
                        egui::Button::new(
                            RichText::new(if lyr_active { "Viewing Lyrics" } else { "Lyrics" })
                                .size(11.0)
                                .strong()
                                .color(if lyr_active { ACCENT_RED } else { TEXT_PRIMARY }),
                        )
                        .fill(if lyr_active {
                            ACCENT_RED_SOFT
                        } else {
                            BG_SURFACE_ELEVATED
                        })
                        .stroke(Stroke::new(
                            1.0,
                            if lyr_active { ACCENT_RED } else { BORDER_SUBTLE },
                        ))
                        .corner_radius(CornerRadius::same(10)),
                    );
                    if lyr_btn.hovered() {
                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if lyr_btn.clicked() {
                        open_lyrics_now = true;
                    }
                });

                ui.add_space(16.0);

                // Compact "Next in Queue" card
                let items = self.queue.ordered_items();
                let cur_pos = self.queue.current_order_pos();
                let next_entry = cur_pos.and_then(|cp| {
                    items
                        .iter()
                        .find(|(pos, _)| *pos > cp)
                        .cloned()
                });

                Frame::new()
                    .fill(Color32::from_rgb(0x14, 0x14, 0x14))
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Next in Queue")
                                    .size(12.5)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let open_q = ui.add(
                                    egui::Label::new(
                                        RichText::new("Open queue")
                                            .size(11.5)
                                            .color(TEXT_SECONDARY),
                                    )
                                    .sense(Sense::click()),
                                );
                                if open_q.hovered() {
                                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                if open_q.clicked() {
                                    switch_to_queue = true;
                                }
                            });
                        });
                        ui.add_space(8.0);

                        if let Some((next_pos, next_track)) = next_entry {
                            let (row_rect, row_resp) = ui.allocate_exact_size(
                                vec2(ui.available_width(), 44.0),
                                Sense::click(),
                            );
                            if row_resp.hovered() {
                                ui.painter().rect_filled(
                                    row_rect,
                                    CornerRadius::same(6),
                                    BG_SURFACE_HOVER,
                                );
                                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            let inner = row_rect.shrink2(vec2(4.0, 2.0));
                            let mut child = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(inner)
                                    .layout(Layout::left_to_right(Align::Center)),
                            );
                            self.render_track_thumbnail_with_hover(
                                &mut child,
                                &next_track,
                                vec2(38.0, 38.0),
                                row_resp.hovered(),
                            );
                            child.add_space(8.0);
                            let tw = (child.available_width() - 4.0).max(60.0);
                            child.allocate_ui_with_layout(
                                vec2(tw, 38.0),
                                Layout::top_down(Align::LEFT),
                                |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&next_track.title)
                                                .size(12.5)
                                                .strong()
                                                .color(TEXT_PRIMARY),
                                        )
                                        .truncate(),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&next_track.artist)
                                                .size(11.0)
                                                .color(TEXT_SECONDARY),
                                        )
                                        .truncate(),
                                    );
                                },
                            );
                            if row_resp.clicked() {
                                jump_to_next_pos = Some(next_pos);
                            }
                        } else {
                            ui.label(
                                RichText::new("Autoplay Radio will pick the next song.")
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                            );
                        }
                    });
            });

        if toggle_like_now {
            self.toggle_like(&track, &ctx);
        } else if open_lyrics_now {
            if self.view == ActiveView::Lyrics {
                self.navigate_back();
            } else {
                self.navigate_to(ActiveView::Lyrics);
            }
        } else if switch_to_queue {
            self.right_panel_tab = RightPanelTab::Queue;
        } else if let Some((aid, name)) = open_artist {
            self.open_artist_for_track(aid, name, &ctx);
        } else if let Some(pos) = jump_to_next_pos
            && let Some(next_track) = self.queue.jump_to_order_pos(pos)
        {
            self.start_playing_track(next_track, false, &ctx);
        }
    }

    // -------------------------------------------------------------------------
    // Central Views
    // -------------------------------------------------------------------------
    fn render_central_view(&mut self, ui: &mut egui::Ui, snap: &PlaybackSnapshot) {
        match self.view.clone() {
            ActiveView::Home => self.render_home_view(ui, snap),
            ActiveView::SearchResults => self.render_search_view(ui, snap),
            ActiveView::Live => self.render_feed_view(
                ui,
                snap,
                FeedKind::Live,
                "Live & Acoustic",
                "Live performances, acoustic sessions, and concert sets · Auto Live Up Next",
            ),
            ActiveView::Podcast => self.render_feed_view(
                ui,
                snap,
                FeedKind::Podcast,
                "Podcasts",
                "Podcasts & episodes · Auto Low Bitrate (~64k) + Data-Saver",
            ),
            ActiveView::Liked => self.render_liked_view(ui, snap),
            ActiveView::Playlists => self.render_playlists_view(ui),
            ActiveView::PlaylistDetail(id) => self.render_playlist_detail_view(ui, snap, &id),
            ActiveView::RemotePlaylist(card) => self.render_remote_playlist_view(ui, snap, &card),
            ActiveView::Artist(id) => self.render_artist_view(ui, snap, &id),
            ActiveView::Album(id) => self.render_album_view(ui, snap, &id),
            ActiveView::Lyrics => self.render_lyrics_view(ui, snap),
        }
    }

    /// Full-center Spotify-inspired Synced Lyrics stage with ambient backdrop,
    /// non-intrusive auto-scroll, and click-any-line seeking.
    fn render_lyrics_view(&mut self, ui: &mut egui::Ui, snap: &PlaybackSnapshot) {
        let ctx = ui.ctx().clone();
        let Some(track) = snap.track.clone() else {
            ui.add_space(40.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new("No track playing")
                        .size(18.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new("Play any song to view live time-synced lyrics.")
                        .size(13.0)
                        .color(TEXT_SECONDARY),
                );
                ui.add_space(12.0);
                if ui.add(secondary_pill_btn("Back")).clicked() {
                    self.navigate_back();
                }
            });
            return;
        };

        // Ensure lyrics are requested on-demand for the active track
        self.ensure_lyrics_for_track(&track, &ctx);
        let is_loading = self.lyrics_loading_track_id.as_deref() == Some(track.id.as_str());
        let cached_entry = self.lyrics_cache.get(&track.id).cloned();
        let lyrics_data = cached_entry.as_ref().and_then(|opt| opt.as_ref());
        let is_synced = lyrics_data.is_some_and(|d| d.is_synced);

        // Richer moody ambient backdrop across the full Lyrics stage
        let stage_rect = ui.max_rect().expand2(vec2(20.0, 14.0));
        paint_lyrics_ambient_backdrop(ui.painter(), stage_rect, self.ambient_rgb);

        let mut close_clicked = false;
        let mut open_artist = false;
        let mut seek_target: Option<f64> = None;

        // Compact Top Header: cover + title/artist on left, Source badge + Close on right
        ui.horizontal(|ui| {
            self.render_track_thumbnail(ui, &track, vec2(48.0, 48.0));
            ui.add_space(10.0);
            let title_w = (ui.available_width() - 250.0).max(160.0);
            ui.allocate_ui_with_layout(
                vec2(title_w, 46.0),
                Layout::top_down(Align::LEFT),
                |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&track.title)
                                .size(16.0)
                                .strong()
                                .color(TEXT_PRIMARY),
                        )
                        .truncate(),
                    );
                    let artist_resp = ui.add(
                        egui::Label::new(
                            RichText::new(&track.artist)
                                .size(12.5)
                                .color(TEXT_SECONDARY),
                        )
                        .truncate()
                        .sense(Sense::click()),
                    );
                    if artist_resp.hovered() {
                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if artist_resp.clicked() {
                        open_artist = true;
                    }
                },
            );

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let close_btn = ui.add(
                    egui::Button::new(RichText::new("× Close").size(12.0).color(TEXT_PRIMARY))
                        .fill(Color32::from_rgba_unmultiplied(0xFF, 0xFF, 0xFF, 16))
                        .stroke(Stroke::new(
                            1.0,
                            Color32::from_rgba_unmultiplied(0xFF, 0xFF, 0xFF, 28),
                        ))
                        .corner_radius(CornerRadius::same(12))
                        .min_size(vec2(72.0, 26.0)),
                );
                if close_btn.hovered() {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if close_btn.clicked() {
                    close_clicked = true;
                }

                if let Some(data) = lyrics_data {
                    ui.add_space(6.0);
                    Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(0xFF, 0xFF, 0xFF, 14))
                        .stroke(Stroke::new(
                            1.0,
                            Color32::from_rgba_unmultiplied(0xFF, 0xFF, 0xFF, 24),
                        ))
                        .corner_radius(CornerRadius::same(12))
                        .inner_margin(Margin::symmetric(10, 4))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(data.source.badge_label())
                                    .size(11.5)
                                    .color(TEXT_SECONDARY),
                            );
                        });
                }

                // If user manually scrolled away from synced auto-scroll, offer 1-click Re-sync pill
                if is_synced
                    && self
                        .lyrics_user_scrolled_until
                        .is_some_and(|until| Instant::now() < until)
                {
                    ui.add_space(6.0);
                    let resync_btn = ui.add(
                        egui::Button::new(
                            RichText::new("Sync scroll")
                                .size(11.5)
                                .strong()
                                .color(TEXT_PRIMARY),
                        )
                        .fill(ACCENT_RED)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(12))
                        .min_size(vec2(78.0, 26.0)),
                    );
                    if resync_btn.hovered() {
                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if resync_btn.clicked() {
                        self.lyrics_user_scrolled_until = None;
                        self.lyrics_last_active_line = None;
                    }
                }
            });
        });

        ui.add_space(16.0);

        if is_loading && cached_entry.is_none() {
            ui.add_space(60.0);
            ui.vertical_centered(|ui| {
                ui.spinner();
                ui.add_space(8.0);
                ui.label(
                    RichText::new("Finding synced lyrics...")
                        .size(14.0)
                        .color(TEXT_SECONDARY),
                );
            });
        } else if let Some(data) = lyrics_data.cloned() {
            let live_pos = self.dragging_seek_secs.unwrap_or(snap.position_secs);
            let active_idx = if data.is_synced {
                active_lyric_index(&data.lines, live_pos)
            } else {
                None
            };

            // If switched to a different track, clear any previous manual-scroll pause immediately
            if self
                .lyrics_last_active_line
                .as_ref()
                .is_some_and(|(prev_id, _)| prev_id != &track.id)
            {
                self.lyrics_user_scrolled_until = None;
                self.lyrics_last_active_line = None;
            }

            // Detect manual mouse-wheel scrolling so auto-scroll never fights the user
            let scroll_wheel_y = ctx.input(|i| i.smooth_scroll_delta.y);
            if scroll_wheel_y.abs() > 0.5 && ui.rect_contains_pointer(ui.max_rect()) {
                self.lyrics_user_scrolled_until =
                    Some(Instant::now() + Duration::from_secs(5));
            }
            let user_scroll_paused = self
                .lyrics_user_scrolled_until
                .is_some_and(|until| Instant::now() < until);

            let should_auto_scroll = if let Some(idx) = active_idx {
                let key = (track.id.clone(), idx);
                if self.lyrics_last_active_line.as_ref() != Some(&key) {
                    self.lyrics_last_active_line = Some(key);
                    !user_scroll_paused
                } else {
                    false
                }
            } else {
                false
            };

            let footer_h = if data.is_synced { 22.0 } else { 4.0 };
            let scroll_h = (ui.available_height() - footer_h).max(160.0);

            ScrollArea::vertical()
                .id_salt(("lyrics_scroll", &track.id))
                .max_height(scroll_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let content_w = (ui.available_width() - 32.0).clamp(260.0, 880.0);
                    ui.add_space(18.0);
                    ui.horizontal(|ui| {
                        ui.add_space(16.0);
                        ui.allocate_ui_with_layout(
                            vec2(content_w, 0.0),
                            Layout::top_down(Align::LEFT),
                            |ui| {
                                ui.spacing_mut().item_spacing.y = 14.0;
                                for (idx, line) in data.lines.iter().enumerate() {
                                    if line.text.is_empty() {
                                        ui.add_space(8.0);
                                        continue;
                                    }

                                    let is_active = active_idx == Some(idx);
                                    let is_past = active_idx.is_some_and(|a| idx < a);
                                    let (font_size, base_col) = if data.is_synced {
                                        if is_active {
                                            (27.0, TEXT_PRIMARY)
                                        } else if is_past {
                                            (
                                                21.5,
                                                Color32::from_rgba_unmultiplied(
                                                    0xFF, 0xFF, 0xFF, 96,
                                                ),
                                            )
                                        } else {
                                            (
                                                21.5,
                                                Color32::from_rgba_unmultiplied(
                                                    0xFF, 0xFF, 0xFF, 155,
                                                ),
                                            )
                                        }
                                    } else {
                                        (
                                            19.5,
                                            Color32::from_rgba_unmultiplied(
                                                0xFF, 0xFF, 0xFF, 220,
                                            ),
                                        )
                                    };

                                    let clickable = line.time_secs.is_some();
                                    let line_frame = Frame::new()
                                        .corner_radius(CornerRadius::same(8))
                                        .inner_margin(Margin::symmetric(10, 4));
                                    let resp = line_frame
                                        .show(ui, |ui| {
                                            ui.set_min_width(content_w - 20.0);
                                            let mut rt = RichText::new(&line.text)
                                                .size(font_size)
                                                .color(base_col);
                                            if is_active || !data.is_synced {
                                                rt = rt.strong();
                                            }
                                            ui.add(
                                                egui::Label::new(rt)
                                                    .wrap()
                                                    .sense(if clickable {
                                                        Sense::click()
                                                    } else {
                                                        Sense::hover()
                                                    }),
                                            )
                                        })
                                        .inner;

                                    if clickable && resp.hovered() {
                                        ui.painter().rect_filled(
                                            resp.rect.expand2(vec2(8.0, 3.0)),
                                            CornerRadius::same(8),
                                            Color32::from_rgba_unmultiplied(
                                                0xFF, 0xFF, 0xFF, 16,
                                            ),
                                        );
                                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    if is_active && should_auto_scroll {
                                        resp.scroll_to_me(Some(Align::Center));
                                    }
                                    if let Some(ts) = line.time_secs
                                        && resp.clicked()
                                    {
                                        seek_target = Some(ts);
                                    }
                                }
                            },
                        );
                    });
                    ui.add_space(96.0);
                });

            if data.is_synced {
                ui.with_layout(Layout::right_to_left(Align::BOTTOM), |ui| {
                    ui.label(
                        RichText::new("Click any line to seek")
                            .size(11.0)
                            .color(TEXT_MUTED),
                    );
                });
            }
        } else {
            ui.add_space(60.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new("No lyrics found for this track")
                        .size(16.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "Instrumental, live, or newly released tracks may not have lyrics yet.",
                    )
                    .size(12.5)
                    .color(TEXT_SECONDARY),
                );
            });
        }

        if close_clicked {
            self.navigate_back();
        } else if open_artist {
            self.open_artist_for_track(track.artist_id, track.artist, &ctx);
        } else if let Some(ts) = seek_target {
            self.lyrics_user_scrolled_until = None;
            self.lyrics_last_active_line = None;
            self.seek_or_update_resume(ts, &ctx);
        }
    }

    fn render_home_view(&mut self, ui: &mut egui::Ui, snap: &PlaybackSnapshot) {
        let ctx = ui.ctx().clone();
        let recent = self.recent_tracks.clone();
        let top = self.top_tracks.clone();
        let recommended = self.recommended_tracks.clone();
        let trending = self.trending_tracks.clone();
        let shelves = self.home_shelves.clone();
        let mut clicked_card: Option<HomePlaylistCard> = None;
        let mut quick_play_card: Option<HomePlaylistCard> = None;

        let mut home_scroll = ScrollArea::vertical()
            .id_salt("home_scroll")
            .auto_shrink([false, false]);
        if std::mem::take(&mut self.scroll_home_to_top) {
            home_scroll = home_scroll.vertical_scroll_offset(0.0);
        }

        home_scroll.show(ui, |ui| {
                ui.add_space(4.0);

                // 1. Listen Again (responsive 2-column YouTube Music Quick Picks grid on wide windows)
                if !recent.is_empty() {
                    ui.label(
                        RichText::new("Listen Again")
                            .size(20.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(6.0);
                    if ui.available_width() >= 960.0 && recent.len() >= 2 {
                        self.render_track_grid_2col(
                            ui,
                            &recent,
                            snap,
                            None,
                            QueueSource::Songs,
                            "home_recent",
                        );
                    } else {
                        self.render_track_list(
                            ui,
                            &recent,
                            snap,
                            None,
                            QueueSource::Songs,
                            "home_recent",
                        );
                    }
                    ui.add_space(22.0);
                }

                // 2. Real-time YouTube Music Curated Playlist Carousels (music.youtube.com layout)
                if shelves.is_empty() && self.trending_loading {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            RichText::new("Loading curated playlists from YouTube Music...")
                                .size(13.0)
                                .color(TEXT_SECONDARY),
                        );
                    });
                    ui.add_space(16.0);
                }
                for (shelf_idx, shelf) in shelves.iter().enumerate() {
                    let shelf_key = format!("ytm_shelf_{shelf_idx}_{}", shelf.title);
                    let cur_offset = self
                        .shelf_scroll_offsets
                        .get(&shelf_key)
                        .copied()
                        .unwrap_or(0.0);
                    let card_w = 160.0_f32;
                    let card_gap = 14.0_f32;
                    let step_px = (card_w + card_gap) * 3.0;
                    let content_total_w =
                        shelf.items.len() as f32 * (card_w + card_gap) - card_gap;
                    let avail_w = ui.available_width();
                    let max_offset = (content_total_w - avail_w).max(0.0);

                    let mut next_offset = cur_offset.clamp(0.0, max_offset);
                    let mut force_scroll = false;

                    // Header row: Strapline + Bold Title on left, circular < > buttons on right
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            if !shelf.strapline.is_empty() {
                                ui.label(
                                    RichText::new(shelf.strapline.to_ascii_uppercase())
                                        .size(11.0)
                                        .color(TEXT_MUTED),
                                );
                            }
                            ui.label(
                                RichText::new(&shelf.title)
                                    .size(22.0)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                        });
                        ui.with_layout(Layout::right_to_left(Align::BOTTOM), |ui| {
                            let can_right = next_offset < max_offset - 2.0;
                            let can_left = next_offset > 2.0;

                            let (r_rect, r_resp) =
                                ui.allocate_exact_size(vec2(30.0, 30.0), Sense::click());
                            ui.painter().circle(
                                r_rect.center(),
                                14.0,
                                if can_right && r_resp.hovered() {
                                    BG_SURFACE_HOVER
                                } else {
                                    Color32::TRANSPARENT
                                },
                                Stroke::new(
                                    1.0,
                                    if can_right {
                                        BORDER_STRONG
                                    } else {
                                        BORDER_SUBTLE
                                    },
                                ),
                            );
                            ui.painter().text(
                                r_rect.center() + vec2(0.5, -1.0),
                                egui::Align2::CENTER_CENTER,
                                "›",
                                egui::FontId::proportional(17.0),
                                if can_right { TEXT_PRIMARY } else { TEXT_MUTED },
                            );
                            if can_right {
                                if r_resp.hovered() {
                                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                if r_resp.clicked() {
                                    next_offset = (next_offset + step_px).min(max_offset);
                                    force_scroll = true;
                                }
                            }

                            ui.add_space(6.0);

                            let (l_rect, l_resp) =
                                ui.allocate_exact_size(vec2(30.0, 30.0), Sense::click());
                            ui.painter().circle(
                                l_rect.center(),
                                14.0,
                                if can_left && l_resp.hovered() {
                                    BG_SURFACE_HOVER
                                } else {
                                    Color32::TRANSPARENT
                                },
                                Stroke::new(
                                    1.0,
                                    if can_left {
                                        BORDER_STRONG
                                    } else {
                                        BORDER_SUBTLE
                                    },
                                ),
                            );
                            ui.painter().text(
                                l_rect.center() + vec2(-0.5, -1.0),
                                egui::Align2::CENTER_CENTER,
                                "‹",
                                egui::FontId::proportional(17.0),
                                if can_left { TEXT_PRIMARY } else { TEXT_MUTED },
                            );
                            if can_left {
                                if l_resp.hovered() {
                                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                if l_resp.clicked() {
                                    next_offset = (next_offset - step_px).max(0.0);
                                    force_scroll = true;
                                }
                            }
                        });
                    });
                    ui.add_space(10.0);

                    let mut scroll = ScrollArea::horizontal()
                        .id_salt(&shelf_key)
                        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
                        .auto_shrink([false, true]);
                    if force_scroll {
                        scroll = scroll.horizontal_scroll_offset(next_offset);
                    }
                    let scroll_out = scroll.show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = card_gap;
                            for card in &shelf.items {
                                let (card_rect, card_resp) = ui.allocate_exact_size(
                                    vec2(card_w, card_w + 60.0),
                                    Sense::click(),
                                );
                                if ui.is_rect_visible(card_rect) {
                                    let hovered = card_resp.hovered();
                                    if hovered {
                                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }

                                    let cover_rect = egui::Rect::from_min_size(
                                        card_rect.min,
                                        vec2(card_w, card_w),
                                    );
                                    let badge_c = pos2(
                                        cover_rect.max.x - 24.0,
                                        cover_rect.max.y - 24.0,
                                    );
                                    let badge_rect =
                                        egui::Rect::from_center_size(badge_c, vec2(36.0, 36.0));
                                    let badge_hovered = hovered && ui.rect_contains_pointer(badge_rect);
                                    let is_loading_quick =
                                        self.quick_play_loading_card_id.as_deref()
                                            == Some(card.id.as_str());

                                    if let Some(tex) = self.thumbs.get_or_request(
                                        &card.thumbnail,
                                        ImageKind::Cover,
                                        &ctx,
                                    ) {
                                        paint_rounded_texture(
                                            ui.painter(),
                                            cover_rect,
                                            tex.id(),
                                            8,
                                        );
                                        if hovered {
                                            ui.painter().rect_filled(
                                                cover_rect,
                                                CornerRadius::same(8),
                                                Color32::from_black_alpha(32),
                                            );
                                        }
                                    } else {
                                        ui.painter().rect_filled(
                                            cover_rect,
                                            CornerRadius::same(8),
                                            BG_SURFACE_ELEVATED,
                                        );
                                        paint_music_note_icon(
                                            ui.painter(),
                                            cover_rect.center(),
                                            42.0,
                                            TEXT_MUTED,
                                        );
                                    }

                                    // Subtle rounded outline + clickable Play button badge (bottom-right)
                                    ui.painter().rect_stroke(
                                        cover_rect,
                                        CornerRadius::same(8),
                                        Stroke::new(
                                            1.0,
                                            if hovered {
                                                BORDER_STRONG
                                            } else {
                                                BORDER_SUBTLE
                                            },
                                        ),
                                        egui::StrokeKind::Inside,
                                    );
                                    if hovered || is_loading_quick {
                                        let badge_r = if badge_hovered { 18.0 } else { 16.0 };
                                        let badge_bg = if badge_hovered || is_loading_quick {
                                            ACCENT_RED
                                        } else {
                                            Color32::from_rgba_unmultiplied(0, 0, 0, 200)
                                        };
                                        ui.painter().circle_filled(badge_c, badge_r, badge_bg);
                                        if is_loading_quick {
                                            ui.painter().circle_stroke(
                                                badge_c,
                                                7.0,
                                                Stroke::new(2.0, Color32::WHITE),
                                            );
                                        } else {
                                            let tri = vec![
                                                badge_c + vec2(-4.0, -6.5),
                                                badge_c + vec2(6.5, 0.0),
                                                badge_c + vec2(-4.0, 6.5),
                                            ];
                                            ui.painter().add(egui::Shape::convex_polygon(
                                                tri,
                                                Color32::WHITE,
                                                Stroke::NONE,
                                            ));
                                        }
                                    }

                                    // Title + Subtitle underneath cover (intersect with ScrollArea clip_rect
                                    // so scrolled cards NEVER paint over the Bottom Player Bar!)
                                    let text_rect = egui::Rect::from_min_max(
                                        pos2(card_rect.min.x, cover_rect.max.y + 8.0),
                                        card_rect.max,
                                    );
                                    let mut text_ui = ui.new_child(
                                        egui::UiBuilder::new()
                                            .max_rect(text_rect)
                                            .layout(Layout::top_down(Align::LEFT)),
                                    );
                                    text_ui.set_clip_rect(ui.clip_rect().intersect(text_rect));
                                    text_ui.spacing_mut().item_spacing.y = 2.0;
                                    text_ui.add(
                                        egui::Label::new(
                                            RichText::new(&card.title)
                                                .size(13.5)
                                                .strong()
                                                .color(TEXT_PRIMARY),
                                        )
                                        .truncate(),
                                    );
                                    if !card.subtitle.is_empty() {
                                        text_ui.add(
                                            egui::Label::new(
                                                RichText::new(&card.subtitle)
                                                    .size(11.5)
                                                    .color(TEXT_SECONDARY),
                                            )
                                            .wrap(),
                                        );
                                    }

                                    if card_resp.clicked() {
                                        let hit_play = card_resp
                                            .interact_pointer_pos()
                                            .is_some_and(|p| badge_rect.contains(p));
                                        if hit_play {
                                            quick_play_card = Some(card.clone());
                                        } else {
                                            clicked_card = Some(card.clone());
                                        }
                                    }
                                }
                            }
                        });
                    });

                    let actual_off = if force_scroll {
                        next_offset
                    } else {
                        scroll_out.state.clamped_offset().x
                    };
                    self.shelf_scroll_offsets.insert(shelf_key, actual_off);
                    ui.add_space(22.0);
                }

                // 3. Quick Picks · Most Played
                if !top.is_empty() {
                    ui.label(
                        RichText::new("Quick Picks · Most Played")
                            .size(20.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(6.0);
                    self.render_track_list(
                        ui,
                        &top,
                        snap,
                        None,
                        QueueSource::Songs,
                        "home_top",
                    );
                    ui.add_space(22.0);
                }

                // 4. Recommended for You
                if !recommended.is_empty() || self.recommended_loading {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Recommended for You")
                                .size(20.0)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        if self.recommended_loading {
                            ui.add_space(8.0);
                            ui.spinner();
                        }
                    });
                    ui.add_space(6.0);
                    if !recommended.is_empty() {
                        self.render_track_list(
                            ui,
                            &recommended,
                            snap,
                            None,
                            QueueSource::Songs,
                            "home_recommended",
                        );
                    }
                    ui.add_space(22.0);
                }

                // 5. Song Mixes · Trending Now
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Song Mixes · Trending Now")
                            .size(20.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(8.0);
                    if self.trending_loading {
                        ui.spinner();
                    } else if ui.small_button("Refresh").clicked() {
                        self.request_home_catalog(&ctx);
                        self.request_home_recommended(&ctx);
                    }
                });
                ui.add_space(6.0);

                if trending.is_empty() && self.trending_loading {
                    ui.label(
                        RichText::new("Loading trending tracks from YouTube Music...")
                            .size(13.0)
                            .color(TEXT_SECONDARY),
                    );
                } else if trending.is_empty() {
                    ui.label(
                        RichText::new("Search any song, artist, Thai/Chinese/Japanese title, live set, or podcast above.")
                            .size(13.0)
                            .color(TEXT_SECONDARY),
                    );
                } else {
                    self.render_track_list(
                        ui,
                        &trending,
                        snap,
                        None,
                        QueueSource::Songs,
                        "home_trending",
                    );
                }
            });

        if let Some(card) = quick_play_card {
            self.quick_play_home_card(card, &ctx);
        } else if let Some(card) = clicked_card {
            self.open_remote_playlist(card, &ctx);
        }
    }

    fn render_remote_playlist_view(
        &mut self,
        ui: &mut egui::Ui,
        snap: &PlaybackSnapshot,
        card: &HomePlaylistCard,
    ) {
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            if ui.small_button("← Back").clicked() {
                self.navigate_back();
            }
        });
        ui.add_space(8.0);

        if let Some(ref err) = self.remote_playlist_error.clone() {
            Frame::new()
                .fill(ERROR_BG)
                .stroke(Stroke::new(1.0, ACCENT_RED_DIM))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(err).color(ERROR_TEXT));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.button("Retry").clicked() {
                                self.open_remote_playlist(card.clone(), &ctx);
                            }
                        });
                    });
                });
            return;
        }

        let pl_opt = self.remote_playlist.clone();
        let display_title = pl_opt
            .as_ref()
            .map(|p| p.name.as_str())
            .filter(|s| !s.is_empty() && *s != "Playlist")
            .unwrap_or(card.title.as_str());

        ScrollArea::vertical()
            .id_salt(("remote_playlist_scroll", &card.id))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                Frame::new()
                    .fill(BG_SURFACE)
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::same(16))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal(|ui| {
                            self.render_thumbnail(
                                ui,
                                &card.thumbnail,
                                vec2(128.0, 128.0),
                                ImageKind::Banner,
                            );
                            ui.add_space(16.0);
                            ui.vertical(|ui| {
                                ui.label(
                                    RichText::new("YOUTUBE MUSIC PLAYLIST")
                                        .size(10.5)
                                        .strong()
                                        .color(ACCENT_RED),
                                );
                                ui.label(
                                    RichText::new(display_title)
                                        .size(22.0)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                );
                                if !card.subtitle.is_empty() {
                                    ui.label(
                                        RichText::new(&card.subtitle)
                                            .size(12.5)
                                            .color(TEXT_SECONDARY),
                                    );
                                }
                                if let Some(ref pl) = pl_opt {
                                    ui.label(
                                        RichText::new(format!("{} song(s)", pl.tracks.len()))
                                            .size(12.0)
                                            .color(TEXT_MUTED),
                                    );
                                    ui.add_space(8.0);
                                    ui.horizontal_wrapped(|ui| {
                                        if !pl.tracks.is_empty() {
                                            if ui.add(primary_white_pill_btn("Play All")).clicked()
                                            {
                                                self.queue.set_shuffle(false);
                                                self.play_from_list(
                                                    &pl.tracks,
                                                    0,
                                                    None,
                                                    QueueSource::Playlist,
                                                    &ctx,
                                                );
                                            }
                                            if ui.add(secondary_pill_btn("Shuffle")).clicked() {
                                                self.queue.set_shuffle(true);
                                                self.play_from_list(
                                                    &pl.tracks,
                                                    0,
                                                    None,
                                                    QueueSource::Playlist,
                                                    &ctx,
                                                );
                                            }
                                            if ui
                                                .add(secondary_pill_btn("Save to Library"))
                                                .clicked()
                                            {
                                                let saved_pl = SavedPlaylist {
                                                    id: format!("ytm_{}", card.id),
                                                    name: display_title.to_string(),
                                                    tracks: pl.tracks.clone(),
                                                };
                                                match self.store.save_playlist(saved_pl) {
                                                    Ok(list) => {
                                                        self.playlists = list;
                                                        self.last_overlay_fp = None;
                                                        self.remote_playlist_saved_msg =
                                                            Some(format!(
                                                                "Saved \"{display_title}\" to your Playlists"
                                                            ));
                                                    }
                                                    Err(e) => {
                                                        self.remote_playlist_error =
                                                            Some(e.to_string());
                                                    }
                                                }
                                            }
                                        }
                                    });
                                }
                                if let Some(ref msg) = self.remote_playlist_saved_msg {
                                    ui.add_space(4.0);
                                    ui.label(
                                        RichText::new(msg)
                                            .size(12.0)
                                            .color(SPOTIFY_GREEN_BRIGHT),
                                    );
                                }
                            });
                        });
                    });

                ui.add_space(14.0);
                if self.remote_playlist_loading {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            RichText::new("Loading playlist tracks from YouTube Music...")
                                .color(TEXT_SECONDARY),
                        );
                    });
                } else if let Some(ref pl) = pl_opt {
                    if pl.tracks.is_empty() {
                        ui.label(
                            RichText::new("No tracks found in this playlist.")
                                .color(TEXT_SECONDARY),
                        );
                    } else {
                        self.render_track_list(
                            ui,
                            &pl.tracks,
                            snap,
                            None,
                            QueueSource::Playlist,
                            "remote_playlist_tracks",
                        );
                    }
                }
            });
    }

    fn render_search_view(&mut self, ui: &mut egui::Ui, snap: &PlaybackSnapshot) {
        let ctx = ui.ctx().clone();

        if let Some(err) = self.search_error.clone() {
            Frame::new()
                .fill(ERROR_BG)
                .stroke(Stroke::new(1.0, ACCENT_RED_DIM))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(err).color(ERROR_TEXT));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.button("Retry").clicked() {
                                self.trigger_search(&ctx);
                            }
                        });
                    });
                });
            ui.add_space(10.0);
        }

        if self.search_loading && self.search_results.is_none() {
            ui.centered_and_justified(|ui| {
                ui.vertical_centered(|ui| {
                    ui.spinner();
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("Searching YouTube Music...")
                            .size(14.0)
                            .color(TEXT_SECONDARY),
                    );
                });
            });
            return;
        }

        let Some(results) = self.search_results.clone() else {
            ui.label(
                RichText::new("Use the search bar above to find songs, artists, live sets, or podcasts.")
                    .size(14.0)
                    .color(TEXT_SECONDARY),
            );
            return;
        };

        if results.songs.is_empty() && results.top_artist.is_none() {
            ui.add_space(28.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new(format!(
                        "No results found for \"{}\".",
                        self.last_submitted_query
                    ))
                    .size(15.0)
                    .color(TEXT_SECONDARY),
                );
            });
            return;
        }

        ScrollArea::vertical()
            .id_salt("search_results_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // Circular Top Artist Card (clickable -> Artist Page!)
                let mut open_artist_id: Option<String> = None;
                if let Some(ref artist) = results.top_artist {
                    ui.label(
                        RichText::new("Top Result")
                            .size(12.0)
                            .strong()
                            .color(TEXT_SECONDARY),
                    );
                    ui.add_space(6.0);
                    let card_resp = Frame::new()
                        .fill(BG_SURFACE)
                        .corner_radius(CornerRadius::same(12))
                        .inner_margin(Margin::same(14))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal(|ui| {
                                self.render_circular_avatar(ui, &artist.thumbnail, 68.0);
                                ui.add_space(14.0);
                                ui.vertical(|ui| {
                                    ui.label(
                                        RichText::new(&artist.name)
                                            .size(18.0)
                                            .strong()
                                            .color(TEXT_PRIMARY),
                                    );
                                    if !artist.subtitle.is_empty() {
                                        ui.label(
                                            RichText::new(&artist.subtitle)
                                                .size(12.5)
                                                .color(TEXT_SECONDARY),
                                        );
                                    }
                                    if !artist.id.is_empty() {
                                        ui.add_space(4.0);
                                        ui.label(
                                            RichText::new("View Artist Page →")
                                                .size(11.5)
                                                .color(ACCENT_RED),
                                        );
                                    }
                                });
                            });
                        })
                        .response
                        .interact(Sense::click());
                    if !artist.id.is_empty() {
                        if card_resp.hovered() {
                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if card_resp.clicked() {
                            open_artist_id = Some(artist.id.clone());
                        }
                    }
                    ui.add_space(16.0);
                }
                if let Some(aid) = open_artist_id {
                    self.open_artist_page(aid, &ctx);
                    return;
                }

                // Additional Matching Artists Row (matches legacy YouTube Music / MioTune search)
                let extra_artists: Vec<_> = results
                    .artists
                    .iter()
                    .filter(|a| {
                        results
                            .top_artist
                            .as_ref()
                            .is_none_or(|top| top.id != a.id)
                    })
                    .collect();
                if !extra_artists.is_empty() {
                    ui.label(
                        RichText::new("Artists")
                            .size(15.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(6.0);
                    let mut clicked_artist: Option<String> = None;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(12.0, 10.0);
                        for art in &extra_artists {
                            let resp = Frame::new()
                                .fill(BG_SURFACE)
                                .corner_radius(CornerRadius::same(10))
                                .inner_margin(Margin::symmetric(12, 10))
                                .show(ui, |ui| {
                                    ui.set_width(116.0);
                                    ui.vertical_centered(|ui| {
                                        self.render_circular_avatar(ui, &art.thumbnail, 60.0);
                                        ui.add_space(6.0);
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&art.name)
                                                    .size(12.5)
                                                    .strong()
                                                    .color(TEXT_PRIMARY),
                                            )
                                            .truncate(),
                                        );
                                        if !art.subtitle.is_empty() {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&art.subtitle)
                                                        .size(11.0)
                                                        .color(TEXT_SECONDARY),
                                                )
                                                .truncate(),
                                            );
                                        }
                                    });
                                })
                                .response
                                .interact(Sense::click());
                            if !art.id.is_empty() {
                                if resp.hovered() {
                                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                if resp.clicked() {
                                    clicked_artist = Some(art.id.clone());
                                }
                            }
                        }
                    });
                    if let Some(aid) = clicked_artist {
                        self.open_artist_page(aid, &ctx);
                        return;
                    }
                    ui.add_space(16.0);
                }

                ui.horizontal(|ui| {
                    let heading = match self.search_mode {
                        SearchMode::Songs => "Songs",
                        SearchMode::Live => "Live & Acoustic",
                        SearchMode::Podcast => "Podcast Episodes",
                    };
                    ui.label(
                        RichText::new(format!("{heading} ({})", results.songs.len()))
                            .size(15.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    if self.search_loading {
                        ui.add_space(6.0);
                        ui.spinner();
                    }
                });
                ui.add_space(6.0);

                let search_source = match self.search_mode {
                    SearchMode::Songs => QueueSource::Songs,
                    SearchMode::Live => QueueSource::Live,
                    SearchMode::Podcast => QueueSource::Podcast,
                };
                self.render_track_list(
                    ui,
                    &results.songs,
                    snap,
                    None,
                    search_source,
                    "search_songs",
                );
            });
    }

    fn render_feed_view(
        &mut self,
        ui: &mut egui::Ui,
        snap: &PlaybackSnapshot,
        kind: FeedKind,
        title: &str,
        subtitle: &str,
    ) {
        let ctx = ui.ctx().clone();
        let (tracks, loading, id_salt) = match kind {
            FeedKind::Live => (self.live_tracks.clone(), self.live_loading, "live_feed"),
            FeedKind::Podcast => (
                self.podcast_tracks.clone(),
                self.podcast_loading,
                "podcast_feed",
            ),
        };

        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(RichText::new(title).size(22.0).strong().color(TEXT_PRIMARY));
                ui.label(RichText::new(subtitle).size(12.5).color(TEXT_SECONDARY));
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if loading {
                    ui.spinner();
                } else if ui.button("Refresh").clicked() {
                    self.request_feed(kind, &ctx);
                }
            });
        });
        ui.add_space(12.0);

        ScrollArea::vertical()
            .id_salt(id_salt)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if tracks.is_empty() && loading {
                    ui.label(RichText::new("Loading feed...").color(TEXT_SECONDARY));
                } else if tracks.is_empty() {
                    ui.label(
                        RichText::new("No items available right now. Try searching above or click Refresh.")
                            .color(TEXT_SECONDARY),
                    );
                } else {
                    let feed_source = match kind {
                        FeedKind::Live => QueueSource::Live,
                        FeedKind::Podcast => QueueSource::Podcast,
                    };
                    self.render_track_list(ui, &tracks, snap, None, feed_source, id_salt);
                }
            });
    }

    fn render_liked_view(&mut self, ui: &mut egui::Ui, snap: &PlaybackSnapshot) {
        let ctx = ui.ctx().clone();
        let tracks = self.liked.clone();
        self.sync_playlist_filter_scope(LIKED_PLAYLIST_ID);

        let visible_indices = filter_and_sort_track_indices(
            &tracks,
            &self.playlist_filter_query,
            self.playlist_sort_mode,
        );
        let visible_tracks: Vec<Track> =
            visible_indices.iter().map(|&i| tracks[i].clone()).collect();
        let total_dur_text = format_total_duration_human(&tracks);

        // Hero Header with 2x2 Mosaic Cover + Total Duration
        ui.horizontal(|ui| {
            self.render_mosaic_cover(ui, &tracks, 112.0);
            ui.add_space(16.0);
            ui.vertical(|ui| {
                ui.add_space(4.0);
                ui.label(RichText::new("PLAYLIST").size(10.5).strong().color(TEXT_MUTED));
                ui.label(
                    RichText::new("Liked Songs")
                        .size(26.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                let meta = if total_dur_text.is_empty() {
                    format!("{} song(s)", tracks.len())
                } else {
                    format!("{} song(s)  •  {total_dur_text}", tracks.len())
                };
                ui.label(RichText::new(meta).size(12.5).color(TEXT_SECONDARY));
                ui.add_space(10.0);
                if !tracks.is_empty() {
                    ui.horizontal(|ui| {
                        let play_source = if visible_tracks.is_empty() {
                            &tracks
                        } else {
                            &visible_tracks
                        };
                        if ui.add(primary_white_pill_btn("▶ Play")).clicked() {
                            self.queue.set_shuffle(false);
                            self.play_from_list(
                                play_source,
                                0,
                                Some(LIKED_PLAYLIST_ID.to_string()),
                                QueueSource::Liked,
                                &ctx,
                            );
                        }
                        if ui.add(secondary_pill_btn("Shuffle")).clicked() {
                            self.queue.set_shuffle(true);
                            self.play_from_list(
                                play_source,
                                0,
                                Some(LIKED_PLAYLIST_ID.to_string()),
                                QueueSource::Liked,
                                &ctx,
                            );
                        }
                    });
                }
            });
        });
        ui.add_space(14.0);

        if tracks.is_empty() {
            ui.label(
                RichText::new("Songs you like with the ♥ button will appear here.")
                    .size(13.5)
                    .color(TEXT_SECONDARY),
            );
            return;
        }

        // Inline Filter & Sort Toolbar
        self.render_filter_sort_toolbar(ui, tracks.len(), visible_tracks.len(), "liked_filter");
        ui.add_space(8.0);

        if visible_tracks.is_empty() {
            ui.label(
                RichText::new(format!(
                    "No liked songs matching \"{}\".",
                    self.playlist_filter_query.trim()
                ))
                .size(13.0)
                .color(TEXT_SECONDARY),
            );
            return;
        }

        ScrollArea::vertical()
            .id_salt("liked_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.render_track_list(
                    ui,
                    &visible_tracks,
                    snap,
                    Some(LIKED_PLAYLIST_ID),
                    QueueSource::Liked,
                    "liked_tracks",
                );
            });
    }

    fn render_playlists_view(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let mut modal_actions: Vec<ModalAction> = Vec::new();

        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Playlists")
                    .size(22.0)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let csv_btn = egui::Button::new(
                    RichText::new("Import CSV").size(12.5).color(TEXT_PRIMARY),
                )
                .fill(BG_SURFACE_ELEVATED)
                .stroke(Stroke::new(1.0, BORDER_STRONG))
                .corner_radius(CornerRadius::same(16))
                .min_size(vec2(96.0, 30.0));
                if ui.add(csv_btn).clicked() {
                    self.import_ui.show_csv_panel = !self.import_ui.show_csv_panel;
                    if self.import_ui.show_csv_panel {
                        self.import_ui.show_link_panel = false;
                    }
                }

                let link_btn = egui::Button::new(
                    RichText::new("Import Link")
                        .strong()
                        .size(12.5)
                        .color(BG_PRIMARY),
                )
                .fill(SPOTIFY_GREEN)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(16))
                .min_size(vec2(102.0, 30.0));
                if ui.add(link_btn).clicked() {
                    self.import_ui.show_link_panel = !self.import_ui.show_link_panel;
                    if self.import_ui.show_link_panel {
                        self.import_ui.show_csv_panel = false;
                    }
                }
            });
        });
        ui.add_space(10.0);

        // Render Link/CSV import panels, live progress bar, and unmatched track list
        render_import_ui(ui, &mut self.import_ui, &mut modal_actions);
        if !modal_actions.is_empty() {
            self.handle_modal_actions(modal_actions, &ctx);
        }

        // Create New Playlist bar
        ui.horizontal(|ui| {
            let w = (ui.available_width() - 128.0).clamp(160.0, 340.0);
            let resp = ui.add_sized(
                vec2(w, 30.0),
                TextEdit::singleline(&mut self.new_playlist_name)
                    .hint_text("Create a new playlist..."),
            );
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            let create_clicked = ui
                .add_enabled(
                    !self.new_playlist_name.trim().is_empty(),
                    secondary_pill_btn("+ Create"),
                )
                .clicked();
            if (enter || create_clicked) && !self.new_playlist_name.trim().is_empty() {
                let name = std::mem::take(&mut self.new_playlist_name);
                match self.store.create_playlist(&name, None) {
                    Ok((_, list)) => {
                        self.playlists = list;
                        self.last_overlay_fp = None;
                        self.playlist_feedback = None;
                    }
                    Err(e) => {
                        self.playlist_feedback = Some((e.to_string(), true));
                    }
                }
            }
        });

        if let Some((ref msg, is_err)) = self.playlist_feedback {
            ui.add_space(4.0);
            ui.label(
                RichText::new(msg)
                    .size(12.0)
                    .color(if is_err { ERROR_TEXT } else { TEXT_SECONDARY }),
            );
        }

        ui.add_space(12.0);

        let playlists_snap = self.playlists.clone();
        let mut open_id: Option<String> = None;
        let mut play_pl: Option<SavedPlaylist> = None;
        let mut delete_id: Option<String> = None;
        let mut commit_rename: Option<(String, String)> = None;

        ScrollArea::vertical()
            .id_salt("playlists_list_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if playlists_snap.is_empty() {
                    ui.label(
                        RichText::new("No saved playlists yet. Create one above or import from Spotify, YouTube, or Exportify CSV.")
                            .size(13.0)
                            .color(TEXT_SECONDARY),
                    );
                    return;
                }

                for pl in &playlists_snap {
                    let is_renaming = self.renaming_playlist_id.as_deref() == Some(pl.id.as_str());
                    Frame::new()
                        .fill(BG_SURFACE)
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal(|ui| {
                                let cover = pl
                                    .tracks
                                    .first()
                                    .map(|t| t.thumbnail.as_str())
                                    .unwrap_or("");
                                self.render_thumbnail(ui, cover, vec2(46.0, 46.0), ImageKind::Cover);
                                ui.add_space(10.0);

                                if is_renaming {
                                    let rename_resp = ui.add_sized(
                                        vec2(200.0, 26.0),
                                        TextEdit::singleline(&mut self.rename_input),
                                    );
                                    let enter = rename_resp.lost_focus()
                                        && ui.input(|i| i.key_pressed(Key::Enter));
                                    if enter || ui.small_button("Save").clicked() {
                                        commit_rename =
                                            Some((pl.id.clone(), self.rename_input.clone()));
                                    }
                                    if ui.small_button("Cancel").clicked() {
                                        self.renaming_playlist_id = None;
                                    }
                                } else {
                                    let label_resp = ui
                                        .vertical(|ui| {
                                            ui.label(
                                                RichText::new(&pl.name)
                                                    .size(14.5)
                                                    .strong()
                                                    .color(TEXT_PRIMARY),
                                            );
                                            ui.label(
                                                RichText::new(format!("{} song(s)", pl.tracks.len()))
                                                    .size(12.0)
                                                    .color(TEXT_SECONDARY),
                                            );
                                        })
                                        .response
                                        .interact(Sense::click());
                                    if label_resp.clicked() {
                                        open_id = Some(pl.id.clone());
                                    }
                                    if label_resp.hovered() {
                                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                }

                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new("Delete").size(11.5).color(ERROR_TEXT),
                                            )
                                            .fill(ERROR_BG)
                                            .stroke(Stroke::NONE),
                                        )
                                        .clicked()
                                    {
                                        delete_id = Some(pl.id.clone());
                                    }
                                    if !is_renaming && ui.small_button("Rename").clicked() {
                                        self.renaming_playlist_id = Some(pl.id.clone());
                                        self.rename_input = pl.name.clone();
                                    }
                                    if ui.small_button("Open").clicked() {
                                        open_id = Some(pl.id.clone());
                                    }
                                    if !pl.tracks.is_empty()
                                        && ui.add(primary_white_pill_btn("Play")).clicked()
                                    {
                                        play_pl = Some(pl.clone());
                                    }
                                });
                            });
                        });
                    ui.add_space(6.0);
                }
            });

        if let Some((id, new_name)) = commit_rename {
            match self.store.rename_playlist(&id, &new_name) {
                Ok(list) => {
                    self.playlists = list;
                    self.renaming_playlist_id = None;
                    self.last_overlay_fp = None;
                }
                Err(e) => {
                    self.playlist_feedback = Some((e.to_string(), true));
                }
            }
        }
        if let Some(id) = delete_id
            && let Ok(list) = self.store.delete_playlist(&id)
        {
            self.playlists = list;
            self.last_overlay_fp = None;
        }
        if let Some(pl) = play_pl {
            self.play_from_list(&pl.tracks, 0, Some(pl.id), QueueSource::Playlist, &ctx);
        }
        if let Some(id) = open_id {
            if let Some(pl) = self.playlists.iter().find(|p| p.id == id).cloned() {
                self.scan_cjk_text(&pl.name, &ctx);
                self.scan_cjk_tracks(&pl.tracks, &ctx);
            }
            self.view = ActiveView::PlaylistDetail(id);
        }
    }

    fn render_playlist_detail_view(
        &mut self,
        ui: &mut egui::Ui,
        snap: &PlaybackSnapshot,
        playlist_id: &str,
    ) {
        let ctx = ui.ctx().clone();
        let Some(pl) = self.playlists.iter().find(|p| p.id == playlist_id).cloned() else {
            self.view = ActiveView::Playlists;
            return;
        };

        self.sync_playlist_filter_scope(&pl.id);
        let visible_indices = filter_and_sort_track_indices(
            &pl.tracks,
            &self.playlist_filter_query,
            self.playlist_sort_mode,
        );
        let visible_tracks: Vec<Track> = visible_indices
            .iter()
            .map(|&i| pl.tracks[i].clone())
            .collect();
        let total_dur_text = format_total_duration_human(&pl.tracks);
        let is_renaming = self.renaming_playlist_id.as_deref() == Some(pl.id.as_str());

        ui.horizontal(|ui| {
            if ui.small_button("← Playlists").clicked() {
                self.view = ActiveView::Playlists;
            }
        });
        ui.add_space(8.0);

        let mut deleted_playlist = false;
        // Spotify-style Hero Header: 124x124 2x2 Mosaic Cover + Total Duration + Action Row
        ui.horizontal(|ui| {
            self.render_mosaic_cover(ui, &pl.tracks, 124.0);
            ui.add_space(16.0);
            ui.vertical(|ui| {
                ui.add_space(4.0);
                ui.label(RichText::new("PLAYLIST").size(10.5).strong().color(TEXT_MUTED));
                if is_renaming {
                    ui.horizontal(|ui| {
                        let rename_resp = ui.add_sized(
                            vec2(240.0, 28.0),
                            TextEdit::singleline(&mut self.rename_input),
                        );
                        let enter =
                            rename_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                        if (enter || ui.button("Save").clicked())
                            && let Ok(list) = self.store.rename_playlist(&pl.id, &self.rename_input)
                        {
                            self.playlists = list;
                            self.renaming_playlist_id = None;
                            self.last_overlay_fp = None;
                            self.show_toast("Playlist renamed", &ctx);
                        }
                        if ui.button("Cancel").clicked() {
                            self.renaming_playlist_id = None;
                        }
                    });
                } else {
                    ui.label(
                        RichText::new(&pl.name)
                            .size(26.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                }

                let meta = if total_dur_text.is_empty() {
                    format!("{} song(s)", pl.tracks.len())
                } else {
                    format!("{} song(s)  •  {total_dur_text}", pl.tracks.len())
                };
                ui.label(RichText::new(meta).size(12.5).color(TEXT_SECONDARY));
                ui.add_space(10.0);

                ui.horizontal(|ui| {
                    if !pl.tracks.is_empty() {
                        let play_source = if visible_tracks.is_empty() {
                            &pl.tracks
                        } else {
                            &visible_tracks
                        };
                        if ui.add(primary_white_pill_btn("▶ Play")).clicked() {
                            self.queue.set_shuffle(false);
                            self.play_from_list(
                                play_source,
                                0,
                                Some(pl.id.clone()),
                                QueueSource::Playlist,
                                &ctx,
                            );
                        }
                        if ui.add(secondary_pill_btn("Shuffle")).clicked() {
                            self.queue.set_shuffle(true);
                            self.play_from_list(
                                play_source,
                                0,
                                Some(pl.id.clone()),
                                QueueSource::Playlist,
                                &ctx,
                            );
                        }
                    }
                    if !is_renaming && ui.button("Rename").clicked() {
                        self.renaming_playlist_id = Some(pl.id.clone());
                        self.rename_input = pl.name.clone();
                    }
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Delete").size(12.0).color(ERROR_TEXT))
                                .fill(ERROR_BG)
                                .stroke(Stroke::NONE),
                        )
                        .clicked()
                        && let Ok(list) = self.store.delete_playlist(&pl.id)
                    {
                        self.playlists = list;
                        self.view = ActiveView::Playlists;
                        self.last_overlay_fp = None;
                        self.show_toast("Playlist deleted", &ctx);
                        deleted_playlist = true;
                    }
                });
            });
        });

        if deleted_playlist {
            return;
        }

        ui.add_space(14.0);

        if pl.tracks.is_empty() {
            ui.label(
                RichText::new("This playlist is empty. Click ⋮ on any track to add it here.")
                    .size(13.0)
                    .color(TEXT_SECONDARY),
            );
            return;
        }

        // Inline Filter & Sort Toolbar
        self.render_filter_sort_toolbar(
            ui,
            pl.tracks.len(),
            visible_tracks.len(),
            &format!("pl_filter_{}", pl.id),
        );
        ui.add_space(8.0);

        if visible_tracks.is_empty() {
            ui.label(
                RichText::new(format!(
                    "No tracks matching \"{}\" in this playlist.",
                    self.playlist_filter_query.trim()
                ))
                .size(13.0)
                .color(TEXT_SECONDARY),
            );
            return;
        }

        ScrollArea::vertical()
            .id_salt(("playlist_detail_scroll", playlist_id))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.render_track_list(
                    ui,
                    &visible_tracks,
                    snap,
                    Some(&pl.id),
                    QueueSource::Playlist,
                    "playlist_detail",
                );
            });
    }

    fn sync_playlist_filter_scope(&mut self, scope: &str) {
        if self.playlist_filter_scope != scope {
            self.playlist_filter_scope = scope.to_string();
            self.playlist_filter_query.clear();
            self.playlist_sort_mode = TrackSortMode::Custom;
        }
    }

    /// Renders Spotify-style inline Filter pill (`Filter in playlist...`, `×` clear, match count)
    /// and floating Sort dropdown menu (`Custom order`, `Title (A–Z)`, `Artist`, `Duration`).
    fn render_filter_sort_toolbar(
        &mut self,
        ui: &mut egui::Ui,
        total_count: usize,
        visible_count: usize,
        id_salt: &str,
    ) {
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            // Left: Rounded Filter pill
            Frame::new()
                .fill(Color32::from_rgb(0x16, 0x16, 0x16))
                .stroke(Stroke::new(1.0, BORDER_STRONG))
                .corner_radius(CornerRadius::same(16))
                .inner_margin(Margin::symmetric(10, 4))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let (icon_rect, _) =
                            ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                        paint_search_icon(ui.painter(), icon_rect.center(), TEXT_MUTED);

                        let input_w = (ui.available_width() - 210.0).clamp(110.0, 260.0);
                        ui.add_sized(
                            vec2(input_w, 20.0),
                            TextEdit::singleline(&mut self.playlist_filter_query)
                                .hint_text("Filter in playlist...")
                                .frame(Frame::NONE),
                        );

                        if !self.playlist_filter_query.is_empty() {
                            let clear_btn = ui.add(
                                egui::Button::new(
                                    RichText::new("×").size(14.0).color(TEXT_SECONDARY),
                                )
                                .frame(false),
                            );
                            if clear_btn.hovered() {
                                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if clear_btn.on_hover_text("Clear filter").clicked() {
                                self.playlist_filter_query.clear();
                            }
                        }
                    });
                });

            if !self.playlist_filter_query.trim().is_empty() {
                ui.add_space(6.0);
                Frame::new()
                    .fill(BG_SURFACE_ELEVATED)
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(8, 3))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(format!("{visible_count} of {total_count} songs"))
                                .size(11.5)
                                .color(TEXT_SECONDARY),
                        );
                    });
            }

            // Right: Sleek Sort dropdown menu
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let menu_id = ui.make_persistent_id((id_salt, "sort_menu"));
                let sort_btn = ui.add(
                    egui::Button::new(
                        RichText::new(format!("Sort: {}  ▾", self.playlist_sort_mode.label()))
                            .size(12.0)
                            .color(TEXT_PRIMARY),
                    )
                    .fill(Color32::from_rgb(0x16, 0x16, 0x16))
                    .stroke(Stroke::new(1.0, BORDER_STRONG))
                    .corner_radius(CornerRadius::same(14))
                    .min_size(vec2(128.0, 28.0)),
                );
                if sort_btn.hovered() {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }

                egui::Popup::menu(&sort_btn)
                    .id(menu_id)
                    .close_behavior(PopupCloseBehavior::CloseOnClick)
                    .show(|ui| {
                        ui.set_min_width(156.0);
                        for mode in TrackSortMode::ALL {
                            let selected = self.playlist_sort_mode == mode;
                            let label = if selected {
                                format!("✓  {}", mode.label())
                            } else {
                                format!("    {}", mode.label())
                            };
                            let btn = ui.add(
                                egui::Button::new(
                                    RichText::new(label)
                                        .size(12.5)
                                        .color(if selected { ACCENT_RED } else { TEXT_PRIMARY }),
                                )
                                .fill(if selected {
                                    ACCENT_RED_SOFT
                                } else {
                                    Color32::TRANSPARENT
                                })
                                .stroke(Stroke::NONE)
                                .min_size(vec2(150.0, 26.0)),
                            );
                            if btn.clicked() {
                                self.playlist_sort_mode = mode;
                            }
                        }
                    });
            });
        });
    }

    /// Renders a crisp rounded 2x2 Mosaic Cover from up to 4 unique track artworks
    /// (zero extra textures or RAM — reuses cached cover handles; falls back to 1 cover if < 4).
    fn render_mosaic_cover(&mut self, ui: &mut egui::Ui, tracks: &[Track], dim: f32) {
        let ctx = ui.ctx().clone();
        let covers = select_mosaic_covers(tracks);
        let (rect, _) = ui.allocate_exact_size(vec2(dim, dim), Sense::hover());

        if !ui.is_rect_visible(rect) {
            return;
        }

        if covers.len() >= 4 {
            let half = dim * 0.5;
            let quads = [
                (
                    egui::Rect::from_min_size(rect.min, vec2(half, half)),
                    CornerRadius {
                        nw: 10,
                        ne: 0,
                        sw: 0,
                        se: 0,
                    },
                ),
                (
                    egui::Rect::from_min_size(rect.min + vec2(half, 0.0), vec2(half, half)),
                    CornerRadius {
                        nw: 0,
                        ne: 10,
                        sw: 0,
                        se: 0,
                    },
                ),
                (
                    egui::Rect::from_min_size(rect.min + vec2(0.0, half), vec2(half, half)),
                    CornerRadius {
                        nw: 0,
                        ne: 0,
                        sw: 10,
                        se: 0,
                    },
                ),
                (
                    egui::Rect::from_min_size(rect.min + vec2(half, half), vec2(half, half)),
                    CornerRadius {
                        nw: 0,
                        ne: 0,
                        sw: 0,
                        se: 10,
                    },
                ),
            ];
            for ((url, fb), (q_rect, cr)) in covers.iter().take(4).zip(quads) {
                if let Some(tex) = self.thumbs.get_or_request_with_fallback(
                    url,
                    fb.as_deref(),
                    ImageKind::Cover,
                    &ctx,
                ) {
                    ui.painter().add(
                        egui::epaint::RectShape::filled(q_rect, cr, Color32::WHITE).with_texture(
                            tex.id(),
                            egui::Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                        ),
                    );
                } else {
                    ui.painter().rect_filled(q_rect, cr, BG_SURFACE_ELEVATED);
                }
            }
            ui.painter().rect_stroke(
                rect,
                CornerRadius::same(10),
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(0xFF, 0xFF, 0xFF, 18)),
                egui::StrokeKind::Inside,
            );
        } else if let Some((url, fb)) = covers.first() {
            if let Some(tex) = self.thumbs.get_or_request_with_fallback(
                url,
                fb.as_deref(),
                ImageKind::Banner,
                &ctx,
            ) {
                paint_rounded_texture(ui.painter(), rect, tex.id(), 10);
            } else {
                ui.painter()
                    .rect_filled(rect, CornerRadius::same(10), BG_SURFACE_ELEVATED);
                paint_music_note_icon(ui.painter(), rect.center(), dim * 0.32, TEXT_MUTED);
            }
        } else {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(10), BG_SURFACE_ELEVATED);
            paint_music_note_icon(ui.painter(), rect.center(), dim * 0.32, TEXT_MUTED);
        }
    }

    // -------------------------------------------------------------------------
    // Phase 3: Artist & Album Detail Pages (banner/cover <= 256x256 via ImageKind::Banner)
    // -------------------------------------------------------------------------
    fn render_artist_view(
        &mut self,
        ui: &mut egui::Ui,
        snap: &PlaybackSnapshot,
        artist_id: &str,
    ) {
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            if ui.small_button("← Back").clicked() {
                self.navigate_back();
            }
        });
        ui.add_space(8.0);

        if self.artist_loading {
            ui.centered_and_justified(|ui| {
                ui.vertical_centered(|ui| {
                    ui.spinner();
                    ui.add_space(8.0);
                    ui.label(RichText::new("Loading artist...").color(TEXT_SECONDARY));
                });
            });
            return;
        }

        if let Some(ref err) = self.artist_error.clone() {
            Frame::new()
                .fill(ERROR_BG)
                .stroke(Stroke::new(1.0, ACCENT_RED_DIM))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(err).color(ERROR_TEXT));
                        if ui.button("Retry").clicked() {
                            self.open_artist_page(artist_id.to_string(), &ctx);
                        }
                    });
                });
            return;
        }

        let Some(page) = self.artist_page.clone() else {
            return;
        };

        let mut clicked_album: Option<String> = None;
        let mut clicked_related: Option<String> = None;

        ScrollArea::vertical()
            .id_salt(("artist_page_scroll", artist_id))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // Artist Header Banner Card (ImageKind::Banner <= 256x256!)
                Frame::new()
                    .fill(BG_SURFACE)
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::same(16))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal(|ui| {
                            self.render_thumbnail(
                                ui,
                                &page.thumbnail,
                                vec2(104.0, 104.0),
                                ImageKind::Banner,
                            );
                            ui.add_space(16.0);
                            ui.vertical(|ui| {
                                ui.label(
                                    RichText::new(&page.name)
                                        .size(24.0)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                );
                                if !page.subscribers.is_empty() {
                                    ui.label(
                                        RichText::new(&page.subscribers)
                                            .size(12.5)
                                            .color(TEXT_SECONDARY),
                                    );
                                }
                                ui.add_space(10.0);
                                ui.horizontal_wrapped(|ui| {
                                    if !page.top_songs.is_empty() {
                                        if ui.add(primary_white_pill_btn("Play All")).clicked() {
                                            self.queue.set_shuffle(false);
                                            self.play_from_list(
                                                &page.top_songs,
                                                0,
                                                None,
                                                QueueSource::Artist,
                                                &ctx,
                                            );
                                        }
                                        if ui.add(secondary_pill_btn("Shuffle")).clicked() {
                                            self.queue.set_shuffle(true);
                                            self.play_from_list(
                                                &page.top_songs,
                                                0,
                                                None,
                                                QueueSource::Artist,
                                                &ctx,
                                            );
                                        }
                                    }
                                    let radio_btn = egui::Button::new(
                                        RichText::new("Start Radio")
                                            .strong()
                                            .size(12.5)
                                            .color(Color32::WHITE),
                                    )
                                    .fill(ACCENT_RED)
                                    .stroke(Stroke::NONE)
                                    .corner_radius(CornerRadius::same(16))
                                    .min_size(vec2(96.0, 30.0));
                                    if ui.add(radio_btn).clicked() {
                                        if let Some(ref rpl) = page.radio_playlist_id {
                                            self.start_radio_from_playlist(rpl.clone(), &ctx);
                                        } else if let Some(first) = page.top_songs.first().cloned()
                                        {
                                            self.start_radio_from_track(first, &ctx);
                                        }
                                    }
                                });
                            });
                        });
                    });

                ui.add_space(16.0);

                // Top Songs
                if !page.top_songs.is_empty() {
                    ui.label(
                        RichText::new(format!("Top Songs ({})", page.top_songs.len()))
                            .size(17.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(6.0);
                    self.render_track_list(
                        ui,
                        &page.top_songs,
                        snap,
                        None,
                        QueueSource::Artist,
                        "artist_top_songs",
                    );
                    ui.add_space(18.0);
                }

                // Albums & Singles Grid
                if !page.albums.is_empty() {
                    ui.label(
                        RichText::new("Albums & Singles")
                            .size(17.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(12.0, 12.0);
                        for alb in &page.albums {
                            let resp = Frame::new()
                                .fill(BG_SURFACE)
                                .corner_radius(CornerRadius::same(10))
                                .inner_margin(Margin::same(10))
                                .show(ui, |ui| {
                                    ui.set_width(126.0);
                                    ui.vertical(|ui| {
                                        self.render_thumbnail(
                                            ui,
                                            &alb.thumbnail,
                                            vec2(120.0, 120.0),
                                            ImageKind::Cover,
                                        );
                                        ui.add_space(6.0);
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&alb.title)
                                                    .size(12.5)
                                                    .strong()
                                                    .color(TEXT_PRIMARY),
                                            )
                                            .truncate(),
                                        );
                                        if !alb.subtitle.is_empty() {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&alb.subtitle)
                                                        .size(11.0)
                                                        .color(TEXT_SECONDARY),
                                                )
                                                .truncate(),
                                            );
                                        }
                                    });
                                })
                                .response
                                .interact(Sense::click());
                            if resp.hovered() {
                                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if resp.clicked() && !alb.id.is_empty() {
                                clicked_album = Some(alb.id.clone());
                            }
                        }
                    });
                    ui.add_space(18.0);
                }

                // Related Artists
                if !page.related_artists.is_empty() {
                    ui.label(
                        RichText::new("Fans Might Also Like")
                            .size(17.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(14.0, 12.0);
                        for rel in &page.related_artists {
                            let resp = Frame::new()
                                .fill(BG_SURFACE)
                                .corner_radius(CornerRadius::same(10))
                                .inner_margin(Margin::same(10))
                                .show(ui, |ui| {
                                    ui.set_width(112.0);
                                    ui.vertical_centered(|ui| {
                                        self.render_circular_avatar(ui, &rel.thumbnail, 72.0);
                                        ui.add_space(6.0);
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&rel.name)
                                                    .size(12.5)
                                                    .strong()
                                                    .color(TEXT_PRIMARY),
                                            )
                                            .truncate(),
                                        );
                                        if !rel.subtitle.is_empty() {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&rel.subtitle)
                                                        .size(10.5)
                                                        .color(TEXT_SECONDARY),
                                                )
                                                .truncate(),
                                            );
                                        }
                                    });
                                })
                                .response
                                .interact(Sense::click());
                            if resp.hovered() {
                                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if resp.clicked() && !rel.id.is_empty() {
                                clicked_related = Some(rel.id.clone());
                            }
                        }
                    });
                }
            });

        if let Some(alb_id) = clicked_album {
            self.open_album_page(alb_id, &ctx);
        } else if let Some(rel_id) = clicked_related {
            self.open_artist_page(rel_id, &ctx);
        }
    }

    fn render_album_view(
        &mut self,
        ui: &mut egui::Ui,
        snap: &PlaybackSnapshot,
        album_id: &str,
    ) {
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            if ui.small_button("← Back").clicked() {
                self.navigate_back();
            }
        });
        ui.add_space(8.0);

        if self.album_loading {
            ui.centered_and_justified(|ui| {
                ui.vertical_centered(|ui| {
                    ui.spinner();
                    ui.add_space(8.0);
                    ui.label(RichText::new("Loading album...").color(TEXT_SECONDARY));
                });
            });
            return;
        }

        if let Some(ref err) = self.album_error.clone() {
            Frame::new()
                .fill(ERROR_BG)
                .stroke(Stroke::new(1.0, ACCENT_RED_DIM))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(err).color(ERROR_TEXT));
                        if ui.button("Retry").clicked() {
                            self.open_album_page(album_id.to_string(), &ctx);
                        }
                    });
                });
            return;
        }

        let Some(page) = self.album_page.clone() else {
            return;
        };

        ScrollArea::vertical()
            .id_salt(("album_page_scroll", album_id))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                Frame::new()
                    .fill(BG_SURFACE)
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::same(16))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal(|ui| {
                            self.render_thumbnail(
                                ui,
                                &page.thumbnail,
                                vec2(116.0, 116.0),
                                ImageKind::Banner,
                            );
                            ui.add_space(16.0);
                            ui.vertical(|ui| {
                                ui.label(
                                    RichText::new(&page.title)
                                        .size(22.0)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                );
                                let meta = if page.year.is_empty() {
                                    format!("{}  •  {} song(s)", page.artist, page.tracks.len())
                                } else {
                                    format!(
                                        "{}  •  {}  •  {} song(s)",
                                        page.artist,
                                        page.year,
                                        page.tracks.len()
                                    )
                                };
                                ui.label(RichText::new(meta).size(12.5).color(TEXT_SECONDARY));
                                ui.add_space(10.0);
                                ui.horizontal(|ui| {
                                    if !page.tracks.is_empty() {
                                        if ui.add(primary_white_pill_btn("Play Album")).clicked() {
                                            self.queue.set_shuffle(false);
                                            self.play_from_list(
                                                &page.tracks,
                                                0,
                                                None,
                                                QueueSource::Album,
                                                &ctx,
                                            );
                                        }
                                        if ui.add(secondary_pill_btn("Shuffle")).clicked() {
                                            self.queue.set_shuffle(true);
                                            self.play_from_list(
                                                &page.tracks,
                                                0,
                                                None,
                                                QueueSource::Album,
                                                &ctx,
                                            );
                                        }
                                    }
                                });
                            });
                        });
                    });

                ui.add_space(14.0);
                if page.tracks.is_empty() {
                    ui.label(RichText::new("No tracks found in this album.").color(TEXT_SECONDARY));
                } else {
                    self.render_track_list(
                        ui,
                        &page.tracks,
                        snap,
                        None,
                        QueueSource::Album,
                        "album_tracks",
                    );
                }
            });
    }

    // -------------------------------------------------------------------------
    // Borderless Track List & Row (matches legacy MioTune `.track-row`)
    // -------------------------------------------------------------------------
    fn render_track_list(
        &mut self,
        ui: &mut egui::Ui,
        tracks: &[Track],
        snap: &PlaybackSnapshot,
        owning_playlist_id: Option<&str>,
        source: QueueSource,
        list_salt: &str,
    ) {
        let ctx = ui.ctx().clone();
        let active_track_id = snap.track.as_ref().map(|t| t.id.as_str());
        let mut pending: Option<(usize, TrackRowAction)> = None;

        for (idx, track) in tracks.iter().enumerate() {
            let is_current = active_track_id == Some(track.id.as_str());
            let is_liked = self.liked_ids.contains(&track.id);
            let show_remove = owning_playlist_id
                .is_some_and(|id| id != LIKED_PLAYLIST_ID);

            if let Some(act) = self.render_track_row(
                ui,
                track,
                is_current,
                is_liked,
                show_remove,
                &snap.status,
                (list_salt, idx, track.id.as_str()),
            ) {
                pending = Some((idx, act));
            }
        }

        if let Some((idx, action)) = pending {
            self.handle_track_row_action(tracks, idx, action, owning_playlist_id, source, &ctx);
        }
    }

    /// Responsive 2-column Quick Picks track grid used for `Listen Again` on wide viewports
    /// (`>= 960px`), halving vertical scroll height so curated shelves appear immediately below.
    fn render_track_grid_2col(
        &mut self,
        ui: &mut egui::Ui,
        tracks: &[Track],
        snap: &PlaybackSnapshot,
        owning_playlist_id: Option<&str>,
        source: QueueSource,
        list_salt: &str,
    ) {
        let ctx = ui.ctx().clone();
        let active_track_id = snap.track.as_ref().map(|t| t.id.as_str());
        let show_remove = owning_playlist_id.is_some_and(|id| id != LIKED_PLAYLIST_ID);
        let gap = 12.0_f32;
        let col_w = ((ui.available_width() - gap) * 0.5).max(320.0);
        let mut pending: Option<(usize, TrackRowAction)> = None;

        for (pair_idx, pair) in tracks.chunks(2).enumerate() {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for (offset, track) in pair.iter().enumerate() {
                    let idx = pair_idx * 2 + offset;
                    let is_current = active_track_id == Some(track.id.as_str());
                    let is_liked = self.liked_ids.contains(&track.id);
                    ui.allocate_ui_with_layout(
                        vec2(col_w, 56.0),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            if let Some(act) = self.render_track_row(
                                ui,
                                track,
                                is_current,
                                is_liked,
                                show_remove,
                                &snap.status,
                                (list_salt, idx, track.id.as_str()),
                            ) {
                                pending = Some((idx, act));
                            }
                        },
                    );
                }
            });
        }

        if let Some((idx, action)) = pending {
            self.handle_track_row_action(tracks, idx, action, owning_playlist_id, source, &ctx);
        }
    }

    fn handle_track_row_action(
        &mut self,
        tracks: &[Track],
        idx: usize,
        action: TrackRowAction,
        owning_playlist_id: Option<&str>,
        source: QueueSource,
        ctx: &egui::Context,
    ) {
        let Some(track) = tracks.get(idx).cloned() else {
            return;
        };
        match action {
            TrackRowAction::Play => {
                if source.is_fixed_list() || source == QueueSource::Artist {
                    self.play_from_list(
                        tracks,
                        idx,
                        owning_playlist_id.map(ToString::to_string),
                        source,
                        ctx,
                    );
                } else {
                    // Search / Home / Live / Podcast: play selected track & auto-populate
                    // YouTube Music Radio / Up Next just like legacy MioTune!
                    self.play_single_with_autoplay(track, source, ctx);
                }
            }
            TrackRowAction::ToggleLike => {
                self.toggle_like(&track, ctx);
            }
            TrackRowAction::PlayNext => {
                self.queue.play_next(track);
                self.show_toast("Playing next", ctx);
            }
            TrackRowAction::AddToQueue => {
                self.queue.enqueue(track);
                self.show_toast("Added to queue", ctx);
            }
            TrackRowAction::AddToPlaylist => {
                self.add_playlist_modal.track = Some(track);
            }
            TrackRowAction::StartRadio => {
                self.start_radio_from_track(track, ctx);
                self.show_toast("Starting Radio...", ctx);
            }
            TrackRowAction::GoToArtist {
                artist_id,
                artist_name,
            } => {
                self.open_artist_for_track(artist_id, artist_name, ctx);
            }
            TrackRowAction::RemoveFromPlaylist => {
                if let Some(pl_id) = owning_playlist_id
                    && let Ok(list) = self.store.remove_track_from_playlist(pl_id, &track.id)
                {
                    self.playlists = list;
                    self.last_overlay_fp = None;
                    self.show_toast("Removed from playlist", ctx);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_track_row(
        &mut self,
        ui: &mut egui::Ui,
        track: &Track,
        is_current: bool,
        is_liked: bool,
        show_remove: bool,
        status: &PlaybackStatus,
        row_salt: (&str, usize, &str),
    ) -> Option<TrackRowAction> {
        let row_height = 56.0;
        let row_w = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(vec2(row_w, row_height), Sense::hover());

        // Interactive click area on the main left/middle portion (leaves right icons independent)
        let actions_w = 72.0;
        let click_rect =
            egui::Rect::from_min_max(rect.min, pos2((rect.max.x - actions_w).max(rect.min.x), rect.max.y));
        let click_resp = ui.interact(
            click_rect,
            ui.make_persistent_id((row_salt, "click")),
            Sense::click(),
        );
        let row_hovered = ui.rect_contains_pointer(rect);

        // Borderless YouTube Music style: transparent at rest, `#1f1f1f` on hover, subtle red when active
        let bg = if is_current {
            ACCENT_RED_SOFT
        } else if row_hovered {
            BG_SURFACE_ELEVATED
        } else {
            Color32::TRANSPARENT
        };
        if bg != Color32::TRANSPARENT {
            ui.painter().rect_filled(rect, CornerRadius::same(8), bg);
        }

        if is_current {
            let bar = egui::Rect::from_min_size(
                rect.min + vec2(0.0, 10.0),
                vec2(3.0, row_height - 20.0),
            );
            ui.painter()
                .rect_filled(bar, CornerRadius::same(2), ACCENT_RED);
        }

        let inner = rect.shrink2(vec2(10.0, 6.0));
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(inner)
                .layout(Layout::left_to_right(Align::Center)),
        );

        self.render_track_thumbnail_with_hover(
            &mut child,
            track,
            vec2(44.0, 44.0),
            row_hovered && !is_current,
        );
        child.add_space(10.0);

        let right_reserve = if is_current { 146.0 } else { 114.0 };
        let text_w = (child.available_width() - right_reserve).max(90.0);

        let mut action: Option<TrackRowAction> = None;

        child.allocate_ui_with_layout(
            vec2(text_w, 42.0),
            Layout::top_down(Align::LEFT),
            |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(&track.title)
                            .size(14.0)
                            .strong()
                            .color(if is_current { ACCENT_RED } else { TEXT_PRIMARY }),
                    )
                    .truncate(),
                );
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    if !track.artist.trim().is_empty() {
                        let hover_id = ui.make_persistent_id((row_salt, "artist_link_hover"));
                        let was_hovered = ui
                            .ctx()
                            .data(|d| d.get_temp::<bool>(hover_id).unwrap_or(false));
                        let mut rt = RichText::new(&track.artist).size(12.0).color(
                            if was_hovered {
                                TEXT_PRIMARY
                            } else {
                                TEXT_SECONDARY
                            },
                        );
                        if was_hovered {
                            rt = rt.underline();
                        }
                        let artist_resp =
                            ui.add(egui::Label::new(rt).truncate().sense(Sense::click()));
                        let is_hovered = artist_resp.hovered();
                        if is_hovered != was_hovered {
                            ui.ctx().data_mut(|d| d.insert_temp(hover_id, is_hovered));
                            ui.ctx().request_repaint();
                        }
                        if is_hovered {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if artist_resp.clicked() {
                            action = Some(TrackRowAction::GoToArtist {
                                artist_id: track.artist_id.clone(),
                                artist_name: track.artist.clone(),
                            });
                        }
                    }
                    if let Some(plays) = &track.plays
                        && !plays.is_empty()
                    {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("  •  {plays}"))
                                    .size(12.0)
                                    .color(TEXT_SECONDARY),
                            )
                            .truncate(),
                        );
                    }
                });
            },
        );

        child.with_layout(Layout::right_to_left(Align::Center), |ui| {
            // ⋮ More Context Menu button (uses Popup::menu so ONLY the clicked row opens!)
            let menu_id = ui.make_persistent_id((row_salt, "more_menu"));
            let (more_rect, more_resp) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::click());
            let menu_is_open = egui::Popup::is_id_open(ui.ctx(), menu_id);
            if more_resp.hovered() || menu_is_open {
                ui.painter()
                    .circle_filled(more_rect.center(), 13.0, BG_SURFACE_HOVER);
            }
            if more_resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            paint_more_dots_icon(
                ui.painter(),
                more_rect.center(),
                if more_resp.hovered() || row_hovered || menu_is_open {
                    TEXT_PRIMARY
                } else {
                    TEXT_MUTED
                },
            );

            egui::Popup::menu(&more_resp)
                .id(menu_id)
                .close_behavior(PopupCloseBehavior::CloseOnClick)
                .show(|ui| {
                    ui.set_min_width(168.0);
                    if ui.button("Play Next").clicked() {
                        action = Some(TrackRowAction::PlayNext);
                    }
                    if ui.button("Add to Queue").clicked() {
                        action = Some(TrackRowAction::AddToQueue);
                    }
                    if ui.button("Add to Playlist...").clicked() {
                        action = Some(TrackRowAction::AddToPlaylist);
                    }
                    if ui.button("Start Radio").clicked() {
                        action = Some(TrackRowAction::StartRadio);
                    }
                    if let Some(ref aid) = track.artist_id
                        && !aid.is_empty()
                        && ui.button("Go to Artist").clicked()
                    {
                        action = Some(TrackRowAction::GoToArtist {
                            artist_id: Some(aid.clone()),
                            artist_name: track.artist.clone(),
                        });
                    }
                    if show_remove {
                        ui.separator();
                        if ui
                            .button(RichText::new("Remove from Playlist").color(ERROR_TEXT))
                            .clicked()
                        {
                            action = Some(TrackRowAction::RemoveFromPlaylist);
                        }
                    }
                });

            // ♥ Like toggle button
            let (heart_rect, heart_resp) =
                ui.allocate_exact_size(vec2(28.0, 28.0), Sense::click());
            if heart_resp.hovered() {
                ui.painter()
                    .circle_filled(heart_rect.center(), 13.0, BG_SURFACE_HOVER);
            }
            if is_liked || row_hovered || heart_resp.hovered() {
                let col = if is_liked {
                    ACCENT_RED
                } else if heart_resp.hovered() {
                    TEXT_PRIMARY
                } else {
                    TEXT_SECONDARY
                };
                paint_heart_icon(ui.painter(), heart_rect.center(), 14.5, col, is_liked);
            }
            if heart_resp.on_hover_text(if is_liked { "Unlike" } else { "Like" }).clicked() {
                action = Some(TrackRowAction::ToggleLike);
            }

            ui.add_space(6.0);

            // Track duration (hide when metadata didn't supply duration instead of showing "0:00")
            if track.duration_secs > 0 {
                ui.label(
                    RichText::new(format_duration(track.duration_secs as f64))
                        .size(12.0)
                        .monospace()
                        .color(TEXT_SECONDARY),
                );
            }

            if is_current {
                ui.add_space(6.0);
                match status {
                    PlaybackStatus::Playing => {
                        let (eq_rect, eq_resp) =
                            ui.allocate_exact_size(vec2(16.0, 14.0), Sense::hover());
                        let t = ui.ctx().input(|i| i.time);
                        paint_eq_bars(ui.painter(), eq_rect, t, true, ACCENT_RED);
                        eq_resp.on_hover_text("Playing");
                    }
                    PlaybackStatus::Paused => {
                        let (eq_rect, eq_resp) =
                            ui.allocate_exact_size(vec2(16.0, 14.0), Sense::hover());
                        paint_eq_bars(
                            ui.painter(),
                            eq_rect,
                            0.0,
                            false,
                            Color32::from_rgba_unmultiplied(0xFF, 0x00, 0x33, 145),
                        );
                        eq_resp.on_hover_text("Paused");
                    }
                    PlaybackStatus::Loading => {
                        ui.label(RichText::new("Loading").size(11.0).strong().color(ACCENT_RED));
                    }
                    PlaybackStatus::ReconnectingDevice => {
                        ui.label(
                            RichText::new("Reconnecting")
                                .size(11.0)
                                .strong()
                                .color(WARN_TEXT),
                        );
                    }
                    PlaybackStatus::Ended => {
                        ui.label(
                            RichText::new("Ended")
                                .size(11.0)
                                .strong()
                                .color(TEXT_SECONDARY),
                        );
                    }
                    PlaybackStatus::Error(_) => {
                        ui.label(RichText::new("Error").size(11.0).strong().color(ERROR_TEXT));
                    }
                    PlaybackStatus::Idle => {}
                }
            }
        });

        if click_resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if action.is_none() && click_resp.clicked() {
            action = Some(TrackRowAction::Play);
        }

        action
    }

    // -------------------------------------------------------------------------
    // Bottom Player Bar (`78px`, `#1c1c1c`, 100% edge-to-edge + top-edge Seek Bar)
    // -------------------------------------------------------------------------
    fn render_player_bar(&mut self, ui: &mut egui::Ui, snap: &PlaybackSnapshot) {
        let ctx = ui.ctx().clone();
        ui.set_min_width(ui.available_width());

        let has_track = snap.track.is_some();
        let is_playing = matches!(snap.status, PlaybackStatus::Playing);
        let is_loading = matches!(snap.status, PlaybackStatus::Loading);
        let duration = snap.duration_secs.max(0.0);
        let shown_pos = self
            .dragging_seek_secs
            .unwrap_or(snap.position_secs)
            .clamp(0.0, duration.max(0.0));

        // 1. Thin Full-Width Seek Bar pinned along the top edge (`3px` -> `5px` hover/drag)
        // Knob is painted on the Foreground overlay layer so Panel::bottom NEVER clips its top half!
        let seek_w = ui.available_width();
        let (seek_hit_rect, seek_resp) =
            ui.allocate_exact_size(vec2(seek_w, 12.0), Sense::click_and_drag());
        let can_seek = has_track && duration > 0.0 && (snap.is_seekable || is_loading);
        let seek_active = can_seek && (seek_resp.hovered() || seek_resp.dragged());

        let track_h = if seek_active { 5.0 } else { 3.0 };
        let track_y = seek_hit_rect.min.y + 3.0;
        let track_rect = egui::Rect::from_min_size(
            pos2(seek_hit_rect.min.x, track_y),
            vec2(seek_w, track_h),
        );
        ui.painter()
            .rect_filled(track_rect, CornerRadius::ZERO, Color32::from_rgb(0x33, 0x33, 0x33));

        let frac = if duration > 0.0 {
            (shown_pos / duration).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        let fill_w = seek_w * frac;
        if fill_w > 0.5 {
            ui.painter().rect_filled(
                egui::Rect::from_min_size(track_rect.min, vec2(fill_w, track_h)),
                CornerRadius::ZERO,
                ACCENT_RED,
            );
        }

        if seek_active {
            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            let knob_r = if seek_resp.dragged() { 7.5 } else { 6.5 };
            let knob_x = (track_rect.min.x + fill_w)
                .clamp(track_rect.min.x + knob_r, track_rect.max.x - knob_r);
            let knob_center = pos2(knob_x, track_rect.center().y);
            let knob_painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                ui.make_persistent_id("seek_knob_overlay"),
            ));
            knob_painter.circle_filled(
                knob_center,
                knob_r + 1.5,
                Color32::from_black_alpha(110),
            );
            knob_painter.circle_filled(knob_center, knob_r, ACCENT_RED);

            if let Some(pointer) = seek_resp.interact_pointer_pos().or(seek_resp.hover_pos()) {
                let p_frac = ((pointer.x - seek_hit_rect.min.x) / seek_w.max(1.0)).clamp(0.0, 1.0);
                let target = (p_frac as f64) * duration;

                // Paint sleek rounded hover time preview bubble on Tooltip layer so Panel::bottom never clips it
                let tip_text = format_duration(target);
                let tip_center = pos2(
                    pointer.x.clamp(seek_hit_rect.min.x + 30.0, seek_hit_rect.max.x - 30.0),
                    seek_hit_rect.min.y - 16.0,
                );
                let tip_bg = egui::Rect::from_center_size(tip_center, vec2(54.0, 22.0));
                let tip_painter = ctx.layer_painter(egui::LayerId::new(
                    egui::Order::Tooltip,
                    ui.make_persistent_id("seek_hover_tooltip"),
                ));
                tip_painter.rect_filled(
                    tip_bg.expand(1.5),
                    CornerRadius::same(11),
                    Color32::from_black_alpha(110),
                );
                tip_painter.rect(
                    tip_bg,
                    CornerRadius::same(10),
                    BG_SURFACE_ELEVATED,
                    Stroke::new(1.0, BORDER_STRONG),
                    egui::StrokeKind::Inside,
                );
                tip_painter.text(
                    tip_center,
                    egui::Align2::CENTER_CENTER,
                    tip_text,
                    egui::FontId::monospace(10.5),
                    TEXT_PRIMARY,
                );

                if seek_resp.dragged() {
                    self.dragging_seek_secs = Some(target);
                } else if seek_resp.clicked() {
                    self.seek_or_update_resume(target, &ctx);
                }
            }
        }
        if seek_resp.drag_stopped()
            && let Some(target) = self.dragging_seek_secs.take()
        {
            self.seek_or_update_resume(target, &ctx);
        }

        // Optional status strip for error / WASAPI device hot-swap recovery
        match &snap.status {
            PlaybackStatus::Error(msg) => {
                let mut retry_clicked = false;
                let friendly = friendly_playback_error(msg);
                Frame::new()
                    .fill(ERROR_BG)
                    .inner_margin(Margin::symmetric(16, 5))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(&friendly)
                                    .size(11.5)
                                    .color(ERROR_TEXT),
                            )
                            .on_hover_text(msg);

                            if snap.track.is_some() {
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let btn = ui.add(
                                        egui::Button::new(
                                            RichText::new("Retry")
                                                .size(11.0)
                                                .strong()
                                                .color(TEXT_PRIMARY),
                                        )
                                        .fill(ACCENT_RED)
                                        .stroke(Stroke::NONE)
                                        .corner_radius(CornerRadius::same(10))
                                        .min_size(vec2(54.0, 20.0)),
                                    );
                                    if btn.hovered() {
                                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    if btn.clicked() {
                                        retry_clicked = true;
                                    }
                                });
                            }
                        });
                    });

                if retry_clicked
                    && let Some(track) = snap.track.clone()
                {
                    let resume_at = if snap.duration_secs > 2.0
                        && snap.position_secs > 1.0
                        && snap.position_secs < snap.duration_secs - 2.0
                    {
                        snap.position_secs
                    } else {
                        0.0
                    };
                    let effective_q = resolve_effective_bitrate(self.user_bitrate_pref, &track);
                    self.pending_resume_track = None;
                    self.dragging_seek_secs = None;
                    self.last_error_track_id = None;
                    self.consecutive_autoplay_errors = 0;
                    self.audio.play_track_at(track, effective_q, resume_at, true);
                    self.last_overlay_fp = None;
                    ctx.request_repaint();
                }
            }
            PlaybackStatus::ReconnectingDevice => {
                Frame::new()
                    .fill(Color32::from_rgb(0x24, 0x1D, 0x0C))
                    .inner_margin(Margin::symmetric(16, 4))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                RichText::new("Audio output device changed — recovering playback...")
                                    .size(11.5)
                                    .color(WARN_TEXT),
                            );
                        });
                    });
            }
            _ => {}
        }

        // 2. Main Player Controls Row (`68px` height, padded horizontally, 100% full width)
        // Uses exact fixed coordinate rects anchored to `bar_rect.center().x` so the center
        // transport cluster NEVER shifts even 1px when switching tracks of varying title lengths!
        Frame::new()
            .fill(BG_PLAYER)
            .inner_margin(Margin::symmetric(16, 8))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                let total_w = ui.available_width();
                let (bar_rect, _) = ui.allocate_exact_size(vec2(total_w, 56.0), Sense::hover());

                // Subtle ambient cover-art glow bleeding softly across the left of the player bar
                let full_bar_rect = bar_rect.expand2(vec2(16.0, 8.0));
                paint_player_bar_ambient_glow(ui.painter(), full_bar_rect, self.ambient_rgb);

                let center_w = 290.0_f32.min((total_w - 300.0).max(200.0));
                let cx = bar_rect.center().x;
                let center_rect = egui::Rect::from_center_size(
                    pos2(cx, bar_rect.center().y),
                    vec2(center_w, bar_rect.height()),
                );
                let left_rect = egui::Rect::from_min_max(
                    bar_rect.min,
                    pos2((center_rect.min.x - 12.0).max(bar_rect.min.x + 80.0), bar_rect.max.y),
                );
                let right_rect = egui::Rect::from_min_max(
                    pos2((center_rect.max.x + 12.0).min(bar_rect.max.x - 80.0), bar_rect.min.y),
                    bar_rect.max,
                );

                // LEFT: Cover + Title + Artist (strictly clipped to `left_rect`, cannot push center)
                {
                    let mut left_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(left_rect)
                            .layout(Layout::left_to_right(Align::Center)),
                    );
                    left_ui.set_clip_rect(left_rect);
                    if let Some(ref tr) = snap.track {
                        let (cov_rect, cov_resp) =
                            left_ui.allocate_exact_size(vec2(46.0, 46.0), Sense::click());
                        let fallback = if !tr.id.trim().is_empty() {
                            Some(format!("https://i.ytimg.com/vi/{}/hqdefault.jpg", tr.id))
                        } else {
                            None
                        };
                        if let Some(tex) = self.thumbs.get_or_request_with_fallback(
                            &tr.thumbnail,
                            fallback.as_deref(),
                            ImageKind::Cover,
                            &ctx,
                        ) {
                            paint_rounded_texture(left_ui.painter(), cov_rect, tex.id(), 6);
                        } else {
                            left_ui.painter().rect_filled(
                                cov_rect,
                                CornerRadius::same(6),
                                BG_SURFACE_ELEVATED,
                            );
                            paint_music_note_icon(
                                left_ui.painter(),
                                cov_rect.center(),
                                20.0,
                                theme::TEXT_MUTED,
                            );
                        }
                        if cov_resp.hovered() {
                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if cov_resp.on_hover_text("Toggle Now Playing View").clicked() {
                            if self.show_queue_drawer
                                && self.right_panel_tab == RightPanelTab::NowPlaying
                            {
                                self.show_queue_drawer = false;
                            } else {
                                self.show_queue_drawer = true;
                                self.right_panel_tab = RightPanelTab::NowPlaying;
                            }
                        }
                    } else {
                        self.render_thumbnail(&mut left_ui, "", vec2(46.0, 46.0), ImageKind::Cover);
                    }
                    left_ui.add_space(10.0);
                    left_ui.vertical(|ui| {
                        let title = snap
                            .track
                            .as_ref()
                            .map(|t| t.title.as_str())
                            .unwrap_or("No track playing");
                        let artist = snap
                            .track
                            .as_ref()
                            .map(|t| t.artist.as_str())
                            .unwrap_or("Pick a song or playlist to play");
                        ui.add(
                            egui::Label::new(
                                RichText::new(title)
                                    .size(13.5)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            )
                            .truncate(),
                        );
                        let artist_id = snap
                            .track
                            .as_ref()
                            .and_then(|t| t.artist_id.clone());
                        let can_open_artist = snap.track.is_some() && !artist.trim().is_empty();
                        let hover_id = ui.make_persistent_id("player_bar_artist_hover");
                        let was_hovered = can_open_artist
                            && ui.ctx().data(|d| d.get_temp::<bool>(hover_id).unwrap_or(false));
                        let mut artist_rt = RichText::new(artist).size(11.5).color(
                            if was_hovered {
                                TEXT_PRIMARY
                            } else {
                                TEXT_SECONDARY
                            },
                        );
                        if was_hovered {
                            artist_rt = artist_rt.underline();
                        }
                        let artist_resp = ui.add(
                            egui::Label::new(artist_rt)
                                .truncate()
                                .sense(if can_open_artist {
                                    Sense::click()
                                } else {
                                    Sense::hover()
                                }),
                        );
                        if can_open_artist {
                            let is_hovered = artist_resp.hovered();
                            if is_hovered != was_hovered {
                                ui.ctx().data_mut(|d| d.insert_temp(hover_id, is_hovered));
                                ui.ctx().request_repaint();
                            }
                            if is_hovered {
                                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if artist_resp.clicked() {
                                self.open_artist_for_track(artist_id, artist.to_string(), &ctx);
                            }
                        }
                        if !snap.stream_label.is_empty() {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&snap.stream_label)
                                        .size(10.0)
                                        .color(TEXT_MUTED),
                                )
                                .truncate(),
                            );
                        }
                    });
                }

                // CENTER: Fixed-coordinate Transport Controls locked to `cx` (zero jitter on track change)
                {
                    let is_podcast = snap
                        .track
                        .as_ref()
                        .is_some_and(|t| t.media_type.as_deref() == Some("podcast"));
                    let btn_y = center_rect.min.y + 20.0;
                    let time_y = center_rect.max.y - 7.0;

                    // White Circular Play / Pause locked exactly at `cx`
                    let play_rect = egui::Rect::from_center_size(pos2(cx, btn_y), vec2(38.0, 38.0));
                    let play_resp = ui.interact(
                        play_rect,
                        ui.make_persistent_id("player_btn_play_pause"),
                        Sense::click(),
                    );
                    paint_play_pause_circle(
                        ui.painter(),
                        play_rect.center(),
                        18.0,
                        is_playing,
                        has_track && !is_loading,
                        play_resp.hovered(),
                    );
                    if play_resp.hovered() && has_track {
                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if play_resp
                        .on_hover_text(if is_playing { "Pause (Space)" } else { "Play (Space)" })
                        .clicked()
                        && has_track
                        && !is_loading
                    {
                        self.toggle_play_pause_or_resume(&ctx);
                    }

                    // Prev (cx - 42)
                    let prev_rect =
                        egui::Rect::from_center_size(pos2(cx - 42.0, btn_y), vec2(32.0, 32.0));
                    let prev_resp = ui.interact(
                        prev_rect,
                        ui.make_persistent_id("player_btn_prev"),
                        Sense::click(),
                    );
                    if prev_resp.hovered() {
                        ui.painter()
                            .circle_filled(prev_rect.center(), 15.0, BG_SURFACE_HOVER);
                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    paint_prev_icon(
                        ui.painter(),
                        prev_rect.center(),
                        if has_track { TEXT_PRIMARY } else { TEXT_MUTED },
                    );
                    if prev_resp.on_hover_text("Previous").clicked() && has_track {
                        self.play_prev_track(snap.position_secs, &ctx);
                    }

                    // Shuffle (cx - 78)
                    let shuf = self.queue.shuffle_enabled();
                    let shuf_rect =
                        egui::Rect::from_center_size(pos2(cx - 78.0, btn_y), vec2(32.0, 32.0));
                    let shuf_resp = ui.interact(
                        shuf_rect,
                        ui.make_persistent_id("player_btn_shuffle"),
                        Sense::click(),
                    );
                    if shuf_resp.hovered() {
                        ui.painter()
                            .circle_filled(shuf_rect.center(), 15.0, BG_SURFACE_HOVER);
                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    paint_shuffle_icon(
                        ui.painter(),
                        shuf_rect.center(),
                        if shuf { ACCENT_RED } else { TEXT_SECONDARY },
                        shuf,
                    );
                    if shuf_resp
                        .on_hover_text(if shuf { "Shuffle: On" } else { "Shuffle: Off" })
                        .clicked()
                    {
                        self.queue.toggle_shuffle();
                        self.last_overlay_fp = None;
                    }

                    // Next (cx + 42)
                    let next_rect =
                        egui::Rect::from_center_size(pos2(cx + 42.0, btn_y), vec2(32.0, 32.0));
                    let next_resp = ui.interact(
                        next_rect,
                        ui.make_persistent_id("player_btn_next"),
                        Sense::click(),
                    );
                    if next_resp.hovered() {
                        ui.painter()
                            .circle_filled(next_rect.center(), 15.0, BG_SURFACE_HOVER);
                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    paint_next_icon(
                        ui.painter(),
                        next_rect.center(),
                        if has_track { TEXT_PRIMARY } else { TEXT_MUTED },
                    );
                    if next_resp.on_hover_text("Next").clicked() && has_track {
                        self.play_next_track(false, &ctx);
                    }

                    // Repeat (cx + 78)
                    let rep = self.queue.repeat_mode();
                    let rep_rect =
                        egui::Rect::from_center_size(pos2(cx + 78.0, btn_y), vec2(32.0, 32.0));
                    let rep_resp = ui.interact(
                        rep_rect,
                        ui.make_persistent_id("player_btn_repeat"),
                        Sense::click(),
                    );
                    if rep_resp.hovered() {
                        ui.painter()
                            .circle_filled(rep_rect.center(), 15.0, BG_SURFACE_HOVER);
                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    paint_repeat_icon(
                        ui.painter(),
                        rep_rect.center(),
                        if rep != RepeatMode::Off {
                            ACCENT_RED
                        } else {
                            TEXT_SECONDARY
                        },
                        rep,
                    );
                    if rep_resp.on_hover_text(rep.display_label()).clicked() {
                        self.queue.cycle_repeat();
                        self.last_overlay_fp = None;
                    }

                    // Podcast ±15s skip pills placed outside Shuffle/Repeat so center NEVER shifts
                    if is_podcast {
                        let back_rect =
                            egui::Rect::from_center_size(pos2(cx - 118.0, btn_y), vec2(38.0, 22.0));
                        let back_resp = ui.interact(
                            back_rect,
                            ui.make_persistent_id("player_btn_back15"),
                            Sense::click(),
                        );
                        ui.painter().rect_filled(
                            back_rect,
                            CornerRadius::same(10),
                            if back_resp.hovered() {
                                Color32::from_rgba_unmultiplied(0x60, 0xA5, 0xFA, 58)
                            } else {
                                PODCAST_BLUE_SOFT
                            },
                        );
                        ui.painter().text(
                            back_rect.center(),
                            egui::Align2::CENTER_CENTER,
                            "-15s",
                            egui::FontId::proportional(10.5),
                            PODCAST_BLUE,
                        );
                        if back_resp.hovered() {
                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if back_resp.on_hover_text("Rewind 15 seconds").clicked() && has_track {
                            let target = (snap.position_secs - 15.0).max(0.0);
                            self.seek_or_update_resume(target, &ctx);
                        }

                        let fwd_rect =
                            egui::Rect::from_center_size(pos2(cx + 118.0, btn_y), vec2(38.0, 22.0));
                        let fwd_resp = ui.interact(
                            fwd_rect,
                            ui.make_persistent_id("player_btn_fwd15"),
                            Sense::click(),
                        );
                        ui.painter().rect_filled(
                            fwd_rect,
                            CornerRadius::same(10),
                            if fwd_resp.hovered() {
                                Color32::from_rgba_unmultiplied(0x60, 0xA5, 0xFA, 58)
                            } else {
                                PODCAST_BLUE_SOFT
                            },
                        );
                        ui.painter().text(
                            fwd_rect.center(),
                            egui::Align2::CENTER_CENTER,
                            "+15s",
                            egui::FontId::proportional(10.5),
                            PODCAST_BLUE,
                        );
                        if fwd_resp.hovered() {
                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if fwd_resp
                            .on_hover_text("Skip forward 15 seconds")
                            .clicked()
                            && has_track
                        {
                            let target = (snap.position_secs + 15.0)
                                .min(snap.duration_secs.max(0.0));
                            self.seek_or_update_resume(target, &ctx);
                        }
                    }

                    // Elapsed / Total Time centered directly underneath the Play button
                    ui.painter().text(
                        pos2(cx, time_y),
                        egui::Align2::CENTER_CENTER,
                        format!(
                            "{} / {}",
                            format_duration(shown_pos),
                            format_duration(duration)
                        ),
                        egui::FontId::monospace(11.0),
                        TEXT_SECONDARY,
                    );
                }

                // RIGHT: Like, Add-to-Playlist, Queue Drawer, Speaker Mute + Sleek White-Knob Volume Slider
                {
                    let mut right_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(right_rect)
                            .layout(Layout::right_to_left(Align::Center)),
                    );
                    right_ui.set_clip_rect(right_rect);

                    // Sleek custom Volume slider with solid white circular knob + wheel control + % tooltip
                    let mut vol_pct = (snap.volume * 100.0).clamp(0.0, 100.0);
                    let wheel_pct = std::mem::take(&mut self.pending_volume_wheel_pct);
                    if wheel_pct.abs() > f32::EPSILON {
                        vol_pct = (vol_pct + wheel_pct).round().clamp(0.0, 100.0);
                        let new_vol = (vol_pct / 100.0).clamp(0.0, 1.0);
                        if new_vol > 0.01 {
                            self.last_nonzero_volume = new_vol;
                        }
                        self.audio.set_volume(new_vol);
                        self.session_dirty = true;
                        self.volume_tooltip_until =
                            Some(Instant::now() + Duration::from_millis(900));
                        ctx.request_repaint();
                    }
                    let vol_resp =
                        sleek_slider(&mut right_ui, &mut vol_pct, 0.0..=100.0, 96.0, None);
                    self.volume_slider_hovered = vol_resp.hovered()
                        || vol_resp.dragged()
                        || right_ui.rect_contains_pointer(vol_resp.rect.expand(4.0));
                    if vol_resp.changed() {
                        let new_vol = (vol_pct / 100.0).clamp(0.0, 1.0);
                        if new_vol > 0.01 {
                            self.last_nonzero_volume = new_vol;
                        }
                        self.audio.set_volume(new_vol);
                        self.session_dirty = true;
                    }
                    let show_vol_tip = vol_resp.hovered()
                        || vol_resp.dragged()
                        || vol_resp.is_pointer_button_down_on()
                        || self
                            .volume_tooltip_until
                            .is_some_and(|until| Instant::now() < until);
                    if show_vol_tip {
                        if self
                            .volume_tooltip_until
                            .is_some_and(|until| Instant::now() < until)
                        {
                            ctx.request_repaint_after(Duration::from_millis(100));
                        }
                        let pad_x = 7.0;
                        let track_min_x = vol_resp.rect.min.x + pad_x;
                        let track_max_x =
                            (vol_resp.rect.max.x - pad_x).max(track_min_x + 1.0);
                        let knob_x = track_min_x
                            + (track_max_x - track_min_x) * (vol_pct / 100.0).clamp(0.0, 1.0);
                        let tip_x = knob_x.clamp(
                            vol_resp.rect.min.x + 16.0,
                            (right_rect.max.x - 22.0).max(vol_resp.rect.min.x + 16.0),
                        );
                        let tip_center = pos2(tip_x, vol_resp.rect.min.y - 14.0);
                        let tip_bg = egui::Rect::from_center_size(tip_center, vec2(40.0, 20.0));
                        let tip_painter = ctx.layer_painter(egui::LayerId::new(
                            egui::Order::Tooltip,
                            right_ui.make_persistent_id("volume_pct_tooltip"),
                        ));
                        tip_painter.rect(
                            tip_bg,
                            CornerRadius::same(4),
                            BG_PRIMARY,
                            Stroke::new(1.0, BORDER_STRONG),
                            egui::StrokeKind::Inside,
                        );
                        tip_painter.text(
                            tip_center,
                            egui::Align2::CENTER_CENTER,
                            format!("{}%", vol_pct.round() as i32),
                            egui::FontId::monospace(10.5),
                            TEXT_PRIMARY,
                        );
                    }

                    // Speaker Mute button
                    let (spk_rect, spk_resp) =
                        right_ui.allocate_exact_size(vec2(28.0, 28.0), Sense::click());
                    if spk_resp.hovered() {
                        right_ui
                            .painter()
                            .circle_filled(spk_rect.center(), 13.0, BG_SURFACE_HOVER);
                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    paint_speaker_icon(
                        right_ui.painter(),
                        spk_rect.center(),
                        if spk_resp.hovered() {
                            TEXT_PRIMARY
                        } else {
                            TEXT_SECONDARY
                        },
                        snap.volume,
                    );
                    if spk_resp.on_hover_text("Mute / Unmute (M)").clicked() {
                        if snap.volume <= 0.005 {
                            self.audio
                                .set_volume(self.last_nonzero_volume.max(0.25));
                        } else {
                            self.last_nonzero_volume = snap.volume.max(0.25);
                            self.audio.set_volume(0.0);
                        }
                    }

                    // Up Next Queue drawer toggle
                    let queue_active =
                        self.show_queue_drawer && self.right_panel_tab == RightPanelTab::Queue;
                    let (q_rect, q_resp) =
                        right_ui.allocate_exact_size(vec2(28.0, 28.0), Sense::click());
                    if q_resp.hovered() || queue_active {
                        right_ui.painter().circle_filled(
                            q_rect.center(),
                            13.0,
                            if queue_active {
                                ACCENT_RED_SOFT
                            } else {
                                BG_SURFACE_HOVER
                            },
                        );
                    }
                    if q_resp.hovered() {
                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    paint_queue_icon(
                        right_ui.painter(),
                        q_rect.center(),
                        if queue_active {
                            ACCENT_RED
                        } else {
                            TEXT_SECONDARY
                        },
                    );
                    if q_resp.on_hover_text("Queue").clicked() {
                        if queue_active {
                            self.show_queue_drawer = false;
                        } else {
                            self.show_queue_drawer = true;
                            self.right_panel_tab = RightPanelTab::Queue;
                        }
                    }

                    // Spotify-style Now Playing right panel toggle
                    let np_active =
                        self.show_queue_drawer && self.right_panel_tab == RightPanelTab::NowPlaying;
                    let (np_rect, np_resp) =
                        right_ui.allocate_exact_size(vec2(28.0, 28.0), Sense::click());
                    if np_resp.hovered() || np_active {
                        right_ui.painter().circle_filled(
                            np_rect.center(),
                            13.0,
                            if np_active {
                                ACCENT_RED_SOFT
                            } else {
                                BG_SURFACE_HOVER
                            },
                        );
                    }
                    if np_resp.hovered() {
                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    paint_now_playing_panel_icon(
                        right_ui.painter(),
                        np_rect.center(),
                        if np_active { ACCENT_RED } else { TEXT_SECONDARY },
                        np_active,
                    );
                    if np_resp.on_hover_text("Now Playing View").clicked() {
                        if np_active {
                            self.show_queue_drawer = false;
                        } else {
                            self.show_queue_drawer = true;
                            self.right_panel_tab = RightPanelTab::NowPlaying;
                        }
                    }

                    // Synced Lyrics toggle button
                    let lyrics_active = self.view == ActiveView::Lyrics;
                    let (lyr_rect, lyr_resp) =
                        right_ui.allocate_exact_size(vec2(28.0, 28.0), Sense::click());
                    if lyr_resp.hovered() || lyrics_active {
                        right_ui.painter().circle_filled(
                            lyr_rect.center(),
                            13.0,
                            if lyrics_active {
                                ACCENT_RED_SOFT
                            } else {
                                BG_SURFACE_HOVER
                            },
                        );
                    }
                    if lyr_resp.hovered() {
                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    paint_lyrics_icon(
                        right_ui.painter(),
                        lyr_rect.center(),
                        if lyrics_active {
                            ACCENT_RED
                        } else if has_track {
                            TEXT_SECONDARY
                        } else {
                            TEXT_MUTED
                        },
                        lyrics_active,
                    );
                    if lyr_resp.on_hover_text("Lyrics").clicked() && (has_track || lyrics_active) {
                        if lyrics_active {
                            self.navigate_back();
                        } else {
                            self.navigate_to(ActiveView::Lyrics);
                        }
                    }

                    // Add current track to Playlist + Like
                    if let Some(ref cur) = snap.track {
                        let (pl_rect, pl_resp) =
                            right_ui.allocate_exact_size(vec2(28.0, 28.0), Sense::click());
                        if pl_resp.hovered() {
                            right_ui
                                .painter()
                                .circle_filled(pl_rect.center(), 13.0, BG_SURFACE_HOVER);
                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        paint_plus_icon(
                            right_ui.painter(),
                            pl_rect.center(),
                            if pl_resp.hovered() {
                                TEXT_PRIMARY
                            } else {
                                TEXT_SECONDARY
                            },
                        );
                        if pl_resp.on_hover_text("Add to Playlist").clicked() {
                            self.add_playlist_modal.track = Some(cur.clone());
                        }

                        // Like current track
                        let is_liked = self.liked_ids.contains(&cur.id);
                        let (lk_rect, lk_resp) =
                            right_ui.allocate_exact_size(vec2(28.0, 28.0), Sense::click());
                        if lk_resp.hovered() {
                            right_ui
                                .painter()
                                .circle_filled(lk_rect.center(), 13.0, BG_SURFACE_HOVER);
                            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        paint_heart_icon(
                            right_ui.painter(),
                            lk_rect.center(),
                            15.0,
                            if is_liked {
                                ACCENT_RED
                            } else if lk_resp.hovered() {
                                TEXT_PRIMARY
                            } else {
                                TEXT_SECONDARY
                            },
                            is_liked,
                        );
                        if lk_resp
                            .on_hover_text(if is_liked { "Unlike" } else { "Like" })
                            .clicked()
                        {
                            self.toggle_like(cur, &ctx);
                        }
                    }
                }
            });
    }

    // -------------------------------------------------------------------------
    // Thumbnails & Circular Avatar
    // -------------------------------------------------------------------------
    fn render_track_thumbnail(&mut self, ui: &mut egui::Ui, track: &Track, size: Vec2) {
        self.render_track_thumbnail_with_hover(ui, track, size, false);
    }

    fn render_track_thumbnail_with_hover(
        &mut self,
        ui: &mut egui::Ui,
        track: &Track,
        size: Vec2,
        show_hover_play: bool,
    ) {
        let fallback = if !track.id.trim().is_empty() {
            Some(format!("https://i.ytimg.com/vi/{}/hqdefault.jpg", track.id))
        } else {
            None
        };
        let corner = if size.x >= 96.0 { 10 } else { 6 };
        self.render_thumbnail_rounded(
            ui,
            &track.thumbnail,
            fallback.as_deref(),
            size,
            ImageKind::Cover,
            corner,
            show_hover_play,
        );
    }

    fn render_thumbnail(&mut self, ui: &mut egui::Ui, url: &str, size: Vec2, kind: ImageKind) {
        self.render_thumbnail_with_fallback(ui, url, None, size, kind);
    }

    fn render_thumbnail_with_fallback(
        &mut self,
        ui: &mut egui::Ui,
        url: &str,
        fallback_url: Option<&str>,
        size: Vec2,
        kind: ImageKind,
    ) {
        let corner = if size.x >= 96.0 { 10 } else { 6 };
        self.render_thumbnail_rounded(ui, url, fallback_url, size, kind, corner, false);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_thumbnail_rounded(
        &mut self,
        ui: &mut egui::Ui,
        url: &str,
        fallback_url: Option<&str>,
        size: Vec2,
        kind: ImageKind,
        corner_radius: u8,
        show_hover_play: bool,
    ) {
        let ctx = ui.ctx().clone();
        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());

        // Skip off-screen thumbnails inside ScrollAreas so they never thrash the 100-entry LRU cache
        // or trigger redundant downloads while scrolled out of view!
        if !ui.is_rect_visible(rect) {
            return;
        }

        if let Some(tex) = self
            .thumbs
            .get_or_request_with_fallback(url, fallback_url, kind, &ctx)
        {
            paint_rounded_texture(ui.painter(), rect, tex.id(), corner_radius);
        } else {
            ui.painter().rect_filled(
                rect,
                CornerRadius::same(corner_radius),
                BG_SURFACE_ELEVATED,
            );
            paint_music_note_icon(ui.painter(), rect.center(), size.y * 0.45, theme::TEXT_MUTED);
        }

        if show_hover_play {
            paint_hover_play_overlay(ui.painter(), rect, corner_radius);
        }
    }

    fn render_circular_avatar(&mut self, ui: &mut egui::Ui, url: &str, diameter: f32) {
        let ctx = ui.ctx().clone();
        let (rect, _) = ui.allocate_exact_size(vec2(diameter, diameter), Sense::hover());

        if !ui.is_rect_visible(rect) {
            return;
        }

        let radius = diameter * 0.5;

        if let Some(tex) = self.thumbs.get_or_request(url, ImageKind::Cover, &ctx) {
            paint_circular_texture(ui.painter(), rect.center(), radius, tex.id());
        } else {
            ui.painter()
                .circle_filled(rect.center(), radius, BG_SURFACE_ELEVATED);
            paint_music_note_icon(ui.painter(), rect.center(), diameter * 0.4, TEXT_MUTED);
        }
    }
}

impl eframe::App for MioTuneApp {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        const SCROLL_SPEED_MULTIPLIER: f32 = 1.5;
        if self.volume_slider_hovered {
            raw_input.events.retain(|ev| {
                if let egui::Event::MouseWheel { unit, delta, .. } = ev {
                    let pct_delta = match unit {
                        egui::MouseWheelUnit::Line => (delta.y / 3.0) * 5.0,
                        egui::MouseWheelUnit::Point => (delta.y / 40.0) * 5.0,
                        egui::MouseWheelUnit::Page => delta.y * 10.0,
                    };
                    self.pending_volume_wheel_pct += pct_delta;
                    false
                } else {
                    true
                }
            });
        } else {
            for ev in &mut raw_input.events {
                if let egui::Event::MouseWheel { delta, .. } = ev {
                    delta.y *= SCROLL_SPEED_MULTIPLIER;
                }
            }
        }
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Intercept window close -> hide to System Tray (clears GPU textures + trims RAM once!)
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.hide_to_tray(ctx, true, true);
        }

        // Runs even while hidden in System Tray: handles Tray, Hotkeys, Overlay, & TrackEnded!
        self.drain_platform_events(ctx);
        self.poll_background(ctx);
        self.dispatch_due_suggestions(ctx);
        self.track_window_and_view_state(ctx);

        // Sync Overlay Mode state + window title so user always knows when in Overlay Mode
        let now_expanded = self.overlay.is_expanded_from_overlay();
        if now_expanded != self.overlay_expanded {
            self.overlay_expanded = now_expanded;
            if !now_expanded {
                self.overlay_typing_active = false;
            }
            let title = if now_expanded {
                "MioTune — OVERLAY MODE"
            } else {
                "MioTune"
            };
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.to_string()));
        }

        let snap = self.audio.snapshot();

        // Backfill missing (`0:00`) track durations once the audio stream reports real duration
        if snap.duration_secs >= 1.0
            && let Some(ref playing) = snap.track
        {
            let real_dur = snap.duration_secs.round() as i64;
            let mut updated_any = false;
            for list in [
                &mut self.recent_tracks,
                &mut self.top_tracks,
                &mut self.recommended_tracks,
                &mut self.trending_tracks,
                &mut self.liked,
            ] {
                for t in list.iter_mut() {
                    if t.id == playing.id && t.duration_secs <= 0 {
                        t.duration_secs = real_dur;
                        updated_any = true;
                    }
                }
            }
            for pl in &mut self.playlists {
                for t in &mut pl.tracks {
                    if t.id == playing.id && t.duration_secs <= 0 {
                        t.duration_secs = real_dur;
                        updated_any = true;
                    }
                }
            }
            if updated_any {
                let store = Arc::clone(&self.store);
                let tid = playing.id.clone();
                self.rt.spawn_blocking(move || {
                    let _ = store.update_track_duration(&tid, real_dur);
                });
            }
        }

        // Reset consecutive auto-skip error counter once the active track plays successfully
        if matches!(snap.status, PlaybackStatus::Playing)
            && self.consecutive_autoplay_errors > 0
            && snap
                .track
                .as_ref()
                .is_some_and(|t| self.queue.current_track().is_some_and(|c| c.id == t.id))
        {
            self.consecutive_autoplay_errors = 0;
            self.last_error_track_id = None;
        }

        // Legacy MioTune auto-skip on unavailable stream during autoplay (max 3 consecutive skips)
        if matches!(snap.status, PlaybackStatus::Error(_))
            && self.last_play_was_autoplay
            && self.consecutive_autoplay_errors < 3
            && let Some(ref failed_track) = snap.track
            && self.last_error_track_id.as_deref() != Some(failed_track.id.as_str())
        {
            self.last_error_track_id = Some(failed_track.id.clone());
            self.consecutive_autoplay_errors += 1;
            self.play_next_track(true, ctx);
        }

        // Periodic session auto-save (every 15s while playing, or 2s after volume/queue/seek change)
        let should_save_session = (self.session_dirty
            && self.last_session_save.elapsed() >= Duration::from_secs(2))
            || (matches!(snap.status, PlaybackStatus::Playing)
                && self.last_session_save.elapsed() >= Duration::from_secs(15));
        if should_save_session {
            self.save_playback_session(false);
        }

        self.sync_overlay(&snap);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let snap = self.audio.snapshot();

        // In-app keyboard shortcuts
        if ctx.input(|i| i.key_pressed(Key::K) && (i.modifiers.ctrl || i.modifiers.command)) {
            self.focus_search_next_frame = true;
        }
        if !ctx.egui_wants_keyboard_input() {
            if snap.track.is_some() && ctx.input(|i| i.key_pressed(Key::Space)) {
                self.toggle_play_pause_or_resume(&ctx);
            }
            if self.view == ActiveView::Lyrics && ctx.input(|i| i.key_pressed(Key::Escape)) {
                self.navigate_back();
            }
            if ctx.input(|i| i.key_pressed(Key::M) && i.modifiers == Modifiers::NONE) {
                if snap.volume <= 0.005 {
                    self.audio
                        .set_volume(self.last_nonzero_volume.max(0.25));
                } else {
                    self.last_nonzero_volume = snap.volume.max(0.25);
                    self.audio.set_volume(0.0);
                }
                self.session_dirty = true;
            }
        }

        // Smoothly interpolate ambient glow RGB toward the active track's cover accent color
        let target_ambient = if let Some(ref tr) = snap.track {
            let fallback = if !tr.id.trim().is_empty() {
                Some(format!("https://i.ytimg.com/vi/{}/hqdefault.jpg", tr.id))
            } else {
                None
            };
            if let Some(col) = self.thumbs.ambient_color_for(
                &tr.thumbnail,
                fallback.as_deref(),
                ImageKind::Cover,
            ) {
                [col.r() as f32, col.g() as f32, col.b() as f32]
            } else {
                // Soft fallback crimson while the thumbnail is still loading
                [96.0, 18.0, 34.0]
            }
        } else {
            [0.0, 0.0, 0.0]
        };
        let dt = ctx.input(|i| i.stable_dt).clamp(0.01, 0.1);
        let lerp_t = (dt * 7.5).clamp(0.08, 0.35);
        let mut ambient_transitioning = false;
        for c in 0..3 {
            let diff = target_ambient[c] - self.ambient_rgb[c];
            if diff.abs() > 0.75 {
                self.ambient_rgb[c] += diff * lerp_t;
                ambient_transitioning = true;
            } else {
                self.ambient_rgb[c] = target_ambient[c];
            }
        }

        // Zero-cost Polish: Dynamic Window Title (`<Title> — <Artist> | MioTune`), sent only on change
        let desired_title = format_window_title(snap.track.as_ref(), &snap.status);
        if desired_title != self.last_window_title {
            self.last_window_title = desired_title.clone();
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(desired_title));
        }

        // Expire finished toast cleanly so idle CPU returns immediately to 0%
        let toast_active = if let Some((_, created)) = self.toast {
            if created.elapsed() >= Duration::from_millis(TOAST_DURATION_MS) {
                self.toast = None;
                false
            } else {
                true
            }
        } else {
            false
        };

        // Smooth UI repaint while playing (~15 fps for EQ bars), ambient transition, toast, or loading;
        // strictly 0% CPU when paused, idle, ended, errored, or hidden in System Tray!
        if self.window_visible {
            if matches!(snap.status, PlaybackStatus::Playing) {
                ctx.request_repaint_after(Duration::from_millis(66));
            } else if ambient_transitioning || toast_active {
                ctx.request_repaint_after(Duration::from_millis(33));
            } else if matches!(
                snap.status,
                PlaybackStatus::Loading | PlaybackStatus::ReconnectingDevice
            ) || self.search_loading
                || self.trending_loading
                || self.recommended_loading
                || self.suggest_pending.is_some()
                || self.live_loading
                || self.podcast_loading
                || self.artist_loading
                || self.album_loading
                || self.remote_playlist_loading
                || self.quick_play_loading_card_id.is_some()
                || self.radio_loading
                || self.lyrics_loading_track_id.is_some()
                || self.settings_modal.update_checking
                || self.settings_modal.update_downloading
                || self.import_ui.is_importing
            {
                ctx.request_repaint_after(Duration::from_millis(200));
            }
        }

        // 1. 100% Full-Width Topbar (`#030303`)
        egui::Panel::top("miotune_top_bar")
            .exact_size(56.0)
            .frame(
                Frame::new()
                    .fill(BG_PRIMARY)
                    .inner_margin(Margin::symmetric(16, 8))
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE)),
            )
            .show(ui, |ui| {
                self.render_top_bar(ui, &snap);
            });

        // 2. 100% Full-Width Bottom Player Bar (`#1c1c1c`)
        egui::Panel::bottom("miotune_player_bar")
            .frame(Frame::new().fill(BG_PLAYER))
            .show(ui, |ui| {
                self.render_player_bar(ui, &snap);
            });

        // 3. Left Sidebar (`196px`, `#080808`)
        egui::Panel::left("miotune_sidebar")
            .exact_size(196.0)
            .frame(
                Frame::new()
                    .fill(BG_SIDEBAR)
                    .inner_margin(Margin::symmetric(10, 8))
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE)),
            )
            .show(ui, |ui| {
                self.render_sidebar(ui);
            });

        // 4. Optional Right Sidebar (`296px`: Now Playing View | Up Next Queue)
        if self.show_queue_drawer {
            egui::Panel::right("miotune_queue_drawer")
                .exact_size(296.0)
                .frame(
                    Frame::new()
                        .fill(Color32::from_rgb(0x0B, 0x0B, 0x0B))
                        .inner_margin(Margin::symmetric(14, 10))
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE)),
                )
                .show(ui, |ui| {
                    self.render_queue_drawer(ui, &snap);
                });
        }

        // 5. Central Content Area (`#030303`) with subtle dynamic Ambient Color Glow at top
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(BG_PRIMARY)
                    .inner_margin(Margin::symmetric(20, 14)),
            )
            .show(ui, |ui| {
                if self.view != ActiveView::Lyrics {
                    let glow_rect = ui.max_rect().expand2(vec2(20.0, 14.0));
                    paint_ambient_top_glow(ui.painter(), glow_rect, self.ambient_rgb);
                }
                self.render_central_view(ui, &snap);
            });

        // 6. Modals (Add to Playlist, Settings)
        let mut modal_actions = Vec::new();
        render_add_to_playlist_modal(
            &ctx,
            &mut self.add_playlist_modal,
            &self.playlists,
            &mut modal_actions,
        );
        render_settings_modal(&ctx, &mut self.settings_modal, &mut modal_actions);
        if !modal_actions.is_empty() {
            self.handle_modal_actions(modal_actions, &ctx);
        }

        // 7. Subtle Micro Toast overlay floating right above the Bottom Player Bar
        if let Some((ref text, created)) = self.toast {
            paint_micro_toast(
                &ctx,
                ui.make_persistent_id("miotune_micro_toast"),
                text,
                created.elapsed().as_secs_f32(),
            );
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.flush_window_and_view_state(true);
        self.save_playback_session(true);
        self.audio.stop();
        self.overlay.destroy();
    }
}

fn persistable_view_key(view: &ActiveView) -> Option<String> {
    match view {
        ActiveView::Home => Some("home".to_string()),
        ActiveView::Live => Some("live".to_string()),
        ActiveView::Podcast => Some("podcast".to_string()),
        ActiveView::Liked => Some("liked".to_string()),
        ActiveView::Playlists => Some("playlists".to_string()),
        ActiveView::PlaylistDetail(id) => Some(format!("playlist:{id}")),
        ActiveView::SearchResults
        | ActiveView::RemotePlaylist(_)
        | ActiveView::Artist(_)
        | ActiveView::Album(_)
        | ActiveView::Lyrics => None,
    }
}

fn restore_saved_view(
    saved: Option<&str>,
    playlists: &[SavedPlaylist],
) -> (ActiveView, SearchMode) {
    match saved.unwrap_or("home") {
        "live" => (ActiveView::Live, SearchMode::Live),
        "podcast" => (ActiveView::Podcast, SearchMode::Podcast),
        "liked" => (ActiveView::Liked, SearchMode::Songs),
        "playlists" => (ActiveView::Playlists, SearchMode::Songs),
        other => {
            if let Some(pl_id) = other.strip_prefix("playlist:") {
                if playlists.iter().any(|p| p.id == pl_id) {
                    return (ActiveView::PlaylistDetail(pl_id.to_string()), SearchMode::Songs);
                }
                return (ActiveView::Playlists, SearchMode::Songs);
            }
            (ActiveView::Home, SearchMode::Songs)
        }
    }
}

fn segmented_quality_btn(label: &str, active: bool) -> egui::Button<'static> {
    egui::Button::new(
        RichText::new(label.to_string())
            .size(11.5)
            .strong()
            .color(if active { BG_PRIMARY } else { TEXT_SECONDARY }),
    )
    .fill(if active {
        TEXT_PRIMARY
    } else {
        Color32::TRANSPARENT
    })
    .stroke(Stroke::NONE)
    .corner_radius(CornerRadius::same(14))
    .min_size(vec2(54.0, 22.0))
}

fn primary_white_pill_btn(label: &str) -> egui::Button<'static> {
    egui::Button::new(
        RichText::new(label.to_string())
            .strong()
            .size(12.5)
            .color(BG_PRIMARY),
    )
    .fill(TEXT_PRIMARY)
    .stroke(Stroke::NONE)
    .corner_radius(CornerRadius::same(16))
    .min_size(vec2(78.0, 30.0))
}

fn secondary_pill_btn(label: &str) -> egui::Button<'static> {
    egui::Button::new(
        RichText::new(label.to_string())
            .size(12.5)
            .color(TEXT_PRIMARY),
    )
    .fill(BG_SURFACE_ELEVATED)
    .stroke(Stroke::new(1.0, BORDER_STRONG))
    .corner_radius(CornerRadius::same(16))
    .min_size(vec2(78.0, 30.0))
}

fn format_cache_summary(cache: &RollingCache) -> String {
    let stats = cache.stats();
    let used_mb = stats.total_bytes as f64 / (1024.0 * 1024.0);
    let max_mb = stats.max_bytes / (1024 * 1024);
    let cap_str = if max_mb >= 1024 && max_mb.is_multiple_of(1024) {
        format!("{} GB", max_mb / 1024)
    } else {
        format!("{max_mb} MB")
    };
    format!("{used_mb:.1} MB / {cap_str} ({} track(s))", stats.file_count)
}

/// Converts raw playback error strings into a concise user-facing label (full raw text stays on hover).
fn friendly_playback_error(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("403") || lower.contains("410") {
        "Stream session expired or blocked — click Retry to reconnect.".to_string()
    } else if lower.contains("age-restricted") || lower.contains("confirm your age") {
        "This track is age-restricted on YouTube.".to_string()
    } else if lower.contains("timed out") || lower.contains("timeout") {
        "Connection timed out while loading audio — click Retry.".to_string()
    } else if lower.contains("dns")
        || lower.contains("connect")
        || lower.contains("network")
        || lower.contains("connection")
    {
        "Network error while streaming audio — check your connection and Retry.".to_string()
    } else if lower.contains("no audio") || lower.contains("all api providers failed") {
        "Audio stream is temporarily unavailable for this track.".to_string()
    } else {
        format!("Playback error: {raw}")
    }
}

/// Paints 3 crisp equalizer bars inside `rect` (animated smoothly when playing, static when paused).
fn paint_eq_bars(
    painter: &egui::Painter,
    rect: egui::Rect,
    time_secs: f64,
    animated: bool,
    color: Color32,
) {
    let bar_w = 3.0_f32;
    let gap = 2.5_f32;
    let total_w = bar_w * 3.0 + gap * 2.0;
    let start_x = rect.center().x - total_w * 0.5;
    let max_h = rect.height().max(8.0);
    let bottom_y = rect.max.y;

    let heights = if animated {
        let h0 = 0.30 + 0.70 * ((time_secs * 6.8).sin() * 0.5 + 0.5) as f32;
        let h1 = 0.30 + 0.70 * ((time_secs * 8.4 + 1.9).sin() * 0.5 + 0.5) as f32;
        let h2 = 0.30 + 0.70 * ((time_secs * 7.5 + 3.7).sin() * 0.5 + 0.5) as f32;
        [h0, h1, h2]
    } else {
        [0.42, 0.72, 0.52]
    };

    for (i, frac) in heights.into_iter().enumerate() {
        let x = start_x + i as f32 * (bar_w + gap);
        let h = (max_h * frac).max(3.0);
        let bar = egui::Rect::from_min_max(pos2(x, bottom_y - h), pos2(x + bar_w, bottom_y));
        painter.rect_filled(bar, CornerRadius::same(1), color);
    }
}

/// Paints a smooth vertical GPU-accelerated gradient wash across the top of the Central Panel
/// tinted by the active cover art's ambient color (0 extra textures, 0 blur passes).
fn paint_ambient_top_glow(painter: &egui::Painter, panel_rect: egui::Rect, rgb: [f32; 3]) {
    let r = rgb[0].round().clamp(0.0, 255.0) as u8;
    let g = rgb[1].round().clamp(0.0, 255.0) as u8;
    let b = rgb[2].round().clamp(0.0, 255.0) as u8;
    if r == 0 && g == 0 && b == 0 {
        return;
    }

    let glow_h = 220.0_f32.min(panel_rect.height());
    let mid_y = panel_rect.min.y + glow_h * 0.45;
    let end_y = panel_rect.min.y + glow_h;

    let top_col = Color32::from_rgba_unmultiplied(r, g, b, 46);
    let mid_col = Color32::from_rgba_unmultiplied(r, g, b, 16);
    let end_col = Color32::from_rgba_unmultiplied(r, g, b, 0);

    let mut mesh = egui::Mesh::default();
    let x0 = panel_rect.min.x;
    let x1 = panel_rect.max.x;
    let uv = egui::epaint::WHITE_UV;

    mesh.vertices.push(egui::epaint::Vertex { pos: pos2(x0, panel_rect.min.y), uv, color: top_col });
    mesh.vertices.push(egui::epaint::Vertex { pos: pos2(x1, panel_rect.min.y), uv, color: top_col });
    mesh.vertices.push(egui::epaint::Vertex { pos: pos2(x0, mid_y), uv, color: mid_col });
    mesh.vertices.push(egui::epaint::Vertex { pos: pos2(x1, mid_y), uv, color: mid_col });
    mesh.vertices.push(egui::epaint::Vertex { pos: pos2(x0, end_y), uv, color: end_col });
    mesh.vertices.push(egui::epaint::Vertex { pos: pos2(x1, end_y), uv, color: end_col });

    mesh.indices.extend_from_slice(&[0, 1, 2, 2, 1, 3, 2, 3, 4, 4, 3, 5]);
    painter.add(egui::Shape::mesh(mesh));
}

/// Paints a soft horizontal ambient tint behind the left album-cover section of the Player Bar.
fn paint_player_bar_ambient_glow(painter: &egui::Painter, bar_rect: egui::Rect, rgb: [f32; 3]) {
    let r = rgb[0].round().clamp(0.0, 255.0) as u8;
    let g = rgb[1].round().clamp(0.0, 255.0) as u8;
    let b = rgb[2].round().clamp(0.0, 255.0) as u8;
    if r == 0 && g == 0 && b == 0 {
        return;
    }

    let glow_w = (bar_rect.width() * 0.42).clamp(240.0, 520.0);
    let x0 = bar_rect.min.x;
    let x1 = (x0 + glow_w).min(bar_rect.max.x);
    let y0 = bar_rect.min.y;
    let y1 = bar_rect.max.y;

    let left_col = Color32::from_rgba_unmultiplied(r, g, b, 34);
    let right_col = Color32::from_rgba_unmultiplied(r, g, b, 0);

    let mut mesh = egui::Mesh::default();
    let uv = egui::epaint::WHITE_UV;
    mesh.vertices.push(egui::epaint::Vertex { pos: pos2(x0, y0), uv, color: left_col });
    mesh.vertices.push(egui::epaint::Vertex { pos: pos2(x1, y0), uv, color: right_col });
    mesh.vertices.push(egui::epaint::Vertex { pos: pos2(x0, y1), uv, color: left_col });
    mesh.vertices.push(egui::epaint::Vertex { pos: pos2(x1, y1), uv, color: right_col });
    mesh.indices.extend_from_slice(&[0, 1, 2, 2, 1, 3]);
    painter.add(egui::Shape::mesh(mesh));
}

/// Paints a richer moody ambient backdrop behind the full Synced Lyrics stage.
fn paint_lyrics_ambient_backdrop(painter: &egui::Painter, rect: egui::Rect, rgb: [f32; 3]) {
    let mut r = rgb[0].round().clamp(0.0, 255.0) as u8;
    let mut g = rgb[1].round().clamp(0.0, 255.0) as u8;
    let mut b = rgb[2].round().clamp(0.0, 255.0) as u8;
    if r == 0 && g == 0 && b == 0 {
        r = 74;
        g = 18;
        b = 42;
    }

    let top_col = Color32::from_rgba_unmultiplied(r, g, b, 78);
    let mid_col = Color32::from_rgba_unmultiplied(r, g, b, 34);
    let bot_col = Color32::from_rgba_unmultiplied(r, g, b, 8);
    let mid_y = rect.min.y + rect.height() * 0.48;

    let mut mesh = egui::Mesh::default();
    let uv = egui::epaint::WHITE_UV;
    mesh.vertices.push(egui::epaint::Vertex { pos: pos2(rect.min.x, rect.min.y), uv, color: top_col });
    mesh.vertices.push(egui::epaint::Vertex { pos: pos2(rect.max.x, rect.min.y), uv, color: top_col });
    mesh.vertices.push(egui::epaint::Vertex { pos: pos2(rect.min.x, mid_y), uv, color: mid_col });
    mesh.vertices.push(egui::epaint::Vertex { pos: pos2(rect.max.x, mid_y), uv, color: mid_col });
    mesh.vertices.push(egui::epaint::Vertex { pos: pos2(rect.min.x, rect.max.y), uv, color: bot_col });
    mesh.vertices.push(egui::epaint::Vertex { pos: pos2(rect.max.x, rect.max.y), uv, color: bot_col });
    mesh.indices.extend_from_slice(&[0, 1, 2, 2, 1, 3, 2, 3, 4, 4, 3, 5]);
    painter.add(egui::Shape::mesh(mesh));
}

/// Paints a smooth fading bottom-center Micro Toast pill above the player bar.
fn paint_micro_toast(ctx: &egui::Context, id: egui::Id, text: &str, elapsed_secs: f32) {
    let total = TOAST_DURATION_MS as f32 / 1000.0;
    if elapsed_secs >= total {
        return;
    }
    let alpha_frac = if elapsed_secs < 0.14 {
        (elapsed_secs / 0.14).clamp(0.0, 1.0)
    } else if elapsed_secs > total - 0.32 {
        ((total - elapsed_secs) / 0.32).clamp(0.0, 1.0)
    } else {
        1.0
    };
    let screen = ctx.content_rect();
    let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, id));
    let font = egui::FontId::proportional(12.5);
    let galley = painter.layout_no_wrap(
        text.to_string(),
        font,
        Color32::from_rgba_unmultiplied(0xFF, 0xFF, 0xFF, (alpha_frac * 255.0) as u8),
    );
    let pad = vec2(16.0, 8.0);
    let box_size = galley.size() + pad * 2.0;
    let center = pos2(screen.center().x, screen.max.y - 102.0);
    let rect = egui::Rect::from_center_size(center, box_size);
    let bg_a = (alpha_frac * 238.0).round() as u8;
    let stroke_a = (alpha_frac * 180.0).round() as u8;
    painter.rect(
        rect,
        CornerRadius::same(16),
        Color32::from_rgba_unmultiplied(0x1E, 0x1E, 0x1E, bg_a),
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(0x42, 0x42, 0x42, stroke_a)),
        egui::StrokeKind::Inside,
    );
    painter.galley(rect.min + pad, galley, Color32::WHITE);
}

/// Filters `tracks` by case-insensitive substring against title/artist and returns matching
/// original indices sorted according to `sort` (preserving original relative order for ties).
pub fn filter_and_sort_track_indices(
    tracks: &[Track],
    query: &str,
    sort: TrackSortMode,
) -> Vec<usize> {
    let q = query.trim().to_lowercase();
    let mut indices: Vec<usize> = tracks
        .iter()
        .enumerate()
        .filter(|(_, t)| {
            if q.is_empty() {
                return true;
            }
            t.title.to_lowercase().contains(&q) || t.artist.to_lowercase().contains(&q)
        })
        .map(|(i, _)| i)
        .collect();

    match sort {
        TrackSortMode::Custom => {}
        TrackSortMode::TitleAsc => {
            indices.sort_by(|&a, &b| {
                tracks[a]
                    .title
                    .to_lowercase()
                    .cmp(&tracks[b].title.to_lowercase())
                    .then_with(|| a.cmp(&b))
            });
        }
        TrackSortMode::ArtistAsc => {
            indices.sort_by(|&a, &b| {
                tracks[a]
                    .artist
                    .to_lowercase()
                    .cmp(&tracks[b].artist.to_lowercase())
                    .then_with(|| {
                        tracks[a]
                            .title
                            .to_lowercase()
                            .cmp(&tracks[b].title.to_lowercase())
                    })
                    .then_with(|| a.cmp(&b))
            });
        }
        TrackSortMode::DurationAsc => {
            indices.sort_by(|&a, &b| {
                tracks[a]
                    .duration_secs
                    .cmp(&tracks[b].duration_secs)
                    .then_with(|| a.cmp(&b))
            });
        }
    }

    indices
}

/// Selects up to 4 distinct cover URLs (with `hqdefault.jpg` fallbacks) for a Playlist 2x2 Mosaic.
pub fn select_mosaic_covers(tracks: &[Track]) -> Vec<(String, Option<String>)> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(4);
    for t in tracks {
        let fb = if !t.id.trim().is_empty() {
            Some(format!("https://i.ytimg.com/vi/{}/hqdefault.jpg", t.id))
        } else {
            None
        };
        let key = if !t.thumbnail.trim().is_empty() {
            t.thumbnail.trim().to_string()
        } else if let Some(ref f) = fb {
            f.clone()
        } else {
            continue;
        };
        if seen.insert(key) {
            out.push((t.thumbnail.clone(), fb));
            if out.len() >= 4 {
                break;
            }
        }
    }
    out
}

/// Formats total playlist duration into a human-friendly string (e.g. `"2 hr 34 min"` or `"41 min"`).
pub fn format_total_duration_human(tracks: &[Track]) -> String {
    let total_secs: i64 = tracks.iter().map(|t| t.duration_secs.max(0)).sum();
    if total_secs <= 0 {
        return String::new();
    }
    let total_mins = (total_secs + 30) / 60;
    let hrs = total_mins / 60;
    let mins = total_mins % 60;
    if hrs > 0 && mins > 0 {
        format!("{hrs} hr {mins} min")
    } else if hrs > 0 {
        format!("{hrs} hr")
    } else if total_mins > 0 {
        format!("{total_mins} min")
    } else {
        format!("{total_secs} sec")
    }
}

/// Builds the dynamic native Windows title string (`<Title> — <Artist> | MioTune` when active).
pub fn format_window_title(track: Option<&Track>, status: &PlaybackStatus) -> String {
    if matches!(status, PlaybackStatus::Idle) {
        return "MioTune".to_string();
    }
    let Some(t) = track else {
        return "MioTune".to_string();
    };
    let title = t.title.trim();
    let artist = t.artist.trim();
    if title.is_empty() {
        "MioTune".to_string()
    } else if artist.is_empty() || artist == "Unknown Artist" {
        format!("{title} | MioTune")
    } else {
        format!("{title} — {artist} | MioTune")
    }
}

/// Formats seconds into `M:SS` or `H:MM:SS`.
pub fn format_duration(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return "0:00".to_string();
    }
    let total = secs.floor() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}
