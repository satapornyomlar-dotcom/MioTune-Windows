//! Threaded streaming audio playback engine with generation-guarded track switching,
//! responsive HTTP Range seeking, bitrate switching, and WASAPI device hot-swap recovery.

use crate::audio::decoder::{AudioDecoderSession, DecodedPacket, DecoderError};
use crate::audio::dsp::{AudioProcessor, DspPipeline};
use crate::audio::http_source::{HttpMediaSource, RefreshedStream, StreamCancel, UrlRefreshFn};
use crate::audio::output::{OutputControl, WasapiOutput};
use crate::audio::resampler::StreamingResampler;
use crate::core::cache::RollingCache;
use crate::core::{BitrateQuality, CompositeProvider, MusicProvider, StreamSelection, Track};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::runtime::Handle;

const DEVICE_POLL_INTERVAL: Duration = Duration::from_millis(600);
const DEVICE_RETRY_INTERVAL: Duration = Duration::from_millis(500);
const HEARTBEAT_STALL_TIMEOUT: Duration = Duration::from_millis(1500);

/// High-level playback state presented to the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaybackStatus {
    Idle,
    Loading,
    Playing,
    Paused,
    ReconnectingDevice,
    Ended,
    Error(String),
}

/// Immutable snapshot of current playback state for UI rendering.
#[derive(Debug, Clone)]
pub struct PlaybackSnapshot {
    pub status: PlaybackStatus,
    pub track: Option<Track>,
    pub position_secs: f64,
    pub duration_secs: f64,
    pub volume: f32,
    pub bitrate: BitrateQuality,
    pub stream_label: String,
    pub output_device: String,
    pub is_seekable: bool,
}

impl Default for PlaybackSnapshot {
    fn default() -> Self {
        Self {
            status: PlaybackStatus::Idle,
            track: None,
            position_secs: 0.0,
            duration_secs: 0.0,
            volume: 0.8,
            bitrate: BitrateQuality::Normal,
            stream_label: String::new(),
            output_device: String::new(),
            is_seekable: false,
        }
    }
}

struct SharedMeta {
    status: PlaybackStatus,
    track: Option<Track>,
    duration_secs: f64,
    bitrate: BitrateQuality,
    stream_label: String,
    output_device: String,
    is_seekable: bool,
    /// Pending seek requested while a stream was still resolving/opening.
    pending_seek: Option<(u64, f64)>,
}

struct PositionClock {
    /// Seqlock counter: odd while updating `(base_pos_bits, played_frames)` together so
    /// concurrent UI `snapshot()` reads never observe a transient post-seek/pre-reset jump.
    seq: AtomicU64,
    /// Base track position in seconds (`f64::to_bits`) at `played_frames == 0`.
    base_pos_bits: AtomicU64,
    /// Output device sample rate in Hz used to convert `played_frames` to elapsed seconds.
    device_rate: AtomicU32,
}

impl PositionClock {
    fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            base_pos_bits: AtomicU64::new(0.0f64.to_bits()),
            device_rate: AtomicU32::new(48_000),
        }
    }

    fn set_base(&self, secs: f64, control: &OutputControl) {
        self.seq.fetch_add(1, Ordering::Release);
        self.base_pos_bits
            .store(secs.max(0.0).to_bits(), Ordering::Release);
        control.played_frames.store(0, Ordering::Release);
        self.seq.fetch_add(1, Ordering::Release);
    }

    fn set_device_rate(&self, rate: u32) {
        self.device_rate.store(rate.max(8_000), Ordering::Release);
    }

    fn current_secs(&self, control: &OutputControl) -> f64 {
        for _ in 0..8 {
            let s1 = self.seq.load(Ordering::Acquire);
            if s1 & 1 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let base = f64::from_bits(self.base_pos_bits.load(Ordering::Acquire));
            let frames = control.played_frames.load(Ordering::Acquire);
            let rate = self.device_rate.load(Ordering::Acquire).max(8_000) as f64;
            let s2 = self.seq.load(Ordering::Acquire);
            if s1 == s2 {
                return (base + (frames as f64 / rate)).max(0.0);
            }
        }
        let base = f64::from_bits(self.base_pos_bits.load(Ordering::Acquire));
        let frames = control.played_frames.load(Ordering::Relaxed);
        let rate = self.device_rate.load(Ordering::Acquire).max(8_000) as f64;
        (base + (frames as f64 / rate)).max(0.0)
    }
}

type RepaintCallbackSlot = Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>;
type TrackEndedCallbackSlot = Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>;

const MAX_STREAM_RECOVERIES: u8 = 2;

enum WorkerCmd {
    CancelForGeneration(u64),
    OpenStream {
        generation: u64,
        selection: Box<StreamSelection>,
        quality: BitrateQuality,
        cancel: Arc<StreamCancel>,
        start_pos_secs: f64,
        auto_play: bool,
        recovery_attempt: u8,
    },
    OpenCachedFile {
        generation: u64,
        track: Box<Track>,
        quality: BitrateQuality,
        path: std::path::PathBuf,
        mime_type: String,
        start_pos_secs: f64,
        auto_play: bool,
    },
    Play,
    Pause,
    TogglePlayPause,
    Seek {
        generation: u64,
        target_secs: f64,
    },
    Stop {
        generation: u64,
    },
    AddProcessor(Box<dyn AudioProcessor>),
    Shutdown,
}

/// Resolves the effective streaming bitrate for `track`:
/// Podcasts automatically stream at [`BitrateQuality::Low`] (~48–64k) to save bandwidth,
/// while regular music & live tracks honor the user's preferred bitrate.
pub fn resolve_effective_bitrate(user_pref: BitrateQuality, track: &Track) -> BitrateQuality {
    if track.media_type.as_deref() == Some("podcast") {
        BitrateQuality::Low
    } else {
        user_pref
    }
}

/// Pure-Rust streaming audio engine controller.
///
/// Safe to hold in the UI struct; all network I/O, Symphonia decoding, resampling, DSP,
/// and WASAPI device recovery run off the UI thread.
pub struct AudioEngine {
    rt: Handle,
    provider: Arc<CompositeProvider>,
    cache: Option<Arc<RollingCache>>,
    generation: Arc<AtomicU64>,
    control: Arc<OutputControl>,
    clock: Arc<PositionClock>,
    meta: Arc<Mutex<SharedMeta>>,
    active_cancel: Arc<Mutex<Option<Arc<StreamCancel>>>>,
    cmd_tx: mpsc::Sender<WorkerCmd>,
    repaint_cb: RepaintCallbackSlot,
    on_ended_cb: TrackEndedCallbackSlot,
    worker: Option<JoinHandle<()>>,
}

impl AudioEngine {
    pub fn new(rt: Handle, provider: Arc<CompositeProvider>) -> Self {
        Self::with_cache(rt, provider, None)
    }

