//! Phase 2 modals and import panels:
//! - Spotify / YouTube Link & Exportify CSV Import panels with live Progress, Cancel & Unmatched list
//! - Add to Playlist modal (toggle existing playlists + Create & Add)
//! - Settings modal (Native Overlay enabled/shortcut/opacity, Audio Cache, Piped fallback instances)

use crate::audio::{EQ_MAX_GAIN_DB, EQ_MIN_GAIN_DB, EqConfig, EqPreset};
use crate::core::importer::{ImportTarget, PlaylistImportResult};
use crate::core::spotify::ImportProgressEvent;
use crate::core::storage::{
    CACHE_LIMIT_PRESETS_MB, DEFAULT_OVERLAY_SHORTCUT, MAX_OVERLAY_OPACITY, MIN_OVERLAY_OPACITY,
    OverlayConfig, SavedPlaylist,
};
use crate::core::updater::{ReleaseUpdateInfo, UpdateDownloadProgress};
use crate::core::Track;
use crate::ui::icons::sleek_slider;
use crate::ui::theme::{
    ACCENT_RED, ACCENT_RED_DIM, ACCENT_RED_SOFT, BG_PRIMARY, BG_SURFACE, BG_SURFACE_ELEVATED,
    BG_SURFACE_HOVER, BORDER_STRONG, BORDER_SUBTLE, ERROR_BG, ERROR_TEXT, SPOTIFY_GREEN,
    SPOTIFY_GREEN_BRIGHT, SPOTIFY_GREEN_SOFT, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY, WARN_BG,
    WARN_TEXT,
};
use egui::{
    Align, Color32, CornerRadius, Frame, Layout, Margin, RichText, ScrollArea, Stroke,
    TextEdit, Window, vec2,
};
use std::path::PathBuf;

/// Actions emitted by modals/import panels back to [`crate::ui::MioTuneApp`].
pub enum ModalAction {
    ToggleTrackInPlaylist {
        playlist_id: String,
        track: Track,
    },
    CreatePlaylistAndAdd {
        name: String,
        track: Track,
    },
    ApplyOverlaySettings {
        enabled: bool,
        shortcut: String,
    },
    SetOverlayOpacity(u8),
    SetCacheLimitMb(u64),
    ClearAudioCache,
    SavePipedInstances(String),
    StartLinkImport {
        url: String,
        target: ImportTarget,
    },
    PickCsvFile,
    StartCsvImport {
        path: PathBuf,
        playlist_name: String,
        target: ImportTarget,
    },
    CancelImport,
    SearchUnmatchedQuery(String),
    DismissImportResult,
    UpdateEq(EqConfig),
    CheckForUpdates,
    DownloadAndInstallUpdate {
        url: String,
        asset_name: Option<String>,
    },
    OpenExternalUrl(String),
}

