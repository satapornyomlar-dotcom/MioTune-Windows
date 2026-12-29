//! Symphonia 0.6 audio demuxer & decoder wrapper supporting M4A/AAC, WebM/Opus, Ogg/Opus,
//! Vorbis, MP3, FLAC, and PCM via pure-Rust codecs (`symphonia` + `symphonia-opus`).

use crate::audio::dsp::map_interleaved_to_stereo;
use std::io;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::common::Tier;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::{Time, TimeBase};
use symphonia_opus::OpusDecoder;
use thiserror::Error;

const MAX_CONSECUTIVE_DECODE_ERRORS: usize = 16;

#[derive(Debug, Error)]
pub enum DecoderError {
    #[error("Stream cancelled")]
    Cancelled,
    #[error("No audio track found in media container")]
    NoAudioTrack,
    #[error("Unsupported audio format: {0}")]
    Unsupported(String),
    #[error("Decode error: {0}")]
    Decode(String),
    #[error("Seek error: {0}")]
    Seek(String),
    #[error("I/O error: {0}")]
    Io(String),
}

/// Result of decoding one packet into interleaved stereo `f32` samples.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DecodedPacket {
    /// Decoded audio samples were appended to the destination buffer.
    Frames {
        sample_rate: u32,
        timestamp_secs: Option<f64>,
    },
    /// Packet belonged to another track or decoded to 0 samples (caller should continue).
    Skipped,
    /// Clean end-of-stream reached.
    Eof,
}

/// Builds MioTune's `CodecRegistry` with all enabled Symphonia codecs plus pure-Rust `OpusDecoder`.
pub fn build_codec_registry() -> CodecRegistry {
    let mut registry = CodecRegistry::new();
    symphonia::default::register_enabled_codecs(&mut registry);
    registry.register_audio_decoder_at_tier::<OpusDecoder>(Tier::Fallback);
    registry
}

/// Builds a Symphonia probe [`Hint`] from an HTTP `Content-Type` / MIME string.
pub fn hint_from_mime(mime_type: &str) -> Hint {
    let mut hint = Hint::new();
    let clean = mime_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !clean.is_empty() {
        hint.mime_type(&clean);
    }
    if clean.contains("mp4") || clean.contains("m4a") || clean.contains("aac") {
        hint.with_extension("m4a");
    } else if clean.contains("webm") {
        hint.with_extension("webm");
    } else if clean.contains("ogg") || clean.contains("opus") {
        hint.with_extension("ogg");
    } else if clean.contains("mpeg") || clean.contains("mp3") {
        hint.with_extension("mp3");
    } else if clean.contains("flac") {
        hint.with_extension("flac");
    }
    hint
}

/// Stateful Symphonia demuxer + decoder session for one audio stream.
pub struct AudioDecoderSession {
    codecs: CodecRegistry,
    format: Box<dyn FormatReader>,
    decoder: Box<dyn symphonia::core::codecs::audio::AudioDecoder>,
    track_id: u32,
    sample_rate: u32,
    channels: usize,
    time_base: Option<TimeBase>,
    duration_secs: Option<f64>,
    is_seekable: bool,
    scratch_interleaved: Vec<f32>,
    consecutive_errors: usize,
}