    pub fn with_cache(
        rt: Handle,
        provider: Arc<CompositeProvider>,
        cache: Option<Arc<RollingCache>>,
    ) -> Self {
        let generation = Arc::new(AtomicU64::new(0));
        let control = OutputControl::new(0.8);
        let clock = Arc::new(PositionClock::new());
        let meta = Arc::new(Mutex::new(SharedMeta {
            status: PlaybackStatus::Idle,
            track: None,
            duration_secs: 0.0,
            bitrate: BitrateQuality::Normal,
            stream_label: String::new(),
            output_device: String::new(),
            is_seekable: false,
            pending_seek: None,
        }));
        let active_cancel: Arc<Mutex<Option<Arc<StreamCancel>>>> = Arc::new(Mutex::new(None));
        let repaint_cb: RepaintCallbackSlot = Arc::new(Mutex::new(None));
        let on_ended_cb: TrackEndedCallbackSlot = Arc::new(Mutex::new(None));

        let (cmd_tx, cmd_rx) = mpsc::channel();

        let worker_ctx = WorkerContext {
            rt: rt.clone(),
            provider: Arc::clone(&provider),
            cache: cache.clone(),
            generation: Arc::clone(&generation),
            control: Arc::clone(&control),
            clock: Arc::clone(&clock),
            meta: Arc::clone(&meta),
            active_cancel: Arc::clone(&active_cancel),
            repaint_cb: Arc::clone(&repaint_cb),
            on_ended_cb: Arc::clone(&on_ended_cb),
            cmd_tx: cmd_tx.clone(),
            cmd_rx,
        };

        let worker = std::thread::Builder::new()
            .name("miotune-audio".to_string())
            .spawn(move || worker_ctx.run())
            .expect("failed to spawn MioTune audio worker thread");

        Self {
            rt,
            provider,
            cache,
            generation,
            control,
            clock,
            meta,
            active_cancel,
            cmd_tx,
            repaint_cb,
            on_ended_cb,
            worker: Some(worker),
        }
    }

    /// Registers a wake callback (e.g. `egui::Context::request_repaint`) invoked on state changes.
    pub fn set_repaint_callback(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        if let Ok(mut guard) = self.repaint_cb.lock() {
            *guard = Some(cb);
        }
    }

    /// Registers a callback invoked immediately when the current track finishes playing naturally.
    /// Runs even when the main window is hidden in the System Tray so queue auto-advance always works.
    pub fn set_on_ended_callback(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        if let Ok(mut guard) = self.on_ended_cb.lock() {
            *guard = Some(cb);
        }
    }

    /// Appends a stateful DSP processor (such as Phase 3's Biquad EQ) to the live audio pipeline.
    pub fn add_dsp_processor(&self, processor: Box<dyn AudioProcessor>) {
        let _ = self.cmd_tx.send(WorkerCmd::AddProcessor(processor));
    }

    /// Starts streaming and playing `track` from the beginning using the current engine bitrate.
    /// Immediately cancels any previous in-flight resolution or HTTP read (prevents rapid double-click races).
    pub fn play_track(&self, track: Track) {
        let bitrate = self
            .meta
            .lock()
            .map(|m| m.bitrate)
            .unwrap_or(BitrateQuality::Normal);
        self.start_track_load(track, bitrate, 0.0, true);
    }

    /// Starts streaming and playing `track` using an explicit `quality` (e.g. Podcast auto-Low
    /// bitrate while restoring the user's preferred bitrate for normal music tracks).
    pub fn play_track_with_bitrate(&self, track: Track, quality: BitrateQuality) {
        self.play_track_at(track, quality, 0.0, true);
    }

    /// Starts streaming `track` at a specific `start_pos_secs` (used when resuming a persisted session).
    pub fn play_track_at(
        &self,
        track: Track,
        quality: BitrateQuality,
        start_pos_secs: f64,
        auto_play: bool,
    ) {
        if let Ok(mut m) = self.meta.lock() {
            m.bitrate = quality;
        }
        self.start_track_load(track, quality, start_pos_secs.max(0.0), auto_play);
    }

    /// Restores UI & Overlay display state for a saved session track in `Paused` state without
    /// hitting the network until the user actually clicks Play.
    pub fn restore_paused_state(
        &self,
        track: Track,
        position_secs: f64,
        bitrate: BitrateQuality,
    ) {
        let dur = track.duration_secs.max(0) as f64;
        let clamped_pos = if dur > 0.0 {
            position_secs.clamp(0.0, dur)
        } else {
            position_secs.max(0.0)
        };
        self.control.is_playing.store(false, Ordering::Release);
        self.clock.set_base(clamped_pos, &self.control);
        if let Ok(mut m) = self.meta.lock() {
            m.status = PlaybackStatus::Paused;
            m.track = Some(track);
            m.duration_secs = dur;
            m.bitrate = bitrate;
            m.is_seekable = dur > 0.0;
            m.stream_label = "Paused • Press Play to resume".to_string();
        }
        notify_repaint(&self.repaint_cb);
    }

    pub fn play(&self) {
        let _ = self.cmd_tx.send(WorkerCmd::Play);
    }

    pub fn pause(&self) {
        self.control.is_playing.store(false, Ordering::Release);
        let _ = self.cmd_tx.send(WorkerCmd::Pause);
        notify_repaint(&self.repaint_cb);
    }

    pub fn toggle_play_pause(&self) {
        let _ = self.cmd_tx.send(WorkerCmd::TogglePlayPause);
    }

    pub fn stop(&self) {
        let generation = self.bump_generation_and_cancel();
        self.control.is_playing.store(false, Ordering::Release);
        self.clock.set_base(0.0, &self.control);
        if let Ok(mut m) = self.meta.lock() {
            m.status = PlaybackStatus::Idle;
            m.pending_seek = None;
            m.stream_label.clear();
            m.is_seekable = false;
        }
        let _ = self.cmd_tx.send(WorkerCmd::Stop { generation });
        notify_repaint(&self.repaint_cb);
    }

    /// Seeks to `target_secs` cleanly (works during playback, pause, or even while still loading).
    pub fn seek(&self, target_secs: f64) {
        if !target_secs.is_finite() {
            return;
        }
        let generation = self.generation.load(Ordering::Acquire);
        let (clamped, is_loading) = if let Ok(mut m) = self.meta.lock() {
            let max_dur = m.duration_secs.max(0.0);
            let target = if max_dur > 0.0 {
                target_secs.clamp(0.0, max_dur)
            } else {
                target_secs.max(0.0)
            };
            // Optimistically update the playback clock immediately so the seek bar stays where
            // the user dropped it instead of snapping back while the worker fetches Range chunks.
            self.clock.set_base(target, &self.control);
            let loading = matches!(m.status, PlaybackStatus::Loading);
            if loading {
                m.pending_seek = Some((generation, target));
            }
            (target, loading)
        } else {
            let target = target_secs.max(0.0);
            self.clock.set_base(target, &self.control);
            (target, false)
        };

        // While Loading, `OpenStream` / `OpenCachedFile` will consume `m.pending_seek` directly.
        // Avoid queueing a duplicate `WorkerCmd::Seek` that would trigger a second seek right after open.
        if !is_loading {
            let _ = self.cmd_tx.send(WorkerCmd::Seek {
                generation,
                target_secs: clamped,
            });
        }
        notify_repaint(&self.repaint_cb);
    }

    /// Sets linear output volume in `[0.0, 1.0]`. Applied smoothly with zero locking on the audio thread.
    pub fn set_volume(&self, volume: f32) {
        self.control.set_volume(volume);
    }

    pub fn volume(&self) -> f32 {
        self.control.volume()
    }