#[derive(Default)]
pub struct ImportPanelUi {
    pub show_link_panel: bool,
    pub show_csv_panel: bool,
    pub link_input: String,
    pub link_target: ImportTargetChoice,
    pub csv_path: Option<PathBuf>,
    pub csv_playlist_name: String,
    pub csv_target: ImportTargetChoice,
    pub is_importing: bool,
    pub progress: Option<ImportProgressEvent>,
    pub last_result: Option<PlaylistImportResult>,
    pub last_error: Option<String>,
    pub show_unmatched: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImportTargetChoice {
    #[default]
    Playlist,
    Liked,
}

impl From<ImportTargetChoice> for ImportTarget {
    fn from(v: ImportTargetChoice) -> Self {
        match v {
            ImportTargetChoice::Playlist => ImportTarget::Playlist,
            ImportTargetChoice::Liked => ImportTarget::Liked,
        }
    }
}

pub struct SettingsModalState {
    pub open: bool,
    pub overlay_enabled: bool,
    pub overlay_shortcut_input: String,
    pub overlay_opacity: u8,
    pub shortcut_feedback: Option<Result<String, String>>,
    pub eq: EqConfig,
    pub update_checking: bool,
    pub update_info: Option<ReleaseUpdateInfo>,
    pub update_error: Option<String>,
    pub update_downloading: bool,
    pub update_progress: Option<UpdateDownloadProgress>,
    pub update_status_msg: Option<String>,
    pub piped_instances_text: String,
    pub piped_feedback: Option<Result<String, String>>,
    pub cache_limit_mb: u64,
    pub cache_summary: String,
    pub show_advanced: bool,
}

impl SettingsModalState {
    pub fn from_config(
        cfg: &OverlayConfig,
        eq: EqConfig,
        cache_limit_mb: u64,
        instances: &[String],
    ) -> Self {
        Self {
            open: false,
            overlay_enabled: cfg.enabled,
            overlay_shortcut_input: cfg.shortcut.clone(),
            overlay_opacity: cfg.opacity,
            shortcut_feedback: None,
            eq: eq.sanitized(),
            update_checking: false,
            update_info: None,
            update_error: None,
            update_downloading: false,
            update_progress: None,
            update_status_msg: None,
            piped_instances_text: instances.join("\n"),
            piped_feedback: None,
            cache_limit_mb,
            cache_summary: format!("0.0 MB / {cache_limit_mb} MB (0 tracks)"),
            show_advanced: false,
        }
    }
}

#[derive(Default)]
pub struct AddToPlaylistModalState {
    pub track: Option<Track>,
    pub new_playlist_name: String,
}

/// Renders the expandable Spotify/YouTube Link & Exportify CSV import panels + live progress/results
/// inside the Playlists view.
pub fn render_import_ui(
    ui: &mut egui::Ui,
    state: &mut ImportPanelUi,
    actions: &mut Vec<ModalAction>,
) {
    // Live Progress Banner
    if state.is_importing
        && let Some(ref prog) = state.progress
    {
        let is_rate_limited = prog.phase == "rate_limited";
        let (bg, border, bar_color) = if is_rate_limited {
            (WARN_BG, WARN_TEXT, WARN_TEXT)
        } else {
            (SPOTIFY_GREEN_SOFT, SPOTIFY_GREEN, SPOTIFY_GREEN_BRIGHT)
        };

        Frame::new()
            .fill(bg)
            .stroke(Stroke::new(1.0, border))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::same(12))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        RichText::new(format!("Importing: {}", prog.playlist_name))
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let cancel_btn = egui::Button::new(
                            RichText::new("Cancel").size(12.0).color(ERROR_TEXT),
                        )
                        .fill(ERROR_BG)
                        .stroke(Stroke::new(1.0, ACCENT_RED_DIM))
                        .corner_radius(CornerRadius::same(14));
                        if ui.add(cancel_btn).clicked() {
                            actions.push(ModalAction::CancelImport);
                        }
                    });
                });
                ui.add_space(6.0);

                let frac = if prog.total > 0 {
                    (prog.processed as f32 / prog.total as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let (bar_rect, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 6.0), egui::Sense::hover());
                ui.painter().rect_filled(
                    bar_rect,
                    CornerRadius::same(3),
                    Color32::from_rgb(0x2B, 0x2B, 0x2B),
                );
                let fill_rect = egui::Rect::from_min_size(
                    bar_rect.min,
                    vec2(bar_rect.width() * frac, bar_rect.height()),
                );
                ui.painter()
                    .rect_filled(fill_rect, CornerRadius::same(3), bar_color);

                ui.add_space(6.0);
                let stats = if prog.total > 0 {
                    format!(
                        "{}/{}  •  Matched: {}  •  Skipped: {}  •  Unmatched: {}",
                        prog.processed, prog.total, prog.matched, prog.skipped, prog.failed
                    )
                } else {
                    prog.detail.clone()
                };
                ui.label(RichText::new(stats).size(12.0).color(TEXT_PRIMARY));
                if !prog.current_track.is_empty() {
                    ui.label(
                        RichText::new(format!("Matching: {}", prog.current_track))
                            .size(11.5)
                            .color(TEXT_SECONDARY),
                    );
                } else if !prog.detail.is_empty() && prog.total > 0 {
                    ui.label(RichText::new(&prog.detail).size(11.5).color(TEXT_SECONDARY));
                }
            });
        ui.add_space(10.0);
    }

    // Error Banner
    if let Some(ref err) = state.last_error.clone() {
        Frame::new()
            .fill(ERROR_BG)
            .stroke(Stroke::new(1.0, ACCENT_RED_DIM))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::same(12))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new(err).size(12.5).color(ERROR_TEXT));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button("Dismiss").clicked() {
                            state.last_error = None;
                        }
                    });
                });
            });
        ui.add_space(10.0);
    }

    // Completed Result Summary + Expandable Unmatched Tracks List
    if let Some(ref res) = state.last_result.clone() {
        let is_warn = res.cancelled || res.rate_limited || !res.unmatched.is_empty();
        let (bg, border) = if is_warn {
            (WARN_BG, WARN_TEXT)
        } else {
            (SPOTIFY_GREEN_SOFT, SPOTIFY_GREEN)
        };
        Frame::new()
            .fill(bg)
            .stroke(Stroke::new(1.0, border))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::same(12))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    let target_label = match res.target {
                        ImportTarget::Liked => "Liked Songs".to_string(),
                        ImportTarget::Playlist => res
                            .playlist
                            .as_ref()
                            .map(|p| p.name.clone())
                            .unwrap_or_else(|| "Playlist".to_string()),
                    };
                    ui.label(
                        RichText::new(format!(
                            "Import finished ({target_label}): {} matched, {} skipped, {} unmatched",
                            res.matched_count,
                            res.skipped_count,
                            res.unmatched.len()
                        ))
                        .strong()
                        .size(12.5)
                        .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button("Dismiss").clicked() {
                            actions.push(ModalAction::DismissImportResult);
                        }
                        if !res.unmatched.is_empty() {
                            let label = if state.show_unmatched {
                                "Hide Unmatched"
                            } else {
                                "Show Unmatched"
                            };
                            if ui.small_button(label).clicked() {
                                state.show_unmatched = !state.show_unmatched;
                            }
                        }
                    });
                });
                if let Some(ref notice) = res.notice {
                    ui.add_space(4.0);
                    ui.label(RichText::new(notice).size(12.0).color(TEXT_SECONDARY));
                }
                if state.show_unmatched && !res.unmatched.is_empty() {
                    ui.add_space(6.0);
                    Frame::new()
                        .fill(Color32::from_rgb(0x0C, 0x0C, 0x0C))
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::same(8))
                        .show(ui, |ui| {
                            ScrollArea::vertical().max_height(160.0).show(ui, |ui| {
                                for item in &res.unmatched {
                                    ui.horizontal(|ui| {
                                        let label = if item.artist.is_empty() {
                                            item.title.clone()
                                        } else {
                                            format!("{} — {}", item.artist, item.title)
                                        };
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&label)
                                                    .size(12.0)
                                                    .color(TEXT_PRIMARY),
                                            )
                                            .truncate(),
                                        );
                                        ui.with_layout(
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                if ui.small_button("Search").clicked() {
                                                    let q = format!("{} {}", item.title, item.artist)
                                                        .trim()
                                                        .to_string();
                                                    actions.push(
                                                        ModalAction::SearchUnmatchedQuery(q),
                                                    );
                                                }
                                            },
                                        );
                                    });
                                }
                            });
                        });
                }
            });
        ui.add_space(10.0);
    }

    // Expandable Spotify / YouTube Link Import Panel
    if state.show_link_panel {
        Frame::new()
            .fill(BG_SURFACE)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(Margin::same(14))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Import from Spotify or YouTube Link")
                            .strong()
                            .size(13.5)
                            .color(SPOTIFY_GREEN_BRIGHT),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button("Close").clicked() {
                            state.show_link_panel = false;
                        }
                    });
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let input_w = (ui.available_width() - 250.0).max(160.0);
                    ui.add_sized(
                        vec2(input_w, 30.0),
                        TextEdit::singleline(&mut state.link_input)
                            .hint_text("Paste open.spotify.com/playlist/... or YouTube playlist link"),
                    );
                    target_combo(ui, "link_target_combo", &mut state.link_target);
                    let import_btn = egui::Button::new(
                        RichText::new("Import")
                            .strong()
                            .size(12.5)
                            .color(BG_PRIMARY),
                    )
                    .fill(SPOTIFY_GREEN)
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(16))
                    .min_size(vec2(76.0, 30.0));
                    if ui
                        .add_enabled(
                            !state.is_importing && !state.link_input.trim().is_empty(),
                            import_btn,
                        )
                        .clicked()
                    {
                        actions.push(ModalAction::StartLinkImport {
                            url: state.link_input.trim().to_string(),
                            target: state.link_target.into(),
                        });
                    }
                });
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Public Spotify links import up to 100 tracks. For 100+ tracks, Private playlists, or Liked Songs, use Import CSV.")
                        .size(11.5)
                        .color(TEXT_SECONDARY),
                );
            });
        ui.add_space(10.0);
    }

    // Expandable Exportify / Standard CSV Import Panel
    if state.show_csv_panel {
        Frame::new()
            .fill(BG_SURFACE)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(Margin::same(14))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Import from CSV (Exportify / Standard CSV)")
                            .strong()
                            .size(13.5)
                            .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button("Close").clicked() {
                            state.show_csv_panel = false;
                        }
                    });
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let pick_btn = egui::Button::new(
                        RichText::new("Choose .CSV File").size(12.5).color(TEXT_PRIMARY),
                    )
                    .fill(BG_SURFACE_ELEVATED)
                    .stroke(Stroke::new(1.0, BORDER_STRONG))
                    .corner_radius(CornerRadius::same(16));
                    if ui.add_enabled(!state.is_importing, pick_btn).clicked() {
                        actions.push(ModalAction::PickCsvFile);
                    }
                    let fname = state
                        .csv_path
                        .as_ref()
                        .and_then(|p| p.file_name())
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| "No file selected".to_string());
                    ui.label(RichText::new(fname).size(12.0).color(if state.csv_path.is_some() {
                        TEXT_PRIMARY
                    } else {
                        TEXT_SECONDARY
                    }));
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    target_combo(ui, "csv_target_combo", &mut state.csv_target);
                    let name_w = (ui.available_width() - 120.0).max(140.0);
                    ui.add_enabled_ui(state.csv_target == ImportTargetChoice::Playlist, |ui| {
                        ui.add_sized(
                            vec2(name_w, 30.0),
                            TextEdit::singleline(&mut state.csv_playlist_name)
                                .hint_text("Playlist name (auto-filled from filename)"),
                        );
                    });
                    let start_btn = egui::Button::new(
                        RichText::new("Start Import")
                            .strong()
                            .size(12.5)
                            .color(BG_PRIMARY),
                    )
                    .fill(TEXT_PRIMARY)
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(16))
                    .min_size(vec2(96.0, 30.0));
                    if ui
                        .add_enabled(!state.is_importing && state.csv_path.is_some(), start_btn)
                        .clicked()
                        && let Some(ref path) = state.csv_path
                    {
                        actions.push(ModalAction::StartCsvImport {
                            path: path.clone(),
                            playlist_name: state.csv_playlist_name.trim().to_string(),
                            target: state.csv_target.into(),
                        });
                    }
                });
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Supports unlimited tracks, Private playlists & Liked Songs exported from Exportify. Re-importing skips duplicates automatically.")
                        .size(11.5)
                        .color(TEXT_SECONDARY),
                );
            });
        ui.add_space(10.0);
    }
}

