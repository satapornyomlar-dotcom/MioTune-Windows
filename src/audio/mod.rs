pub mod decoder;
pub mod dsp;
pub mod engine;
pub mod http_source;
pub mod output;
pub mod resampler;

pub use decoder::{AudioDecoderSession, DecodedPacket, DecoderError, build_codec_registry};
pub use dsp::{
    AudioProcessor, BiquadCoeffs, BiquadEqProcessor, DspPipeline, EQ_MAX_GAIN_DB, EQ_MIN_GAIN_DB,
    EqConfig, EqHandle, EqPreset, map_interleaved_to_stereo, soft_clip_sample,
    write_stereo_frame_to_device,
};
pub use engine::{AudioEngine, PlaybackSnapshot, PlaybackStatus, resolve_effective_bitrate};
pub use http_source::{
    DEFAULT_CHUNK_SIZE, DEFAULT_MAX_CACHED_CHUNKS, HttpMediaSource, RefreshedStream, StreamCancel,
    is_compatible_refresh,
};
pub use resampler::StreamingResampler;