    /// Switches between `BitrateQuality::Low` (~48-64k) and `BitrateQuality::Normal` (~128k).
    /// If a track is active, transparently reloads at the new bitrate from the current timestamp.
    pub fn set_bitrate(&self, quality: BitrateQuality) {
        let reload_info = {
            let Ok(mut m) = self.meta.lock() else {
                return;
            };
            if m.bitrate == quality {
                return;
            }
            m.bitrate = quality;
            let resume_pos = if matches!(m.status, PlaybackStatus::Ended) {
                0.0
            } else {
                self.clock.current_secs(&self.control)
            };
            let auto_play = matches!(
                m.status,
                PlaybackStatus::Playing
                    | PlaybackStatus::Loading
                    | PlaybackStatus::ReconnectingDevice
            );
            let should_reload = !matches!(m.status, PlaybackStatus::Idle);
            if should_reload {
                m.track.clone().map(|t| (t, resume_pos, auto_play))
            } else {
                None
            }
        };

        if let Some((track, resume_pos, auto_play)) = reload_info {
            self.start_track_load(track, quality, resume_pos, auto_play);
        } else {
            notify_repaint(&self.repaint_cb);
        }
    }

    pub fn bitrate(&self) -> BitrateQuality {
        self.meta
            .lock()
            .map(|m| m.bitrate)
            .unwrap_or(BitrateQuality::Normal)
    }

    /// Returns a consistent snapshot of playback status, metadata, and live clock position.
    pub fn snapshot(&self) -> PlaybackSnapshot {
        let live_pos = self.clock.current_secs(&self.control);
        let volume = self.control.volume();
        let Ok(m) = self.meta.lock() else {
            return PlaybackSnapshot {
                volume,
                ..Default::default()
            };
        };

        let position_secs = if m.duration_secs > 0.0 {
            live_pos.clamp(0.0, m.duration_secs)
        } else {
            live_pos.max(0.0)
        };

        PlaybackSnapshot {
            status: m.status.clone(),
            track: m.track.clone(),
            position_secs,
            duration_secs: m.duration_secs,
            volume,
            bitrate: m.bitrate,
            stream_label: m.stream_label.clone(),
            output_device: m.output_device.clone(),
            is_seekable: m.is_seekable,
        }
    }

    fn bump_generation_and_cancel(&self) -> u64 {
        let next_gen = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        if let Ok(mut guard) = self.active_cancel.lock()
            && let Some(prev) = guard.take() {
                prev.cancel();
            }
        next_gen
    }