fn target_combo(ui: &mut egui::Ui, id: &str, choice: &mut ImportTargetChoice) {
    let label = match choice {
        ImportTargetChoice::Playlist => "Save as Playlist",
        ImportTargetChoice::Liked => "Add to Liked Songs",
    };
    egui::ComboBox::from_id_salt(id)
        .selected_text(label)
        .width(142.0)
        .show_ui(ui, |ui| {
            ui.selectable_value(choice, ImportTargetChoice::Playlist, "Save as Playlist");
            ui.selectable_value(choice, ImportTargetChoice::Liked, "Add to Liked Songs");
        });
}

/// Renders the floating "Add to Playlist" modal.
pub fn render_add_to_playlist_modal(
    ctx: &egui::Context,
    state: &mut AddToPlaylistModalState,
    playlists: &[SavedPlaylist],
    actions: &mut Vec<ModalAction>,
) {
    let Some(track) = state.track.clone() else {
        return;
    };
    let mut open = true;
    Window::new("Add to Playlist")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, vec2(0.0, 0.0))
        .fixed_size(vec2(380.0, 340.0))
        .frame(
            Frame::new()
                .fill(BG_SURFACE)
                .stroke(Stroke::new(1.0, BORDER_STRONG))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::same(16)),
        )
        .show(ctx, |ui| {
            ui.label(
                RichText::new(format!("{} — {}", track.title, track.artist))
                    .size(12.5)
                    .color(TEXT_SECONDARY),
            );
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(6.0);

            ScrollArea::vertical().max_height(190.0).show(ui, |ui| {
                if playlists.is_empty() {
                    ui.label(
                        RichText::new("No playlists yet. Create one below.")
                            .size(12.5)
                            .color(TEXT_MUTED),
                    );
                }
                for pl in playlists {
                    let contains = pl.tracks.iter().any(|t| t.id == track.id);
                    ui.horizontal(|ui| {
                        let btn = egui::Button::new(
                            RichText::new(if contains {
                                format!("✓  {}  ({} songs)", pl.name, pl.tracks.len())
                            } else {
                                format!("+  {}  ({} songs)", pl.name, pl.tracks.len())
                            })
                            .size(13.0)
                            .color(if contains { ACCENT_RED } else { TEXT_PRIMARY }),
                        )
                        .fill(if contains {
                            Color32::from_rgb(0x24, 0x0E, 0x13)
                        } else {
                            BG_SURFACE_ELEVATED
                        })
                        .stroke(Stroke::new(
                            1.0,
                            if contains { ACCENT_RED_DIM } else { BORDER_SUBTLE },
                        ))
                        .min_size(vec2(ui.available_width(), 34.0));

                        if ui.add(btn).clicked() {
                            actions.push(ModalAction::ToggleTrackInPlaylist {
                                playlist_id: pl.id.clone(),
                                track: track.clone(),
                            });
                        }
                    });
                    ui.add_space(4.0);
                }
            });

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let w = (ui.available_width() - 110.0).max(120.0);
                ui.add_sized(
                    vec2(w, 30.0),
                    TextEdit::singleline(&mut state.new_playlist_name)
                        .hint_text("Create new playlist..."),
                );
                let create_btn = egui::Button::new(
                    RichText::new("Create & Add")
                        .strong()
                        .size(12.0)
                        .color(BG_PRIMARY),
                )
                .fill(TEXT_PRIMARY)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(15))
                .min_size(vec2(100.0, 30.0));

                if ui
                    .add_enabled(!state.new_playlist_name.trim().is_empty(), create_btn)
                    .clicked()
                {
                    let name = std::mem::take(&mut state.new_playlist_name);
                    actions.push(ModalAction::CreatePlaylistAndAdd {
                        name,
                        track: track.clone(),
                    });
                }
            });
        });

    if !open {
        state.track = None;
    }
}