impl AudioDecoderSession {
    /// Probes and opens any [`MediaSource`] (e.g. [`HttpMediaSource`], `File`, or `Cursor<Vec<u8>>`).
    pub fn open(
        source: Box<dyn MediaSource>,
        mime_type: &str,
        fallback_duration_secs: Option<f64>,
    ) -> Result<Self, DecoderError> {
        let is_seekable = source.is_seekable();
        let codecs = build_codec_registry();
        let hint = hint_from_mime(mime_type);

        // Keep Symphonia's internal MediaSourceStream read buffer modest (64 KB) for low RAM.
        let mss_opts = MediaSourceStreamOptions {
            buffer_len: 64 * 1024,
        };
        let mss = MediaSourceStream::new(source, mss_opts);

        let format = symphonia::default::get_probe()
            .probe(
                &hint,
                mss,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .map_err(map_symphonia_err)?;

        let track = format
            .default_track(TrackType::Audio)
            .ok_or(DecoderError::NoAudioTrack)?;

        let track_id = track.id;
        let time_base = track.time_base;
        let container_duration = match (track.duration, time_base) {
            (Some(dur), Some(tb)) => tb
                .calc_duration(dur)
                .map(|t| t.as_nanos() as f64 / 1_000_000_000.0),
            _ => None,
        };

        let codec_params = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .ok_or(DecoderError::NoAudioTrack)?
            .clone();

        let sample_rate = codec_params.sample_rate.unwrap_or(48_000).max(8_000);
        let channels = codec_params
            .channels
            .as_ref()
            .map(|c| c.count())
            .unwrap_or(2)
            .max(1);

        let decoder = codecs
            .make_audio_decoder(&codec_params, &AudioDecoderOptions::default())
            .map_err(map_symphonia_err)?;

        let duration_secs = container_duration
            .filter(|&d| d.is_finite() && d > 0.0)
            .or_else(|| fallback_duration_secs.filter(|&d| d.is_finite() && d > 0.0));

        Ok(Self {
            codecs,
            format,
            decoder,
            track_id,
            sample_rate,
            channels,
            time_base,
            duration_secs,
            is_seekable,
            scratch_interleaved: Vec::with_capacity(4096),
            consecutive_errors: 0,
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn duration_secs(&self) -> Option<f64> {
        self.duration_secs
    }

    pub fn is_seekable(&self) -> bool {
        self.is_seekable
    }

    /// Decodes the next audio packet and appends stereo interleaved `f32` frames into `out_stereo`.
    pub fn decode_next_stereo(
        &mut self,
        out_stereo: &mut Vec<f32>,
    ) -> Result<DecodedPacket, DecoderError> {
        let packet = match self.format.next_packet() {
            Ok(Some(pkt)) => pkt,
            Ok(None) => return Ok(DecodedPacket::Eof),
            Err(SymphoniaError::ResetRequired) => {
                self.recreate_decoder()?;
                return Ok(DecodedPacket::Skipped);
            }
            Err(SymphoniaError::IoError(err)) if err.kind() == io::ErrorKind::UnexpectedEof => {
                return Ok(DecodedPacket::Eof);
            }
            Err(SymphoniaError::IoError(err)) if err.kind() == io::ErrorKind::Interrupted => {
                return Err(DecoderError::Cancelled);
            }
            Err(err) => return Err(map_symphonia_err(err)),
        };

        if packet.track_id != self.track_id {
            return Ok(DecodedPacket::Skipped);
        }

        let timestamp_secs = self
            .time_base
            .and_then(|tb| tb.calc_time(packet.pts))
            .map(|t| t.as_nanos() as f64 / 1_000_000_000.0);

        match self.decoder.decode(&packet) {
            Ok(audio_buf) => {
                self.consecutive_errors = 0;
                if audio_buf.frames() == 0 {
                    return Ok(DecodedPacket::Skipped);
                }

                let spec = audio_buf.spec();
                let actual_rate = spec.rate().max(8_000);
                let actual_channels = spec.channels().count().max(1);
                self.sample_rate = actual_rate;
                self.channels = actual_channels;

                self.scratch_interleaved.clear();
                audio_buf.copy_to_vec_interleaved::<f32>(&mut self.scratch_interleaved);
                map_interleaved_to_stereo(&self.scratch_interleaved, actual_channels, out_stereo);

                Ok(DecodedPacket::Frames {
                    sample_rate: actual_rate,
                    timestamp_secs,
                })
            }
            Err(SymphoniaError::DecodeError(msg)) => {
                self.consecutive_errors += 1;
                if self.consecutive_errors >= MAX_CONSECUTIVE_DECODE_ERRORS {
                    Err(DecoderError::Decode(msg.to_string()))
                } else {
                    Ok(DecodedPacket::Skipped)
                }
            }
            Err(SymphoniaError::ResetRequired) => {
                self.recreate_decoder()?;
                Ok(DecodedPacket::Skipped)
            }
            Err(SymphoniaError::IoError(err)) if err.kind() == io::ErrorKind::Interrupted => {
                Err(DecoderError::Cancelled)
            }
            Err(err) => Err(map_symphonia_err(err)),
        }
    }

    /// Seeks cleanly to `target_secs`, clamping safely to `[0.0, duration]`, and resets the decoder.
    pub fn seek_to_secs(&mut self, target_secs: f64) -> Result<f64, DecoderError> {
        let clamped = if let Some(dur) = self.duration_secs {
            target_secs.clamp(0.0, (dur - 0.05).max(0.0))
        } else {
            target_secs.max(0.0)
        };

        let time = Time::try_from_secs_f64(clamped).unwrap_or(Time::ZERO);

        // Prefer Coarse seek first so HTTP Range streams jump directly to the nearest keyframe/cue
        // in 1-2 requests instead of scanning multiple network chunks for sample-accurate positioning.
        let seeked = match self.format.seek(
            SeekMode::Coarse,
            SeekTo::Time {
                time,
                track_id: Some(self.track_id),
            },
        ) {
            Ok(s) => s,
            Err(SymphoniaError::IoError(err)) if err.kind() == io::ErrorKind::Interrupted => {
                return Err(DecoderError::Cancelled);
            }
            Err(_) => self
                .format
                .seek(
                    SeekMode::Accurate,
                    SeekTo::Time {
                        time,
                        track_id: Some(self.track_id),
                    },
                )
                .map_err(|e| match e {
                    SymphoniaError::IoError(ioe) if ioe.kind() == io::ErrorKind::Interrupted => {
                        DecoderError::Cancelled
                    }
                    other => DecoderError::Seek(other.to_string()),
                })?,
        };

        self.decoder.reset();
        self.consecutive_errors = 0;

        let actual_secs = self
            .time_base
            .and_then(|tb| tb.calc_time(seeked.actual_ts))
            .map(|t| (t.as_nanos() as f64 / 1_000_000_000.0).max(0.0))
            .unwrap_or(clamped);

        Ok(actual_secs)
    }

    fn recreate_decoder(&mut self) -> Result<(), DecoderError> {
        let track = self
            .format
            .default_track(TrackType::Audio)
            .ok_or(DecoderError::NoAudioTrack)?;
        self.track_id = track.id;
        self.time_base = track.time_base;
        let params = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .ok_or(DecoderError::NoAudioTrack)?
            .clone();
        self.decoder = self
            .codecs
            .make_audio_decoder(&params, &AudioDecoderOptions::default())
            .map_err(map_symphonia_err)?;
        Ok(())
    }
}

fn map_symphonia_err(err: SymphoniaError) -> DecoderError {
    match err {
        SymphoniaError::IoError(ioe) if ioe.kind() == io::ErrorKind::Interrupted => {
            DecoderError::Cancelled
        }
        SymphoniaError::IoError(ioe) => DecoderError::Io(ioe.to_string()),
        SymphoniaError::Unsupported(msg) => DecoderError::Unsupported(msg.to_string()),
        other => DecoderError::Decode(other.to_string()),
    }
}
