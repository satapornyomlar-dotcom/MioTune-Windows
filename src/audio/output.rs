//! Windows WASAPI audio output stream via `cpal 0.18` with lock-free SPSC ring buffer,
//! smooth per-sample volume ramping, heartbeat watchdog, and hot-swap / error detection.

use crate::audio::dsp::write_stereo_frame_to_device;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{DeviceId, ErrorKind, SampleFormat, SizedSample, Stream, StreamConfig};
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use thiserror::Error;

/// Ring buffer duration in seconds (2s of stereo f32 at 48 kHz = ~768 KB RAM).
const RING_BUFFER_SECS: usize = 2;

/// Master output ceiling (30% lower than full scale so max volume isn't overly loud).
const MASTER_VOLUME_SCALE: f32 = 0.70;

/// Converts UI volume `[0.0, 1.0]` to perceptual audio amplitude gain with a 30% master reduction.
#[inline]
fn volume_to_gain(volume: f32) -> f32 {
    let v = volume.clamp(0.0, 1.0);
    v * v * MASTER_VOLUME_SCALE
}

#[derive(Debug, Error)]
pub enum OutputError {
    #[error("No default audio output device available")]
    NoDevice,
    #[error("Audio device config error: {0}")]
    Config(String),
    #[error("Failed to open WASAPI output stream: {0}")]
    StreamBuild(String),
    #[error("Failed to start WASAPI output stream: {0}")]
    StreamPlay(String),
}

/// Lock-free control block shared between the playback worker thread and the real-time WASAPI callback.
pub struct OutputControl {
    pub is_playing: AtomicBool,
    volume_bits: AtomicU32,
    pub played_frames: AtomicU64,
    pub callback_heartbeat: AtomicU64,
    pub flush_target: AtomicU64,
    pub flush_done: AtomicU64,
    pub device_error: AtomicBool,
    pub decoder_eof: AtomicBool,
    pub playback_drained: AtomicBool,
}

impl OutputControl {
    pub fn new(initial_volume: f32) -> Arc<Self> {
        Arc::new(Self {
            is_playing: AtomicBool::new(false),
            volume_bits: AtomicU32::new(initial_volume.clamp(0.0, 1.0).to_bits()),
            played_frames: AtomicU64::new(0),
            callback_heartbeat: AtomicU64::new(0),
            flush_target: AtomicU64::new(0),
            flush_done: AtomicU64::new(0),
            device_error: AtomicBool::new(false),
            decoder_eof: AtomicBool::new(false),
            playback_drained: AtomicBool::new(false),
        })
    }

    #[inline]
    pub fn set_volume(&self, volume: f32) {
        self.volume_bits
            .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    #[inline]
    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }

    pub fn request_flush(&self) -> u64 {
        self.flush_target.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn is_flushed(&self, target: u64) -> bool {
        self.flush_done.load(Ordering::Acquire) >= target
    }
}

/// Active WASAPI output session holding the `cpal::Stream` and its lock-free producer end.
pub struct WasapiOutput {
    _stream: Stream,
    pub producer: Producer<f32>,
    pub control: Arc<OutputControl>,
    pub device_id: Option<DeviceId>,
    pub device_name: String,
    pub sample_rate: u32,
    pub channels: usize,
}

impl WasapiOutput {
    /// Opens the current Windows default audio output device via WASAPI.
    pub fn open_default(control: Arc<OutputControl>) -> Result<Self, OutputError> {
        let host = cpal::default_host();
        let device = host.default_output_device().ok_or(OutputError::NoDevice)?;
        let device_id = device.id().ok();
        let device_name = device.to_string();

        let supported = device
            .default_output_config()
            .map_err(|e| OutputError::Config(e.to_string()))?;

        let sample_format = supported.sample_format();
        let sample_rate = supported.sample_rate().max(8_000);
        let channels = usize::from(supported.channels()).max(1);
        let config: StreamConfig = supported.into();

        // Bounded SPSC ring buffer holding stereo f32 frames (~768 KB at 48 kHz).
        let ring_samples = (sample_rate as usize) * 2 * RING_BUFFER_SECS;
        let (producer, consumer) = RingBuffer::<f32>::new(ring_samples);

        control.device_error.store(false, Ordering::Release);
        let target = control.flush_target.load(Ordering::Acquire);
        control.flush_done.store(target, Ordering::Release);

        let stream = match sample_format {
            SampleFormat::F32 => {
                build_typed_stream::<f32>(&device, &config, consumer, Arc::clone(&control), channels)
            }
            SampleFormat::I16 => {
                build_typed_stream::<i16>(&device, &config, consumer, Arc::clone(&control), channels)
            }
            SampleFormat::U16 => {
                build_typed_stream::<u16>(&device, &config, consumer, Arc::clone(&control), channels)
            }
            SampleFormat::I32 => {
                build_typed_stream::<i32>(&device, &config, consumer, Arc::clone(&control), channels)
            }
            SampleFormat::F64 => {
                build_typed_stream::<f64>(&device, &config, consumer, Arc::clone(&control), channels)
            }
            other => {
                return Err(OutputError::Config(format!(
                    "Unsupported WASAPI sample format: {other:?}"
                )));
            }
        }?;

        stream
            .play()
            .map_err(|e| OutputError::StreamPlay(e.to_string()))?;

        Ok(Self {
            _stream: stream,
            producer,
            control,
            device_id,
            device_name,
            sample_rate,
            channels,
        })
    }