/// Renders the Settings modal (Native Overlay, Audio Cache, Piped fallback instances, Shortcuts).
pub fn render_settings_modal(
    ctx: &egui::Context,
    state: &mut SettingsModalState,
    actions: &mut Vec<ModalAction>,
) {
    if !state.open {
        return;
    }
    let mut open = state.open;
    Window::new("Settings")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, vec2(0.0, 0.0))
        .fixed_size(vec2(490.0, 520.0))
        .frame(
            Frame::new()
                .fill(BG_SURFACE)
                .stroke(Stroke::new(1.0, BORDER_STRONG))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::same(18)),
        )
        .show(ctx, |ui| {
            ScrollArea::vertical().show(ui, |ui| {
                // 1. Sound Equalizer (3-band Biquad + High-Pass + Soft Anti-Clip)
                ui.label(
                    RichText::new("Sound & Equalizer")
                        .strong()
                        .size(14.0)
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new(state.eq.preset.description())
                        .size(12.0)
                        .color(TEXT_SECONDARY),
                );
                ui.add_space(8.0);

                ui.horizontal_wrapped(|ui| {
                    for preset in EqPreset::ALL {
                        let active = state.eq.preset == preset;
                        let btn = egui::Button::new(
                            RichText::new(preset.label())
                                .size(12.0)
                                .strong()
                                .color(if active { BG_PRIMARY } else { TEXT_PRIMARY }),
                        )
                        .fill(if active {
                            TEXT_PRIMARY
                        } else {
                            BG_SURFACE_ELEVATED
                        })
                        .stroke(Stroke::new(
                            1.0,
                            if active { TEXT_PRIMARY } else { BORDER_SUBTLE },
                        ))
                        .corner_radius(CornerRadius::same(14))
                        .min_size(vec2(64.0, 26.0));
                        if ui.add(btn).clicked() && state.eq.preset != preset {
                            state.eq = if preset == EqPreset::Custom {
                                let mut c = state.eq.clone();
                                c.preset = EqPreset::Custom;
                                c
                            } else {
                                EqConfig::from_preset(preset)
                            };
                            actions.push(ModalAction::UpdateEq(state.eq.clone()));
                        }
                    }
                });

                ui.add_space(8.0);
                let mut eq_changed = false;
                let sliders = [
                    ("Bass (120 Hz)", &mut state.eq.bass_db),
                    ("Mid (1.8 kHz)", &mut state.eq.mid_db),
                    ("Treble (6.5 kHz)", &mut state.eq.treble_db),
                ];
                for (label, val) in sliders {
                    ui.horizontal(|ui| {
                        ui.add_sized(
                            vec2(106.0, 20.0),
                            egui::Label::new(
                                RichText::new(label).size(12.0).color(TEXT_SECONDARY),
                            ),
                        );
                        let resp = sleek_slider(
                            ui,
                            val,
                            EQ_MIN_GAIN_DB..=EQ_MAX_GAIN_DB,
                            210.0,
                            Some(0.5),
                        );
                        ui.label(
                            RichText::new(format!("{:+.1} dB", *val))
                                .monospace()
                                .size(11.5)
                                .color(if val.abs() > 0.05 {
                                    TEXT_PRIMARY
                                } else {
                                    TEXT_MUTED
                                }),
                        );
                        if resp.changed() {
                            state.eq.preset = EqPreset::Custom;
                            eq_changed = true;
                        }
                    });
                }

                ui.add_space(4.0);
                if ui
                    .checkbox(
                        &mut state.eq.anti_clip,
                        "Anti-Clip Soft Limiter (prevents distortion on boosted bands)",
                    )
                    .changed()
                {
                    if state.eq.preset == EqPreset::Off && state.eq.anti_clip {
                        state.eq.preset = EqPreset::Custom;
                    }
                    eq_changed = true;
                }
                if eq_changed {
                    actions.push(ModalAction::UpdateEq(state.eq.clone()));
                }

                ui.add_space(12.0);
                ui.separator();
                ui.add_space(10.0);

                // 2. Windows Direct2D Native Overlay
                ui.label(
                    RichText::new("In-Game / Desktop Native Overlay")
                        .strong()
                        .size(14.0)
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new("Lightweight Windows Direct2D overlay that never steals focus.")
                        .size(12.0)
                        .color(TEXT_SECONDARY),
                );
                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    if ui
                        .checkbox(&mut state.overlay_enabled, "Enable Native Overlay")
                        .changed()
                    {
                        actions.push(ModalAction::ApplyOverlaySettings {
                            enabled: state.overlay_enabled,
                            shortcut: state.overlay_shortcut_input.clone(),
                        });
                    }
                });

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Overlay Shortcut").size(12.5).color(TEXT_SECONDARY));
                    ui.add_sized(
                        vec2(140.0, 26.0),
                        TextEdit::singleline(&mut state.overlay_shortcut_input),
                    );
                    if ui.button("Apply").clicked() {
                        actions.push(ModalAction::ApplyOverlaySettings {
                            enabled: state.overlay_enabled,
                            shortcut: state.overlay_shortcut_input.clone(),
                        });
                    }
                    if ui.button("Reset").clicked() {
                        state.overlay_shortcut_input = DEFAULT_OVERLAY_SHORTCUT.to_string();
                        actions.push(ModalAction::ApplyOverlaySettings {
                            enabled: state.overlay_enabled,
                            shortcut: state.overlay_shortcut_input.clone(),
                        });
                    }
                });
                if let Some(ref fb) = state.shortcut_feedback {
                    match fb {
                        Ok(msg) => {
                            ui.label(RichText::new(msg).size(11.5).color(SPOTIFY_GREEN_BRIGHT));
                        }
                        Err(err) => {
                            ui.label(RichText::new(err).size(11.5).color(ERROR_TEXT));
                        }
                    }
                }

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Overlay Opacity").size(12.5).color(TEXT_SECONDARY));
                    let mut op = state.overlay_opacity as f32;
                    let resp = sleek_slider(
                        ui,
                        &mut op,
                        (MIN_OVERLAY_OPACITY as f32)..=(MAX_OVERLAY_OPACITY as f32),
                        160.0,
                        Some(1.0),
                    );
                    ui.label(
                        RichText::new(format!("{}%", op.round() as u8))
                            .monospace()
                            .size(12.0)
                            .color(TEXT_PRIMARY),
                    );
                    if resp.changed() {
                        state.overlay_opacity = op.round() as u8;
                        actions.push(ModalAction::SetOverlayOpacity(state.overlay_opacity));
                    }
                });

                ui.add_space(12.0);
                ui.separator();
                ui.add_space(10.0);

                // 3. Rolling Audio Cache (200 MB / 500 MB / 1 GB selector, placed above App Updates)
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("Rolling Audio Cache")
                                .strong()
                                .size(13.5)
                                .color(TEXT_PRIMARY),
                        );
                        ui.label(
                            RichText::new(&state.cache_summary)
                                .size(12.0)
                                .color(TEXT_SECONDARY),
                        );
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Clear Cache").clicked() {
                            actions.push(ModalAction::ClearAudioCache);
                        }
                    });
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Cache Limit")
                            .size(12.0)
                            .color(TEXT_SECONDARY),
                    );
                    ui.add_space(6.0);
                    for &preset_mb in CACHE_LIMIT_PRESETS_MB {
                        let active = state.cache_limit_mb == preset_mb;
                        let label = if preset_mb >= 1024 {
                            format!("{} GB", preset_mb / 1024)
                        } else {
                            format!("{preset_mb} MB")
                        };
                        let btn = egui::Button::new(
                            RichText::new(label)
                                .size(11.5)
                                .strong()
                                .color(if active { BG_PRIMARY } else { TEXT_PRIMARY }),
                        )
                        .fill(if active {
                            TEXT_PRIMARY
                        } else {
                            BG_SURFACE_ELEVATED
                        })
                        .stroke(Stroke::new(
                            1.0,
                            if active { TEXT_PRIMARY } else { BORDER_SUBTLE },
                        ))
                        .corner_radius(CornerRadius::same(13))
                        .min_size(vec2(64.0, 24.0));
                        if ui.add(btn).clicked() && state.cache_limit_mb != preset_mb {
                            state.cache_limit_mb = preset_mb;
                            actions.push(ModalAction::SetCacheLimitMb(preset_mb));
                        }
                    }
                });
                ui.label(
                    RichText::new("Caches normal songs on disk for instant 0-network replays (skips podcasts & long tracks).")
                        .size(11.0)
                        .color(TEXT_MUTED),
                );

                ui.add_space(12.0);
                ui.separator();
                ui.add_space(10.0);

                // 4. Native App Updates (GitHub Releases — positioned right below Rolling Audio Cache)
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "App Updates  •  v{}",
                                env!("CARGO_PKG_VERSION")
                            ))
                            .strong()
                            .size(13.5)
                            .color(TEXT_PRIMARY),
                        );
                        let subtitle = if state.update_checking {
                            "Checking GitHub Releases...".to_string()
                        } else if let Some(ref info) = state.update_info {
                            if info.has_update {
                                format!("New version available: v{}", info.latest_version)
                            } else {
                                format!("Up to date (latest: v{})", info.latest_version)
                            }
                        } else {
                            "Check GitHub Releases for Windows updates.".to_string()
                        };
                        let col = if state.update_info.as_ref().is_some_and(|i| i.has_update) {
                            SPOTIFY_GREEN_BRIGHT
                        } else {
                            TEXT_SECONDARY
                        };
                        ui.label(RichText::new(subtitle).size(12.0).color(col));
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add_enabled(
                                !state.update_checking && !state.update_downloading,
                                egui::Button::new("Check for Updates"),
                            )
                            .clicked()
                        {
                            actions.push(ModalAction::CheckForUpdates);
                        }
                    });
                });

                if let Some(ref err) = state.update_error {
                    ui.add_space(4.0);
                    ui.label(RichText::new(err).size(11.5).color(ERROR_TEXT));
                }
                if let Some(ref msg) = state.update_status_msg {
                    ui.add_space(4.0);
                    ui.label(RichText::new(msg).size(11.5).color(SPOTIFY_GREEN_BRIGHT));
                }
                if state.update_downloading
                    && let Some(ref prog) = state.update_progress
                {
                    ui.add_space(6.0);
                    let frac = (prog.percent as f32 / 100.0).clamp(0.0, 1.0);
                    let (bar_rect, _) = ui.allocate_exact_size(
                        vec2(ui.available_width(), 6.0),
                        egui::Sense::hover(),
                    );
                    ui.painter().rect_filled(
                        bar_rect,
                        CornerRadius::same(3),
                        BG_SURFACE_ELEVATED,
                    );
                    ui.painter().rect_filled(
                        egui::Rect::from_min_size(
                            bar_rect.min,
                            vec2(bar_rect.width() * frac, bar_rect.height()),
                        ),
                        CornerRadius::same(3),
                        ACCENT_RED,
                    );
                    let dl_mb = prog.downloaded_bytes as f64 / (1024.0 * 1024.0);
                    let tot_mb = prog.total_bytes as f64 / (1024.0 * 1024.0);
                    ui.label(
                        RichText::new(format!(
                            "Downloading update... {}% ({dl_mb:.1} / {tot_mb:.1} MB)",
                            prog.percent
                        ))
                        .size(11.5)
                        .color(TEXT_SECONDARY),
                    );
                } else if let Some(ref info) = state.update_info.clone()
                    && info.has_update
                {
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if let Some(ref dl_url) = info.download_url {
                            let dl_btn = egui::Button::new(
                                RichText::new("Download & Install")
                                    .strong()
                                    .size(12.0)
                                    .color(Color32::WHITE),
                            )
                            .fill(ACCENT_RED)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(14));
                            if ui.add(dl_btn).clicked() {
                                actions.push(ModalAction::DownloadAndInstallUpdate {
                                    url: dl_url.clone(),
                                    asset_name: info.asset_name.clone(),
                                });
                            }
                        }
                        if !info.release_url.is_empty()
                            && ui.button("Open Release Page").clicked()
                        {
                            actions.push(ModalAction::OpenExternalUrl(info.release_url.clone()));
                        }
                    });
                    if !info.notes.trim().is_empty() {
                        ui.add_space(4.0);
                        Frame::new()
                            .fill(ACCENT_RED_SOFT)
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::same(8))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                let preview: String = info.notes.chars().take(240).collect();
                                ui.label(RichText::new(preview).size(11.5).color(TEXT_SECONDARY));
                            });
                    }
                }

                ui.add_space(12.0);
                ui.separator();
                ui.add_space(10.0);

                // 5. Advanced: Shortcuts & Piped Fallback
                let adv_label = if state.show_advanced {
                    "▾  Advanced · Piped Fallback & Shortcuts"
                } else {
                    "▸  Advanced · Piped Fallback & Shortcuts"
                };
                if ui
                    .add(
                        egui::Button::new(RichText::new(adv_label).size(12.5).color(TEXT_PRIMARY))
                            .fill(BG_SURFACE_HOVER)
                            .stroke(Stroke::NONE),
                    )
                    .clicked()
                {
                    state.show_advanced = !state.show_advanced;
                }

                if state.show_advanced {
                    ui.add_space(8.0);
                    ui.label(RichText::new("Keyboard Shortcuts").strong().size(12.5));
                    ui.label(
                        RichText::new("In-app: Space (Play/Pause), Ctrl+K (Search), M (Mute)\nGlobal: Media Keys (Play/Pause, Next, Prev, Stop) & Overlay Shortcut")
                            .size(11.5)
                            .color(TEXT_SECONDARY),
                    );
                    ui.add_space(8.0);
                    ui.label(RichText::new("Piped Fallback Instances (one per line)").strong().size(12.5));
                    ui.add(
                        TextEdit::multiline(&mut state.piped_instances_text)
                            .desired_rows(4)
                            .desired_width(f32::INFINITY),
                    );
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if ui.button("Save Instances").clicked() {
                            actions.push(ModalAction::SavePipedInstances(
                                state.piped_instances_text.clone(),
                            ));
                        }
                        if let Some(ref fb) = state.piped_feedback {
                            match fb {
                                Ok(m) => {
                                    ui.label(RichText::new(m).size(11.5).color(SPOTIFY_GREEN_BRIGHT));
                                }
                                Err(e) => {
                                    ui.label(RichText::new(e).size(11.5).color(ERROR_TEXT));
                                }
                            }
                        }
                    });
                }
            });
        });
    state.open = open;
}