    fn start_track_load(
        &self,
        track: Track,
        quality: BitrateQuality,
        start_pos_secs: f64,
        auto_play: bool,
    ) {
        let next_gen = self.bump_generation_and_cancel();
        let cancel = StreamCancel::new();
        if let Ok(mut guard) = self.active_cancel.lock() {
            *guard = Some(Arc::clone(&cancel));
        }

        // Pause output immediately while switching tracks so old audio stops right away.
        self.control.is_playing.store(false, Ordering::Release);
        self.clock.set_base(start_pos_secs, &self.control);

        if let Ok(mut m) = self.meta.lock() {
            m.status = PlaybackStatus::Loading;
            m.duration_secs = (track.duration_secs.max(0)) as f64;
            m.track = Some(track.clone());
            m.stream_label = format!("Resolving {}...", quality.display_label());
            m.is_seekable = false;
            m.pending_seek = if start_pos_secs > 0.0 {
                Some((next_gen, start_pos_secs))
            } else {
                None
            };
        }

        let _ = self.cmd_tx.send(WorkerCmd::CancelForGeneration(next_gen));
        notify_repaint(&self.repaint_cb);

        // Fast 0-network path: if this track + bitrate is already in RollingCache on disk,
        // play straight from std::fs::File with instant seek and 0 extra RAM!
        if let Some(ref cache) = self.cache
            && let Some((cached_path, mime_type)) = cache.cached_audio_file(&track.id, quality)
        {
            let _ = self.cmd_tx.send(WorkerCmd::OpenCachedFile {
                generation: next_gen,
                track: Box::new(track),
                quality,
                path: cached_path,
                mime_type,
                start_pos_secs,
                auto_play,
            });
            return;
        }

        let provider = Arc::clone(&self.provider);
        let generation_ref = Arc::clone(&self.generation);
        let meta_ref = Arc::clone(&self.meta);
        let repaint_ref = Arc::clone(&self.repaint_cb);
        let cmd_tx = self.cmd_tx.clone();
        let video_id = track.id.clone();
        let track_fallback = track;

        self.rt.spawn(async move {
            let resolved = tokio::select! {
                biased;
                _ = cancel.wait_cancelled() => return,
                res = provider.get_audio_stream(&video_id, quality) => res,
            };

            if generation_ref.load(Ordering::Acquire) != next_gen || cancel.is_cancelled() {
                return;
            }

            match resolved {
                Ok(mut selection) => {
                    // Preserve original search metadata if stream response returned sparse fields
                    if selection.track.thumbnail.is_empty() {
                        selection.track.thumbnail = track_fallback.thumbnail;
                    }
                    if selection.track.duration_secs <= 0 && track_fallback.duration_secs > 0 {
                        selection.track.duration_secs = track_fallback.duration_secs;
                    }
                    if selection.track.artist == "Unknown Artist"
                        && !track_fallback.artist.is_empty()
                    {
                        selection.track.artist = track_fallback.artist;
                    }
                    if selection.track.media_type.is_none() {
                        selection.track.media_type = track_fallback.media_type;
                    }
                    let _ = cmd_tx.send(WorkerCmd::OpenStream {
                        generation: next_gen,
                        selection: Box::new(selection),
                        quality,
                        cancel,
                        start_pos_secs,
                        auto_play,
                        recovery_attempt: 0,
                    });
                }
                Err(err) => {
                    if generation_ref.load(Ordering::Acquire) == next_gen {
                        if let Ok(mut m) = meta_ref.lock() {
                            m.status = PlaybackStatus::Error(err.to_string());
                            m.stream_label.clear();
                        }
                        notify_repaint(&repaint_ref);
                    }
                }
            }
        });
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.bump_generation_and_cancel();
        self.control.is_playing.store(false, Ordering::Release);
        let _ = self.cmd_tx.send(WorkerCmd::Shutdown);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

struct WorkerContext {
    rt: Handle,
    provider: Arc<CompositeProvider>,
    cache: Option<Arc<RollingCache>>,
    generation: Arc<AtomicU64>,
    control: Arc<OutputControl>,
    clock: Arc<PositionClock>,
    meta: Arc<Mutex<SharedMeta>>,
    active_cancel: Arc<Mutex<Option<Arc<StreamCancel>>>>,
    repaint_cb: RepaintCallbackSlot,
    on_ended_cb: TrackEndedCallbackSlot,
    cmd_tx: mpsc::Sender<WorkerCmd>,
    cmd_rx: mpsc::Receiver<WorkerCmd>,
}

struct ActiveTrack {
    generation: u64,
    track: Track,
    quality: BitrateQuality,
    recovery_attempt: u8,
    /// Tracks the latest InnerTube `visitorData` token associated with this stream so
    /// 403 recovery performs CAS rotation against the exact token that failed.
    visitor_data: Arc<Mutex<Option<String>>>,
    decoder: AudioDecoderSession,
    resampler: StreamingResampler,
    decoded_stereo: Vec<f32>,
    resampled_stereo: Vec<f32>,
    resampled_offset: usize,
    eof_reached: bool,
    desired_playing: bool,
    /// Preserved exact playback position when waiting for a disconnected WASAPI device to return.
    pending_recovery_pos: Option<f64>,
    /// Flush sequence that the WASAPI callback must complete before pushing fresh post-seek PCM.
    pending_flush_target: Option<u64>,
}

impl WorkerContext {
    fn run(self) {
        // Open WASAPI lazily on first playback (saves ~4-6 MB RAM & threads while Idle).
        let mut output: Option<WasapiOutput> = None;
        let mut dsp = DspPipeline::new(48_000, 2);

        let mut active: Option<ActiveTrack> = None;
        let mut last_device_poll = Instant::now();
        let mut last_device_retry = Instant::now() - DEVICE_RETRY_INTERVAL;
        let mut last_heartbeat: u64 = 0;
        let mut last_heartbeat_at = Instant::now();

        loop {
            // Determine how long we can sleep waiting for commands.
            let wait_timeout = match &active {
                None => Duration::from_millis(50),
                Some(tr) if !tr.desired_playing || tr.eof_reached => Duration::from_millis(25),
                Some(_) if output.is_none() => Duration::from_millis(50),
                Some(_) => Duration::ZERO,
            };

            let first_cmd = if wait_timeout.is_zero() {
                self.cmd_rx.try_recv().ok()
            } else {
                self.cmd_rx.recv_timeout(wait_timeout).ok()
            };

            // Drain all queued commands, coalescing consecutive seeks so scrubbing stays instant.
            let mut cmds = Vec::new();
            if let Some(c) = first_cmd {
                cmds.push(c);
            }
            while let Ok(c) = self.cmd_rx.try_recv() {
                cmds.push(c);
            }

            let mut shutdown = false;
            let mut coalesced_seek: Option<(u64, f64)> = None;

            for cmd in cmds {
                match cmd {
                    WorkerCmd::Shutdown => {
                        shutdown = true;
                        break;
                    }
                    WorkerCmd::Seek {
                        generation,
                        target_secs,
                    } => {
                        coalesced_seek = Some((generation, target_secs));
                    }
                    other => {
                        // Apply any pending seek before processing a subsequent play/pause/stop command
                        if let Some((s_gen, s_target)) = coalesced_seek.take() {
                            self.handle_seek(&mut active, &mut output, &mut dsp, s_gen, s_target);
                        }
                        self.handle_command(
                            other,
                            &mut active,
                            &mut output,
                            &mut dsp,
                            &mut last_heartbeat,
                            &mut last_heartbeat_at,
                        );
                    }
                }
            }

            if shutdown {
                self.control.is_playing.store(false, Ordering::Release);
                drop(active);
                drop(output);
                break;
            }

            if let Some((s_gen, s_target)) = coalesced_seek.take() {
                self.handle_seek(&mut active, &mut output, &mut dsp, s_gen, s_target);
            }

            // Detect device disconnect / default device hot-swap / callback stall & recover seamlessly
            self.check_and_recover_device(
                &mut active,
                &mut output,
                &mut dsp,
                &mut last_device_poll,
                &mut last_device_retry,
                &mut last_heartbeat,
                &mut last_heartbeat_at,
            );

            // Feed the WASAPI ring buffer while playing
            if let (Some(tr), Some(out)) = (active.as_mut(), output.as_mut()) {
                if tr.generation != self.generation.load(Ordering::Acquire) {
                    active = None;
                    continue;
                }

                // Check if track has naturally finished draining its tail from the ring buffer
                if tr.eof_reached {
                    if self.control.playback_drained.load(Ordering::Acquire) {
                        tr.desired_playing = false;
                        self.control.is_playing.store(false, Ordering::Release);
                        let end_dur = tr.decoder.duration_secs().unwrap_or_else(|| {
                            self.meta.lock().map(|m| m.duration_secs).unwrap_or(0.0)
                        });
                        if end_dur > 0.0 {
                            self.clock.set_base(end_dur, &self.control);
                        }
                        let mut transitioned_ended = false;
                        if let Ok(mut m) = self.meta.lock()
                            && m.status != PlaybackStatus::Ended
                        {
                            m.status = PlaybackStatus::Ended;
                            transitioned_ended = true;
                        }
                        if transitioned_ended {
                            notify_repaint(&self.repaint_cb);
                            notify_repaint(&self.on_ended_cb);
                        }
                    }
                    continue;
                }

                if !tr.desired_playing {
                    continue;
                }

                // Wait for any pending pre-seek ring flush to be observed by the WASAPI callback
                // before pushing fresh post-seek PCM (prevents slow Bluetooth periods > 25 ms from
                // wiping newly pushed audio).
                if let Some(target_flush) = tr.pending_flush_target {
                    if self.control.is_flushed(target_flush) {
                        tr.pending_flush_target = None;
                    } else {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                }

                // 1. Push any leftover resampled stereo frames first
                if tr.resampled_offset < tr.resampled_stereo.len() {
                    let pushed = push_stereo_to_ring(
                        &mut out.producer,
                        &tr.resampled_stereo[tr.resampled_offset..],
                    );
                    tr.resampled_offset += pushed;
                    if tr.resampled_offset < tr.resampled_stereo.len() {
                        // Ring buffer is full -> yield briefly without spinning CPU
                        std::thread::sleep(Duration::from_millis(8));
                        continue;
                    }
                    tr.resampled_stereo.clear();
                    tr.resampled_offset = 0;
                }

                // Only decode more packets when the ring buffer has room for at least ~2048 stereo samples (~21 ms)
                if out.producer.slots() < 4096 {
                    std::thread::sleep(Duration::from_millis(8));
                    continue;
                }

                // 2. Decode next packet from streaming HTTP source
                tr.decoded_stereo.clear();
                match tr.decoder.decode_next_stereo(&mut tr.decoded_stereo) {
                    Ok(DecodedPacket::Frames { sample_rate, .. }) => {
                        if sample_rate != tr.resampler.src_rate()
                            || out.sample_rate != tr.resampler.dst_rate()
                        {
                            tr.resampler.reconfigure(sample_rate, out.sample_rate);
                        }
                        tr.resampled_stereo.clear();
                        tr.resampled_offset = 0;
                        tr.resampler
                            .process(&tr.decoded_stereo, &mut tr.resampled_stereo);
                        dsp.process(&mut tr.resampled_stereo);

                        let pushed = push_stereo_to_ring(&mut out.producer, &tr.resampled_stereo);
                        tr.resampled_offset = pushed;
                        if tr.resampled_offset >= tr.resampled_stereo.len() {
                            tr.resampled_stereo.clear();
                            tr.resampled_offset = 0;
                        }
                    }
                    Ok(DecodedPacket::Skipped) => {}
                    Ok(DecodedPacket::Eof) => {
                        tr.eof_reached = true;
                        self.control.decoder_eof.store(true, Ordering::Release);
                    }
                    Err(DecoderError::Cancelled) => {
                        active = None;
                    }
                    Err(err) => {
                        let was_playing = tr.desired_playing;
                        let resume_pos = self.clock.current_secs(&self.control);
                        let failed_gen = tr.generation;
                        let failed_track = tr.track.clone();
                        let failed_quality = tr.quality;
                        let failed_vd = tr.visitor_data.lock().ok().and_then(|g| g.clone());
                        let next_attempt = tr.recovery_attempt.saturating_add(1);
                        tr.desired_playing = false;
                        self.control.is_playing.store(false, Ordering::Release);
                        active = None;

                        if failed_gen == self.generation.load(Ordering::Acquire) {
                            if next_attempt <= MAX_STREAM_RECOVERIES {
                                self.spawn_stream_recovery(
                                    failed_gen,
                                    failed_track,
                                    failed_quality,
                                    failed_vd,
                                    resume_pos,
                                    was_playing,
                                    next_attempt,
                                );
                            } else {
                                if let Ok(mut m) = self.meta.lock() {
                                    m.status = PlaybackStatus::Error(err.to_string());
                                }
                                notify_repaint(&self.repaint_cb);
                            }
                        }
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_command(
        &self,
        cmd: WorkerCmd,
        active: &mut Option<ActiveTrack>,
        output: &mut Option<WasapiOutput>,
        dsp: &mut DspPipeline,
        last_heartbeat: &mut u64,
        last_heartbeat_at: &mut Instant,
    ) {
        match cmd {
            WorkerCmd::CancelForGeneration(target_gen) => {
                if active.as_ref().is_some_and(|tr| tr.generation < target_gen) {
                    self.control.is_playing.store(false, Ordering::Release);
                    self.flush_ring(output.as_ref());
                    *active = None;
                }
            }
            WorkerCmd::Stop { generation } => {
                if active.as_ref().is_some_and(|tr| tr.generation <= generation) {
                    self.control.is_playing.store(false, Ordering::Release);
                    self.flush_ring(output.as_ref());
                    *active = None;
                    // Release WASAPI stream & ring buffer when stopped so idle RAM stays minimal.
                    *output = None;
                }
            }
            WorkerCmd::OpenCachedFile {
                generation,
                track,
                quality,
                path,
                mime_type,
                start_pos_secs,
                auto_play,
            } => {
                if generation != self.generation.load(Ordering::Acquire) {
                    return;
                }

                self.control.is_playing.store(false, Ordering::Release);
                let open_flush = self.flush_ring(output.as_ref());
                *active = None;

                if output.is_none()
                    && let Ok(new_out) = WasapiOutput::open_default(Arc::clone(&self.control))
                {
                    self.clock.set_device_rate(new_out.sample_rate);
                    dsp.configure(new_out.sample_rate, 2);
                    if let Ok(mut m) = self.meta.lock() {
                        m.output_device = new_out.device_name.clone();
                    }
                    *last_heartbeat = new_out.heartbeat();
                    *last_heartbeat_at = Instant::now();
                    *output = Some(new_out);
                }

                let file = match std::fs::File::open(&path) {
                    Ok(f) => f,
                    Err(err) => {
                        if let Some(ref c) = self.cache {
                            c.evict_key(&track.id, quality);
                        }
                        if generation == self.generation.load(Ordering::Acquire) {
                            if let Ok(mut m) = self.meta.lock() {
                                m.status =
                                    PlaybackStatus::Error(format!("Cached file open failed: {err}"));
                            }
                            notify_repaint(&self.repaint_cb);
                        }
                        return;
                    }
                };

                let fallback_dur = if track.duration_secs > 0 {
                    Some(track.duration_secs as f64)
                } else {
                    None
                };

                let mut decoder =
                    match AudioDecoderSession::open(Box::new(file), &mime_type, fallback_dur) {
                        Ok(dec) => dec,
                        Err(err) => {
                            if let Some(ref c) = self.cache {
                                c.evict_key(&track.id, quality);
                            }
                            if generation == self.generation.load(Ordering::Acquire) {
                                if let Ok(mut m) = self.meta.lock() {
                                    m.status = PlaybackStatus::Error(err.to_string());
                                }
                                notify_repaint(&self.repaint_cb);
                            }
                            return;
                        }
                    };

                if generation != self.generation.load(Ordering::Acquire) {
                    return;
                }

                let initial_seek = self
                    .meta
                    .lock()
                    .ok()
                    .and_then(|mut m| {
                        m.pending_seek
                            .take()
                            .filter(|(g, _)| *g == generation)
                            .map(|(_, pos)| pos)
                    })
                    .unwrap_or(start_pos_secs);

                let actual_pos = if initial_seek > 0.05 && decoder.is_seekable() {
                    decoder.seek_to_secs(initial_seek).unwrap_or(0.0)
                } else {
                    0.0
                };

                let out_rate = output.as_ref().map_or(48_000, |o| o.sample_rate);
                let resampler = StreamingResampler::new(decoder.sample_rate(), out_rate);
                dsp.configure(out_rate, 2);
                dsp.reset();

                self.control.decoder_eof.store(false, Ordering::Release);
                self.control.playback_drained.store(false, Ordering::Release);
                self.clock.set_device_rate(out_rate);
                self.clock.set_base(actual_pos, &self.control);

                let duration_secs = decoder
                    .duration_secs()
                    .unwrap_or_else(|| track.duration_secs.max(0) as f64);
                let is_seekable = decoder.is_seekable();

                let status = if !auto_play {
                    PlaybackStatus::Paused
                } else if output.is_some() {
                    PlaybackStatus::Playing
                } else {
                    PlaybackStatus::ReconnectingDevice
                };
                self.control
                    .is_playing
                    .store(auto_play && output.is_some(), Ordering::Release);

                let codec_tag = match mime_type.as_str() {
                    "audio/webm" => "OPUS",
                    "audio/ogg" => "OGG",
                    "audio/flac" => "FLAC",
                    "audio/mpeg" => "MP3",
                    _ => "AAC",
                };
                let track_val = *track;
                let late_seek = if let Ok(mut m) = self.meta.lock() {
                    m.status = status;
                    m.track = Some(track_val.clone());
                    m.duration_secs = duration_secs;
                    m.is_seekable = is_seekable;
                    m.stream_label = format!("CACHED • {codec_tag}");
                    m.pending_seek
                        .take()
                        .filter(|(g, _)| *g == generation)
                        .map(|(_, pos)| pos)
                } else {
                    None
                };

                if let Some(out) = output.as_ref() {
                    *last_heartbeat = out.heartbeat();
                    *last_heartbeat_at = Instant::now();
                }

                *active = Some(ActiveTrack {
                    generation,
                    track: track_val,
                    quality,
                    recovery_attempt: 0,
                    visitor_data: Arc::new(Mutex::new(None)),
                    decoder,
                    resampler,
                    decoded_stereo: Vec::with_capacity(4096),
                    resampled_stereo: Vec::with_capacity(4096),
                    resampled_offset: 0,
                    eof_reached: false,
                    desired_playing: auto_play,
                    pending_recovery_pos: if output.is_none() {
                        Some(actual_pos)
                    } else {
                        None
                    },
                    pending_flush_target: open_flush,
                });
                if let Some(late_pos) = late_seek {
                    self.handle_seek(active, output, dsp, generation, late_pos);
                }
                notify_repaint(&self.repaint_cb);
            }
            WorkerCmd::OpenStream {
                generation,
                selection,
                quality,
                cancel,
                start_pos_secs,
                auto_play,
                recovery_attempt,
            } => {
                if generation != self.generation.load(Ordering::Acquire) || cancel.is_cancelled() {
                    return;
                }

                // Drop any old track and flush ring buffer cleanly
                self.control.is_playing.store(false, Ordering::Release);
                let open_flush = self.flush_ring(output.as_ref());
                *active = None;

                // Ensure we have a WASAPI device ready (or gracefully enter ReconnectingDevice)
                if output.is_none()
                    && let Ok(new_out) = WasapiOutput::open_default(Arc::clone(&self.control)) {
                        self.clock.set_device_rate(new_out.sample_rate);
                        dsp.configure(new_out.sample_rate, 2);
                        if let Ok(mut m) = self.meta.lock() {
                            m.output_device = new_out.device_name.clone();
                        }
                        *last_heartbeat = new_out.heartbeat();
                        *last_heartbeat_at = Instant::now();
                        *output = Some(new_out);
                    }

                // Build cancellable URL refresh callback for mid-stream HTTP 403/410 recovery.
                // Performs CAS `visitorData` rotation so YouTube GVS A/B experiment blocks (~1:05)
                // heal seamlessly inside the 2s WASAPI ring buffer without audible interruption.
                let refresh_rt = self.rt.clone();
                let refresh_provider = Arc::clone(&self.provider);
                let refresh_cancel = Arc::clone(&cancel);
                let refresh_video_id = selection.track.id.clone();
                let refresh_quality = quality;
                let active_vd = Arc::new(Mutex::new(selection.stream.visitor_data.clone()));
                let refresh_vd_slot = Arc::clone(&active_vd);
                let refresh_fn: UrlRefreshFn = Arc::new(move || {
                    let failed_vd = refresh_vd_slot.lock().ok().and_then(|g| g.clone());
                    let refreshed = refresh_rt.block_on(async {
                        tokio::select! {
                            biased;
                            _ = refresh_cancel.wait_cancelled() => None,
                            res = refresh_provider.refresh_audio_stream_after_403(
                                &refresh_video_id,
                                refresh_quality,
                                failed_vd.as_deref(),
                            ) => res.ok()
                        }
                    })?;
                    if let Ok(mut g) = refresh_vd_slot.lock() {
                        *g = refreshed.stream.visitor_data.clone();
                    }
                    Some(RefreshedStream {
                        url: refreshed.stream.url,
                        user_agent: refreshed.stream.user_agent,
                        mime_type: refreshed.stream.mime_type,
                        content_length: refreshed.stream.content_length,
                    })
                });

                let http_source = match HttpMediaSource::open(
                    self.rt.clone(),
                    selection.stream.url.clone(),
                    selection.stream.user_agent.clone(),
                    Some(&selection.stream.mime_type),
                    selection.stream.content_length,
                    Arc::clone(&cancel),
                    Some(refresh_fn),
                ) {
                    Ok(src) => src,
                    Err(err) => {
                        if err.kind() != std::io::ErrorKind::Interrupted
                            && generation == self.generation.load(Ordering::Acquire)
                        {
                            if let Ok(mut m) = self.meta.lock() {
                                m.status = PlaybackStatus::Error(format!(
                                    "Stream open failed: {err}"
                                ));
                            }
                            notify_repaint(&self.repaint_cb);
                        }
                        return;
                    }
                };

                if generation != self.generation.load(Ordering::Acquire) || cancel.is_cancelled() {
                    return;
                }

                let fallback_dur = if selection.track.duration_secs > 0 {
                    Some(selection.track.duration_secs as f64)
                } else {
                    None
                };

                let mut decoder = match AudioDecoderSession::open(
                    Box::new(http_source),
                    &selection.stream.mime_type,
                    fallback_dur,
                ) {
                    Ok(dec) => dec,
                    Err(DecoderError::Cancelled) => return,
                    Err(err) => {
                        if generation == self.generation.load(Ordering::Acquire) {
                            if let Ok(mut m) = self.meta.lock() {
                                m.status = PlaybackStatus::Error(err.to_string());
                            }
                            notify_repaint(&self.repaint_cb);
                        }
                        return;
                    }
                };

                if generation != self.generation.load(Ordering::Acquire) || cancel.is_cancelled() {
                    return;
                }

                // Check if user requested a seek while the stream was loading
                let initial_seek = self
                    .meta
                    .lock()
                    .ok()
                    .and_then(|mut m| {
                        m.pending_seek
                            .take()
                            .filter(|(g, _)| *g == generation)
                            .map(|(_, pos)| pos)
                    })
                    .unwrap_or(start_pos_secs);

                let actual_pos = if initial_seek > 0.05 && decoder.is_seekable() {
                    match decoder.seek_to_secs(initial_seek) {
                        Ok(pos) => pos,
                        Err(DecoderError::Cancelled) => return,
                        Err(_) => 0.0,
                    }
                } else {
                    0.0
                };

                let out_rate = output.as_ref().map_or(48_000, |o| o.sample_rate);
                let resampler = StreamingResampler::new(decoder.sample_rate(), out_rate);
                dsp.configure(out_rate, 2);
                dsp.reset();

                self.control.decoder_eof.store(false, Ordering::Release);
                self.control.playback_drained.store(false, Ordering::Release);
                self.clock.set_device_rate(out_rate);
                self.clock.set_base(actual_pos, &self.control);

                let duration_secs = decoder
                    .duration_secs()
                    .unwrap_or_else(|| selection.track.duration_secs.max(0) as f64);
                let is_seekable = decoder.is_seekable();

                let status = if !auto_play {
                    PlaybackStatus::Paused
                } else if output.is_some() {
                    PlaybackStatus::Playing
                } else {
                    PlaybackStatus::ReconnectingDevice
                };

                self.control
                    .is_playing
                    .store(auto_play && output.is_some(), Ordering::Release);

                // Quietly persist normal songs into RollingCache for instant 0-network replays
                // (never caches podcasts or long tracks > 15 min / > 20 MB).
                if let Some(ref cache) = self.cache
                    && selection.track.media_type.as_deref() != Some("podcast")
                {
                    cache.spawn_background_cache(
                        &self.rt,
                        selection.track.id.clone(),
                        quality,
                        selection.stream.url.clone(),
                        selection.stream.mime_type.clone(),
                        selection.stream.user_agent.clone(),
                        selection.stream.visitor_data.clone(),
                        selection.stream.content_length,
                        duration_secs.round() as i64,
                    );
                }

                let track_val = selection.track;
                let late_seek = if let Ok(mut m) = self.meta.lock() {
                    m.status = status;
                    m.track = Some(track_val.clone());
                    m.duration_secs = duration_secs;
                    m.is_seekable = is_seekable;
                    m.stream_label = format!(
                        "{} • {}",
                        selection.stream.codec.to_ascii_uppercase(),
                        selection.stream.quality_label
                    );
                    m.pending_seek
                        .take()
                        .filter(|(g, _)| *g == generation)
                        .map(|(_, pos)| pos)
                } else {
                    None
                };

                if let Some(out) = output.as_ref() {
                    *last_heartbeat = out.heartbeat();
                    *last_heartbeat_at = Instant::now();
                }

                *active = Some(ActiveTrack {
                    generation,
                    track: track_val,
                    quality,
                    recovery_attempt,
                    visitor_data: active_vd,
                    decoder,
                    resampler,
                    decoded_stereo: Vec::with_capacity(4096),
                    resampled_stereo: Vec::with_capacity(4096),
                    resampled_offset: 0,
                    eof_reached: false,
                    desired_playing: auto_play,
                    pending_recovery_pos: if output.is_none() {
                        Some(actual_pos)
                    } else {
                        None
                    },
                    pending_flush_target: open_flush,
                });

                if let Some(late_pos) = late_seek {
                    self.handle_seek(active, output, dsp, generation, late_pos);
                }

                notify_repaint(&self.repaint_cb);
            }
            WorkerCmd::Play => {
                if let Some(tr) = active.as_mut() {
                    if tr.eof_reached {
                        // Replay from 0:00 if track ended
                        let replay_flush = self.flush_ring(output.as_ref());
                        if let Ok(pos) = tr.decoder.seek_to_secs(0.0) {
                            tr.resampler.reset();
                            dsp.reset();
                            tr.resampled_stereo.clear();
                            tr.resampled_offset = 0;
                            tr.eof_reached = false;
                            tr.pending_flush_target = replay_flush;
                            self.control.decoder_eof.store(false, Ordering::Release);
                            self.control.playback_drained.store(false, Ordering::Release);
                            self.clock.set_base(pos, &self.control);
                        }
                    }
                    tr.desired_playing = true;
                    if output.is_some() {
                        self.control.is_playing.store(true, Ordering::Release);
                        if let Ok(mut m) = self.meta.lock() {
                            m.status = PlaybackStatus::Playing;
                        }
                    } else if let Ok(mut m) = self.meta.lock() {
                        m.status = PlaybackStatus::ReconnectingDevice;
                    }
                    *last_heartbeat_at = Instant::now();
                    notify_repaint(&self.repaint_cb);
                }
            }
            WorkerCmd::Pause => {
                if let Some(tr) = active.as_mut() {
                    tr.desired_playing = false;
                    self.control.is_playing.store(false, Ordering::Release);
                    if let Ok(mut m) = self.meta.lock()
                        && !matches!(m.status, PlaybackStatus::Ended | PlaybackStatus::Error(_)) {
                            m.status = PlaybackStatus::Paused;
                        }
                    notify_repaint(&self.repaint_cb);
                }
            }
            WorkerCmd::TogglePlayPause => {
                if let Some(tr) = active.as_ref() {
                    let next = if tr.desired_playing && !tr.eof_reached {
                        WorkerCmd::Pause
                    } else {
                        WorkerCmd::Play
                    };
                    self.handle_command(
                        next,
                        active,
                        output,
                        dsp,
                        last_heartbeat,
                        last_heartbeat_at,
                    );
                }
            }
            WorkerCmd::AddProcessor(proc) => {
                dsp.push_processor(proc);
            }
            WorkerCmd::Seek { .. } | WorkerCmd::Shutdown => {}
        }
    }

    fn handle_seek(
        &self,
        active: &mut Option<ActiveTrack>,
        output: &mut Option<WasapiOutput>,
        dsp: &mut DspPipeline,
        generation: u64,
        target_secs: f64,
    ) {
        let Some(tr) = active.as_mut() else {
            return;
        };
        if tr.generation != generation || !tr.decoder.is_seekable() {
            return;
        }

        let was_playing = tr.desired_playing;
        self.control.is_playing.store(false, Ordering::Release);
        let seek_flush = self.flush_ring(output.as_ref());

        match tr.decoder.seek_to_secs(target_secs) {
            Ok(actual_pos) => {
                tr.resampler.reset();
                dsp.reset();
                tr.resampled_stereo.clear();
                tr.resampled_offset = 0;
                tr.eof_reached = false;
                tr.pending_flush_target = seek_flush;
                tr.pending_recovery_pos = if output.is_none() {
                    Some(actual_pos)
                } else {
                    None
                };
                self.control.decoder_eof.store(false, Ordering::Release);
                self.control.playback_drained.store(false, Ordering::Release);
                self.clock.set_base(actual_pos, &self.control);

                if was_playing && output.is_some() {
                    self.control.is_playing.store(true, Ordering::Release);
                    if let Ok(mut m) = self.meta.lock() {
                        m.status = PlaybackStatus::Playing;
                    }
                } else if !was_playing
                    && let Ok(mut m) = self.meta.lock()
                        && matches!(m.status, PlaybackStatus::Ended) {
                            m.status = PlaybackStatus::Paused;
                        }
                notify_repaint(&self.repaint_cb);
            }
            Err(DecoderError::Cancelled) => {
                *active = None;
            }
            Err(_) => {
                // On YouTube fragmented MP4 (`isomp4: no atom pending read`) or expired HTTP 403
                // during seek, transparently re-open a fresh stream and seek to `target_secs`!
                let failed_track = tr.track.clone();
                let failed_quality = tr.quality;
                let failed_vd = tr.visitor_data.lock().ok().and_then(|g| g.clone());
                let next_attempt = tr.recovery_attempt.saturating_add(1);
                if next_attempt <= MAX_STREAM_RECOVERIES {
                    *active = None;
                    self.spawn_stream_recovery(
                        generation,
                        failed_track,
                        failed_quality,
                        failed_vd,
                        target_secs,
                        was_playing,
                        next_attempt,
                    );
                } else if was_playing && output.is_some() {
                    self.control.is_playing.store(true, Ordering::Release);
                }
            }
        }
    }

    /// Re-resolves a fresh YouTube audio stream URL (rotating `visitorData` via CAS) and re-opens
    /// the decoder at `resume_pos`, recovering seamlessly from mid-stream HTTP 403 or `isomp4` errors.
    #[allow(clippy::too_many_arguments)]
    fn spawn_stream_recovery(
        &self,
        generation: u64,
        track: Track,
        quality: BitrateQuality,
        failed_visitor_data: Option<String>,
        resume_pos: f64,
        auto_play: bool,
        recovery_attempt: u8,
    ) {
        let cancel = StreamCancel::new();
        if let Ok(mut guard) = self.active_cancel.lock() {
            *guard = Some(Arc::clone(&cancel));
        }

        if let Ok(mut m) = self.meta.lock() {
            m.status = PlaybackStatus::Loading;
            m.stream_label = "Recovering stream...".to_string();
        }
        notify_repaint(&self.repaint_cb);

        let provider = Arc::clone(&self.provider);
        let generation_ref = Arc::clone(&self.generation);
        let meta_ref = Arc::clone(&self.meta);
        let repaint_ref = Arc::clone(&self.repaint_cb);
        let cmd_tx = self.cmd_tx.clone();
        let video_id = track.id.clone();

        self.rt.spawn(async move {
            let resolved = tokio::select! {
                biased;
                _ = cancel.wait_cancelled() => return,
                res = provider.refresh_audio_stream_after_403(
                    &video_id,
                    quality,
                    failed_visitor_data.as_deref(),
                ) => res,
            };

            if generation_ref.load(Ordering::Acquire) != generation || cancel.is_cancelled() {
                return;
            }

            match resolved {
                Ok(mut selection) => {
                    if selection.track.thumbnail.is_empty() {
                        selection.track.thumbnail = track.thumbnail;
                    }
                    if selection.track.duration_secs <= 0 && track.duration_secs > 0 {
                        selection.track.duration_secs = track.duration_secs;
                    }
                    if selection.track.artist == "Unknown Artist" && !track.artist.is_empty() {
                        selection.track.artist = track.artist;
                    }
                    if selection.track.media_type.is_none() {
                        selection.track.media_type = track.media_type;
                    }
                    let _ = cmd_tx.send(WorkerCmd::OpenStream {
                        generation,
                        selection: Box::new(selection),
                        quality,
                        cancel,
                        start_pos_secs: resume_pos.max(0.0),
                        auto_play,
                        recovery_attempt,
                    });
                }
                Err(err) => {
                    if generation_ref.load(Ordering::Acquire) == generation {
                        if let Ok(mut m) = meta_ref.lock() {
                            m.status = PlaybackStatus::Error(err.to_string());
                            m.stream_label.clear();
                        }
                        notify_repaint(&repaint_ref);
                    }
                }
            }
        });
    }

    /// Detects WASAPI endpoint errors, Windows default device switches (e.g. Bluetooth <-> Speakers),
    /// or stalled callbacks and transparently rebuilds the WASAPI stream without losing track position.
    #[allow(clippy::too_many_arguments)]
    fn check_and_recover_device(
        &self,
        active: &mut Option<ActiveTrack>,
        output: &mut Option<WasapiOutput>,
        dsp: &mut DspPipeline,
        last_device_poll: &mut Instant,
        last_device_retry: &mut Instant,
        last_heartbeat: &mut u64,
        last_heartbeat_at: &mut Instant,
    ) {
        let mut needs_rebuild = false;

        if let Some(out) = output.as_ref() {
            if out.has_device_error() {
                needs_rebuild = true;
            } else {
                let hb = out.heartbeat();
                if hb != *last_heartbeat {
                    *last_heartbeat = hb;
                    *last_heartbeat_at = Instant::now();
                } else if self.control.is_playing.load(Ordering::Acquire)
                    && last_heartbeat_at.elapsed() >= HEARTBEAT_STALL_TIMEOUT
                {
                    needs_rebuild = true;
                }

                if !needs_rebuild && last_device_poll.elapsed() >= DEVICE_POLL_INTERVAL {
                    *last_device_poll = Instant::now();
                    if let (Some(active_id), Some(current_default_id)) =
                        (out.device_id.as_ref(), WasapiOutput::query_default_device_id())
                        && active_id != &current_default_id
                    {
                        needs_rebuild = true;
                    }
                }
            }
        } else if active.is_some() && last_device_retry.elapsed() >= DEVICE_RETRY_INTERVAL {
            needs_rebuild = true;
        }

        if !needs_rebuild {
            return;
        }

        *last_device_retry = Instant::now();
        *last_device_poll = Instant::now();

        // Capture exact playback position BEFORE dropping the old stream.
        let resume_pos = active
            .as_ref()
            .and_then(|tr| tr.pending_recovery_pos)
            .unwrap_or_else(|| self.clock.current_secs(&self.control));

        self.control.is_playing.store(false, Ordering::Release);
        *output = None;

        if let Some(tr) = active.as_mut() {
            tr.pending_recovery_pos = Some(resume_pos);
            if tr.desired_playing && !tr.eof_reached
                && let Ok(mut m) = self.meta.lock()
                    && m.status != PlaybackStatus::ReconnectingDevice {
                        m.status = PlaybackStatus::ReconnectingDevice;
                        notify_repaint(&self.repaint_cb);
                    }
        }

        match WasapiOutput::open_default(Arc::clone(&self.control)) {
            Ok(new_out) => {
                let new_rate = new_out.sample_rate;
                let new_name = new_out.device_name.clone();
                self.clock.set_device_rate(new_rate);
                dsp.configure(new_rate, 2);
                dsp.reset();

                if let Some(tr) = active.as_mut() {
                    tr.resampler.reconfigure(tr.decoder.sample_rate(), new_rate);
                    tr.resampler.reset();
                    tr.resampled_stereo.clear();
                    tr.resampled_offset = 0;

                    // Re-seek decoder to exact played position so samples queued in the old
                    // ring buffer (at the old device's sample rate) are NOT skipped!
                    let actual_pos = if tr.decoder.is_seekable() && !tr.eof_reached {
                        match tr.decoder.seek_to_secs(resume_pos) {
                            Ok(pos) => pos,
                            Err(DecoderError::Cancelled) => {
                                *active = None;
                                *output = Some(new_out);
                                return;
                            }
                            Err(_) => resume_pos,
                        }
                    } else {
                        resume_pos
                    };

                    tr.pending_recovery_pos = None;
                    tr.pending_flush_target = None;
                    self.control.decoder_eof.store(tr.eof_reached, Ordering::Release);
                    self.control.playback_drained.store(false, Ordering::Release);
                    self.clock.set_base(actual_pos, &self.control);

                    let should_play = tr.desired_playing && !tr.eof_reached;
                    self.control.is_playing.store(should_play, Ordering::Release);

                    if let Ok(mut m) = self.meta.lock() {
                        m.output_device = new_name;
                        m.status = if tr.eof_reached {
                            PlaybackStatus::Ended
                        } else if should_play {
                            PlaybackStatus::Playing
                        } else {
                            PlaybackStatus::Paused
                        };
                    }
                } else if let Ok(mut m) = self.meta.lock() {
                    m.output_device = new_name;
                }

                *last_heartbeat = new_out.heartbeat();
                *last_heartbeat_at = Instant::now();
                *output = Some(new_out);
                notify_repaint(&self.repaint_cb);
            }
            Err(_) => {
                if let Ok(mut m) = self.meta.lock() {
                    m.output_device = "No audio device".to_string();
                }
            }
        }
    }

    /// Requests a lock-free ring buffer flush and waits briefly for the audio callback to drain it.
    /// Returns `Some(target)` if the callback hasn't completed the flush within 25 ms (e.g., slow
    /// Bluetooth callback period) so the worker avoids pushing post-seek samples until flushed.
    fn flush_ring(&self, output: Option<&WasapiOutput>) -> Option<u64> {
        let target = self.control.request_flush();
        let out = output?;
        if out.has_device_error() {
            return None;
        }
        let deadline = Instant::now() + Duration::from_millis(25);
        while !self.control.is_flushed(target) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        if self.control.is_flushed(target) {
            None
        } else {
            Some(target)
        }
    }
}

fn push_stereo_to_ring(producer: &mut rtrb::Producer<f32>, samples: &[f32]) -> usize {
    // Always push an even number of samples (complete L/R stereo pairs) so channels never swap!
    let avail = producer.slots() & !1;
    let to_write = (samples.len() & !1).min(avail);
    if to_write == 0 {
        return 0;
    }
    if let Ok(mut chunk) = producer.write_chunk(to_write) {
        let (s1, s2) = chunk.as_mut_slices();
        let n1 = s1.len();
        s1.copy_from_slice(&samples[..n1]);
        if !s2.is_empty() {
            s2.copy_from_slice(&samples[n1..n1 + s2.len()]);
        }
        chunk.commit_all();
        to_write
    } else {
        0
    }
}

fn notify_repaint(cb: &Mutex<Option<Arc<dyn Fn() + Send + Sync>>>) {
    if let Ok(guard) = cb.lock()
        && let Some(ref f) = *guard {
            f();
        }
}