    /// Queries the current system default output device ID (used to detect Bluetooth <-> Speaker
    /// switches even when Windows does not invalidate the previous endpoint).
    pub fn query_default_device_id() -> Option<DeviceId> {
        let host = cpal::default_host();
        let dev = host.default_output_device()?;
        dev.id().ok()
    }

    pub fn has_device_error(&self) -> bool {
        self.control.device_error.load(Ordering::Acquire)
    }

    pub fn heartbeat(&self) -> u64 {
        self.control.callback_heartbeat.load(Ordering::Relaxed)
    }
}

fn build_typed_stream<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    mut consumer: Consumer<f32>,
    control: Arc<OutputControl>,
    device_channels: usize,
) -> Result<Stream, OutputError>
where
    T: SizedSample + cpal::FromSample<f32>,
{
    let err_control = Arc::clone(&control);
    let mut smooth_gain = 0.0f32;
    let mut last_l = 0.0f32;
    let mut last_r = 0.0f32;
    // Smooth gain ramp coefficient (~5 ms time constant) to prevent audible clicks on volume/pause changes.
    let ramp_alpha = 1.0 - (-1.0 / (config.sample_rate as f32 * 0.005)).exp();
    let mut frame_scratch = [0.0f32; 8];

    device
        .build_output_stream(
            *config,
            move |data: &mut [T], _| {
                control.callback_heartbeat.fetch_add(1, Ordering::Relaxed);

                // Lock-free flush requested by Seek / Stop / Track switch
                let target_flush = control.flush_target.load(Ordering::Acquire);
                if control.flush_done.load(Ordering::Relaxed) < target_flush {
                    let avail = consumer.slots();
                    if avail > 0
                        && let Ok(chunk) = consumer.read_chunk(avail) {
                            chunk.commit_all();
                        }
                    control.flush_done.store(target_flush, Ordering::Release);
                    smooth_gain = 0.0;
                    last_l = 0.0;
                    last_r = 0.0;
                    for s in data.iter_mut() {
                        *s = T::EQUILIBRIUM;
                    }
                    return;
                }

                let playing = control.is_playing.load(Ordering::Acquire);
                let target_vol = if playing {
                    volume_to_gain(control.volume())
                } else {
                    0.0
                };
                let out_frames = data.len() / device_channels;
                let mut rendered_audio_frames = 0u64;

                if !playing {
                    // Smoothly fade out the last output sample (~5 ms) to avoid pause clicks while
                    // preserving buffered PCM in the ring buffer for instant, exact-position Resume.
                    if smooth_gain > 1e-4 {
                        for frame_idx in 0..out_frames {
                            smooth_gain *= 1.0 - ramp_alpha;
                            if smooth_gain <= 1e-4 {
                                smooth_gain = 0.0;
                                last_l = 0.0;
                                last_r = 0.0;
                                let rem_start = frame_idx * device_channels;
                                for s in &mut data[rem_start..] {
                                    *s = T::EQUILIBRIUM;
                                }
                                break;
                            }
                            let out_l = (last_l * smooth_gain).clamp(-1.0, 1.0);
                            let out_r = (last_r * smooth_gain).clamp(-1.0, 1.0);
                            let dst_start = frame_idx * device_channels;
                            let dst_frame = &mut data[dst_start..dst_start + device_channels];
                            if device_channels <= frame_scratch.len() {
                                let scratch = &mut frame_scratch[..device_channels];
                                write_stereo_frame_to_device(out_l, out_r, scratch);
                                for (dst, &val) in dst_frame.iter_mut().zip(scratch.iter()) {
                                    *dst = T::from_sample(val);
                                }
                            } else {
                                dst_frame[0] = T::from_sample(out_l);
                                dst_frame[1] = T::from_sample(out_r);
                                for dst in &mut dst_frame[2..] {
                                    *dst = T::EQUILIBRIUM;
                                }
                            }
                        }
                    } else {
                        for s in data.iter_mut() {
                            *s = T::EQUILIBRIUM;
                        }
                    }
                    return;
                }

                let avail_stereo_frames = consumer.slots() / 2;
                let frames_to_read = out_frames.min(avail_stereo_frames);

                if frames_to_read > 0
                    && let Ok(chunk) = consumer.read_chunk(frames_to_read * 2) {
                        let (s1, s2) = chunk.as_slices();
                        let mut sample_idx = 0usize;
                        let total_s1 = s1.len();

                        for frame_idx in 0..frames_to_read {
                            let l = if sample_idx < total_s1 {
                                s1[sample_idx]
                            } else {
                                s2[sample_idx - total_s1]
                            };
                            sample_idx += 1;
                            let r = if sample_idx < total_s1 {
                                s1[sample_idx]
                            } else {
                                s2[sample_idx - total_s1]
                            };
                            sample_idx += 1;

                            last_l = l;
                            last_r = r;
                            smooth_gain += (target_vol - smooth_gain) * ramp_alpha;
                            let out_l = (l * smooth_gain).clamp(-1.0, 1.0);
                            let out_r = (r * smooth_gain).clamp(-1.0, 1.0);

                            let dst_start = frame_idx * device_channels;
                            let dst_frame = &mut data[dst_start..dst_start + device_channels];
                            if device_channels <= frame_scratch.len() {
                                let scratch = &mut frame_scratch[..device_channels];
                                write_stereo_frame_to_device(out_l, out_r, scratch);
                                for (dst, &val) in dst_frame.iter_mut().zip(scratch.iter()) {
                                    *dst = T::from_sample(val);
                                }
                            } else {
                                dst_frame[0] = T::from_sample(out_l);
                                dst_frame[1] = T::from_sample(out_r);
                                for dst in &mut dst_frame[2..] {
                                    *dst = T::EQUILIBRIUM;
                                }
                            }
                        }

                        chunk.commit_all();
                        rendered_audio_frames = frames_to_read as u64;
                    }

                // Fill any remaining frames with silence (underrun or end of track)
                if frames_to_read < out_frames {
                    let rem_start = frames_to_read * device_channels;
                    for s in &mut data[rem_start..] {
                        *s = T::EQUILIBRIUM;
                    }
                }

                if rendered_audio_frames > 0 {
                    control
                        .played_frames
                        .fetch_add(rendered_audio_frames, Ordering::Relaxed);
                }

                // Mark track completely drained when decoder reached EOF and ring buffer is empty
                if control.decoder_eof.load(Ordering::Acquire) && consumer.slots() < 2 {
                    control.playback_drained.store(true, Ordering::Release);
                }
            },
            move |err| {
                // Only flag recoverable/fatal route/device errors; ignore transient Xrun / RealtimeDenied
                match err.kind() {
                    ErrorKind::DeviceNotAvailable
                    | ErrorKind::StreamInvalidated
                    | ErrorKind::DeviceChanged
                    | ErrorKind::BackendError
                    | ErrorKind::HostUnavailable => {
                        err_control.device_error.store(true, Ordering::Release);
                    }
                    _ => {}
                }
            },
            None,
        )
        .map_err(|e| OutputError::StreamBuild(e.to_string()))
}
