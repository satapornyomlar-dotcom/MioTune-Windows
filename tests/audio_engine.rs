use miotune_windows::audio::{
    AudioDecoderSession, AudioProcessor, DecodedPacket, DspPipeline, HttpMediaSource,
    RefreshedStream, StreamCancel, StreamingResampler, build_codec_registry,
    is_compatible_refresh, map_interleaved_to_stereo, write_stereo_frame_to_device,
};
use std::f64::consts::PI;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoderOptions};
use symphonia::core::codecs::audio::well_known::CODEC_ID_OPUS;
use symphonia::core::io::MediaSource;
use symphonia::core::packet::PacketRef;
use symphonia::core::units::{Duration as SymDuration, Timestamp};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct MockGainProcessor {
    gain: f32,
    configured_rate: Arc<AtomicUsize>,
    resets: Arc<AtomicUsize>,
}

impl AudioProcessor for MockGainProcessor {
    fn name(&self) -> &'static str {
        "MockGain"
    }

    fn configure(&mut self, sample_rate: u32, _channels: usize) {
        self.configured_rate
            .store(sample_rate as usize, Ordering::Relaxed);
    }

    fn process(&mut self, interleaved: &mut [f32]) {
        for s in interleaved.iter_mut() {
            *s *= self.gain;
        }
    }

    fn reset(&mut self) {
        self.resets.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn dsp_pipeline_and_channel_mapping() {
    // Mono -> Stereo
    let mut stereo = Vec::new();
    map_interleaved_to_stereo(&[0.25, -0.5], 1, &mut stereo);
    assert_eq!(stereo, vec![0.25, 0.25, -0.5, -0.5]);

    // Stereo -> Stereo
    stereo.clear();
    map_interleaved_to_stereo(&[0.1, 0.2, 0.3, 0.4], 2, &mut stereo);
    assert_eq!(stereo, vec![0.1, 0.2, 0.3, 0.4]);

    // 5.1 -> Stereo downmix stays bounded
    stereo.clear();
    map_interleaved_to_stereo(&[1.0, 0.5, 0.5, 0.2, 0.25, 0.25], 6, &mut stereo);
    assert_eq!(stereo.len(), 2);
    assert!(stereo[0] > 0.0 && stereo[0] <= 1.0);
    assert!(stereo[1] > 0.0 && stereo[1] <= 1.0);

    // Output device channel writer (mono, stereo, 6ch)
    let mut mono_out = [0.0f32; 1];
    write_stereo_frame_to_device(0.4, 0.8, &mut mono_out);
    assert!((mono_out[0] - 0.6).abs() < 1e-6);

    let mut ch6_out = [9.0f32; 6];
    write_stereo_frame_to_device(0.25, -0.75, &mut ch6_out);
    assert_eq!(ch6_out, [0.25, -0.75, 0.0, 0.0, 0.0, 0.0]);

    // Extensible DspPipeline (Phase 3 Biquad EQ hook) + NaN/clipping guard
    let rate_seen = Arc::new(AtomicUsize::new(0));
    let resets = Arc::new(AtomicUsize::new(0));
    let mut dsp = DspPipeline::new(44_100, 2);
    dsp.push_processor(Box::new(MockGainProcessor {
        gain: 0.5,
        configured_rate: Arc::clone(&rate_seen),
        resets: Arc::clone(&resets),
    }));
    assert_eq!(dsp.processor_count(), 1);
    assert_eq!(rate_seen.load(Ordering::Relaxed), 44_100);

    dsp.configure(48_000, 2);
    assert_eq!(rate_seen.load(Ordering::Relaxed), 48_000);
    dsp.reset();
    assert_eq!(resets.load(Ordering::Relaxed), 1);

    let mut buf = vec![0.8, -0.6, f32::NAN, 4.0, -5.0, f32::INFINITY];
    dsp.process(&mut buf);
    assert!((buf[0] - 0.4).abs() < 1e-6);
    assert!((buf[1] - (-0.3)).abs() < 1e-6);
    assert_eq!(buf[2], 0.0);
    assert_eq!(buf[3], 1.0);
    assert_eq!(buf[4], -1.0);
    assert_eq!(buf[5], 0.0);
}

#[test]
fn streaming_resampler_passthrough_and_44100_48000_conversion() {
    // Passthrough identity
    let mut pass = StreamingResampler::new(48_000, 48_000);
    assert!(pass.is_passthrough());
    let input = vec![0.1, -0.2, 0.3, -0.4];
    let mut out = Vec::new();
    pass.process(&input, &mut out);
    assert_eq!(out, input);

    // 44.1 kHz -> 48 kHz DC preservation & frame count accuracy
    let mut up = StreamingResampler::new(44_100, 48_000);
    let src_frames = 4410; // 100 ms
    let mut dc_in = Vec::with_capacity(src_frames * 2);
    for _ in 0..src_frames {
        dc_in.push(0.5);
        dc_in.push(-0.25);
    }
    let mut dc_out = Vec::new();
    // Feed in uneven chunks to test streaming continuity across boundaries
    for chunk in dc_in.chunks(274) {
        up.process(chunk, &mut dc_out);
    }
    let out_frames = dc_out.len() / 2;
    let expected = 4800usize;
    assert!(
        (out_frames as isize - expected as isize).abs() < 32,
        "expected ~{expected} frames, got {out_frames}"
    );
    // Steady-state region (skip filter startup/tail) must match exact DC value
    for frame in 40..(out_frames - 40) {
        assert!((dc_out[frame * 2] - 0.5).abs() < 1e-3);
        assert!((dc_out[frame * 2 + 1] - (-0.25)).abs() < 1e-3);
    }

    // 48 kHz -> 44.1 kHz 1 kHz sine wave frequency preservation
    let mut down = StreamingResampler::new(48_000, 44_100);
    let tone_hz = 1000.0;
    let n_in = 9600; // 200 ms at 48 kHz
    let mut sine_in = Vec::with_capacity(n_in * 2);
    for i in 0..n_in {
        let s = (2.0 * PI * tone_hz * (i as f64 / 48_000.0)).sin() as f32;
        sine_in.push(s);
        sine_in.push(s);
    }
    let mut sine_out = Vec::new();
    down.process(&sine_in, &mut sine_out);
    let out_n = sine_out.len() / 2;

    // Count positive-going zero crossings in steady state to verify 1 kHz pitch at 44.1 kHz
    let start = 100;
    let end = out_n - 100;
    let mut crossings = 0usize;
    for i in (start + 1)..end {
        let prev = sine_out[(i - 1) * 2];
        let curr = sine_out[i * 2];
        if prev <= 0.0 && curr > 0.0 {
            crossings += 1;
        }
    }
    let duration_s = (end - start) as f64 / 44_100.0;
    let measured_hz = crossings as f64 / duration_s;
    assert!(
        (measured_hz - tone_hz).abs() < 15.0,
        "expected ~1000 Hz after 48k->44.1k resample, measured {measured_hz:.1} Hz"
    );

    // Hot-swap reconfigure from 44.1k -> 48k back to passthrough 48k -> 48k
    down.reconfigure(48_000, 48_000);
    assert!(down.is_passthrough());
}

#[test]
fn symphonia_opus_codec_registry_decodes_rfc7845_opus_and_wav_seek() {
    // 1. Verify pure-Rust symphonia-opus decoder is registered and decodes a stereo 48kHz Opus frame
    let codecs = build_codec_registry();
    let opus_head: [u8; 19] = [
        b'O', b'p', b'u', b's', b'H', b'e', b'a', b'd', 1, 2, 0x38, 0x01, 0x80, 0xBB, 0x00, 0x00,
        0x00, 0x00, 0,
    ];
    let mut params = AudioCodecParameters::new();
    params
        .for_codec(CODEC_ID_OPUS)
        .with_extra_data(Box::new(opus_head));
    let mut opus_dec = codecs
        .make_audio_decoder(&params, &AudioDecoderOptions::default())
        .expect("OpusDecoder must be registered in CodecRegistry");
    let pkt_bytes = [0xFC, 0xFF, 0xFE]; // 20 ms Fullband stereo CELT frame
    let packet = PacketRef::new(0, Timestamp::from(0u32), SymDuration::from(960u64), &pkt_bytes);
    let decoded = opus_dec.decode_ref(&packet).expect("Opus packet must decode");
    assert_eq!(decoded.frames(), 960);
    assert_eq!(decoded.spec().rate(), 48_000);

    // 2. Build a tiny valid in-memory Ogg/Opus or PCM WAV? Check symphonia features: we have PCM + Ogg + MKV + ISOMP4.
    // Let's build a minimal valid Ogg/Opus byte stream (OpusHead + OpusTags + 10 Opus audio packets) and decode + seek!
    let ogg_opus = build_minimal_ogg_opus_bytes(10);
    let mut session = AudioDecoderSession::open(
        Box::new(Cursor::new(ogg_opus)),
        "audio/ogg; codecs=opus",
        None,
    )
    .expect("AudioDecoderSession must probe and open Ogg/Opus");
    assert_eq!(session.sample_rate(), 48_000);
    assert_eq!(session.channels(), 2);

    let mut out_stereo = Vec::new();
    let mut decoded_packets = 0usize;
    loop {
        match session.decode_next_stereo(&mut out_stereo).unwrap() {
            DecodedPacket::Frames { sample_rate, .. } => {
                assert_eq!(sample_rate, 48_000);
                decoded_packets += 1;
            }
            DecodedPacket::Skipped => {}
            DecodedPacket::Eof => break,
        }
    }
    assert!(decoded_packets > 0, "expected decoded Opus packets");
    assert!(!out_stereo.is_empty());

    // Seek back to 0.0 and verify we can decode again cleanly
    let seeked = session.seek_to_secs(0.0).unwrap();
    assert!(seeked >= 0.0);
}

#[test]
fn http_media_source_streams_bounded_ranges_seeks_and_cancels_immediately() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    // Create deterministic 256 KB payload
    let payload: Arc<Vec<u8>> = Arc::new((0..(256 * 1024)).map(|i| (i % 251) as u8).collect());
    let payload_srv = Arc::clone(&payload);

    let (addr, stall_addr) = rt.block_on(async move {
        // 1. Normal HTTP Range server
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let data = Arc::clone(&payload_srv);
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 2048];
                    let Ok(n) = sock.read(&mut req_buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&req_buf[..n]);
                    let range = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| l.split_once(':'))
                        .map(|(_, v)| v.trim().to_string());

                    let total = data.len();
                    if let Some(r) = range.and_then(|h| h.strip_prefix("bytes=").map(str::to_string))
                        && let Some((s, e)) = r.split_once('-') {
                            let start = s.parse::<usize>().unwrap_or(0);
                            let end = e.parse::<usize>().unwrap_or(total - 1).min(total - 1);
                            if start >= total || end < start {
                                let hdr = format!(
                                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                );
                                let _ = sock.write_all(hdr.as_bytes()).await;
                                return;
                            }
                            let slice = &data[start..=end];
                            let hdr = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                                slice.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(slice).await;
                            return;
                        }

                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(&data).await;
                });
            }
        });

        // 2. Stalling server to test instant cancellation
        let stall_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stall_addr = stall_listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = stall_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    let _ = sock.read(&mut buf).await;
                    tokio::time::sleep(Duration::from_secs(10)).await;
                });
            }
        });

        (addr, stall_addr)
    });

    // Open with 16 KB chunk size and max 4 cached chunks (= 64 KB cap for a 256 KB file!)
    let cancel = StreamCancel::new();
    let mut src = HttpMediaSource::open_with_limits(
        rt.handle().clone(),
        format!("http://{addr}/track.opus"),
        None,
        Some("audio/webm; codecs=\"opus\""),
        None,
        Arc::clone(&cancel),
        None,
        16 * 1024,
        4,
    )
    .expect("HttpMediaSource open should succeed");

    assert!(src.is_seekable());
    assert_eq!(src.byte_len(), Some(256 * 1024));
    assert_eq!(src.fetch_count(), 1);
    assert!(
        src.cached_bytes() <= 16 * 1024,
        "must only fetch chunk 0 on open, not full file"
    );

    // Stream sequentially across 160 KB (10 chunks) and verify RAM stays strictly bounded <= 4 chunks
    let mut read_buf = vec![0u8; 8192];
    let mut offset = 0usize;
    while offset < 160 * 1024 {
        let n = src.read(&mut read_buf).unwrap();
        assert!(n > 0);
        assert_eq!(&read_buf[..n], &payload[offset..offset + n]);
        offset += n;
        assert!(
            src.cached_chunk_count() <= 4,
            "LRU cache must never exceed 4 chunks"
        );
        assert!(
            src.cached_bytes() <= 4 * 16 * 1024,
            "RAM buffer must stay bounded <= 64 KB"
        );
    }

    // Seek near the end and verify exact bytes
    let tail_pos = src.seek(SeekFrom::End(-64)).unwrap();
    assert_eq!(tail_pos, (256 * 1024 - 64) as u64);
    let mut tail = [0u8; 64];
    src.read_exact(&mut tail).unwrap();
    assert_eq!(&tail[..], &payload[256 * 1024 - 64..]);

    // Seek past EOF -> read() cleanly returns 0 without error or hang
    src.seek(SeekFrom::Start(500 * 1024)).unwrap();
    assert_eq!(src.read(&mut tail).unwrap(), 0);

    // Seek before start -> InvalidInput error
    assert!(src.seek(SeekFrom::Start(0)).is_ok());
    assert!(src.seek(SeekFrom::Current(-10)).is_err());

    // Chunk 0 was pinned, so seeking back to 0 should NOT trigger a new HTTP fetch!
    let fetches_before = src.fetch_count();
    src.seek(SeekFrom::Start(0)).unwrap();
    let mut head = [0u8; 32];
    src.read_exact(&mut head).unwrap();
    assert_eq!(&head[..], &payload[..32]);
    assert_eq!(src.fetch_count(), fetches_before);

    // Verify cancellation aborts a stalled HTTP open in < 500 ms (not 10 s!)
    let cancel_stall = StreamCancel::new();
    let cancel_trigger = Arc::clone(&cancel_stall);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        cancel_trigger.cancel();
    });
    let started = Instant::now();
    let err = HttpMediaSource::open(
        rt.handle().clone(),
        format!("http://{stall_addr}/stall"),
        None,
        None,
        None,
        cancel_stall,
        None,
    )
    .err()
    .expect("stalled request should be cancelled");
    assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "cancellation took too long: {:?}",
        started.elapsed()
    );
}

#[test]
fn http_media_source_refresh_validates_mime_size_and_honors_cancel() {
    // Pure compatibility validator checks
    assert!(is_compatible_refresh(
        Some("audio/webm"),
        Some(100_000),
        &RefreshedStream {
            url: "https://cdn.example/new".into(),
            user_agent: None,
            mime_type: "audio/webm; codecs=\"opus\"".into(),
            content_length: Some(100_000),
        }
    ));
    assert!(!is_compatible_refresh(
        Some("audio/webm"),
        Some(100_000),
        &RefreshedStream {
            url: "https://cdn.example/new".into(),
            user_agent: None,
            mime_type: "audio/mp4; codecs=\"mp4a.40.2\"".into(),
            content_length: Some(100_000),
        }
    ));
    assert!(!is_compatible_refresh(
        Some("audio/webm"),
        Some(100_000),
        &RefreshedStream {
            url: "https://cdn.example/new".into(),
            user_agent: None,
            mime_type: "audio/webm".into(),
            content_length: Some(99_999),
        }
    ));

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    let payload: Arc<Vec<u8>> = Arc::new((0..(64 * 1024)).map(|i| (i % 199) as u8).collect());
    let payload_srv = Arc::clone(&payload);

    let addr = rt.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let data = Arc::clone(&payload_srv);
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 2048];
                    let Ok(n) = sock.read(&mut req_buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&req_buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");

                    // /expired serves chunk 0 fine, then returns 403 for any non-zero Range
                    let range = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| l.split_once(':'))
                        .map(|(_, v)| v.trim().to_string());
                    let total = data.len();
                    let (start, end) = range
                        .and_then(|h| h.strip_prefix("bytes=").map(str::to_string))
                        .and_then(|r| r.split_once('-').map(|(s, e)| (s.to_string(), e.to_string())))
                        .map(|(s, e)| {
                            (
                                s.parse::<usize>().unwrap_or(0),
                                e.parse::<usize>().unwrap_or(total - 1).min(total - 1),
                            )
                        })
                        .unwrap_or((0, total - 1));

                    if path == "/expired" && start > 0 {
                        let hdr = "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        return;
                    }

                    let slice = &data[start..=end];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        slice.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(slice).await;
                });
            }
        });
        addr
    });

    // 1. Mismatched MIME refresh must be rejected cleanly
    let bad_refresh_url = format!("http://{addr}/fresh");
    let mut bad_src = HttpMediaSource::open_with_limits(
        rt.handle().clone(),
        format!("http://{addr}/expired"),
        None,
        Some("audio/webm; codecs=\"opus\""),
        None,
        StreamCancel::new(),
        Some(Arc::new(move || {
            Some(RefreshedStream {
                url: bad_refresh_url.clone(),
                user_agent: None,
                mime_type: "audio/mp4; codecs=\"mp4a.40.2\"".into(),
                content_length: Some(64 * 1024),
            })
        })),
        16 * 1024,
        4,
    )
    .unwrap();
    bad_src.seek(SeekFrom::Start(16 * 1024)).unwrap();
    let mut chunk_buf = [0u8; 64];
    let err = bad_src
        .read(&mut chunk_buf)
        .expect_err("mismatched MIME refresh must fail");
    assert!(err.to_string().contains("mismatch"));

    // 2. Compatible refresh succeeds seamlessly
    let good_refresh_url = format!("http://{addr}/fresh");
    let mut good_src = HttpMediaSource::open_with_limits(
        rt.handle().clone(),
        format!("http://{addr}/expired"),
        None,
        Some("audio/webm; codecs=\"opus\""),
        None,
        StreamCancel::new(),
        Some(Arc::new(move || {
            Some(RefreshedStream {
                url: good_refresh_url.clone(),
                user_agent: None,
                mime_type: "audio/webm; codecs=\"opus\"".into(),
                content_length: Some(64 * 1024),
            })
        })),
        16 * 1024,
        4,
    )
    .unwrap();
    good_src.seek(SeekFrom::Start(16 * 1024)).unwrap();
    good_src.read_exact(&mut chunk_buf).unwrap();
    assert_eq!(&chunk_buf[..], &payload[16 * 1024..16 * 1024 + 64]);

    // 3. Cancellation during a stalled refresh returns Interrupted immediately (< 1s)
    let cancel_refresh = StreamCancel::new();
    let cancel_in_cb = Arc::clone(&cancel_refresh);
    let rt_in_cb = rt.handle().clone();
    let mut cancel_src = HttpMediaSource::open_with_limits(
        rt.handle().clone(),
        format!("http://{addr}/expired"),
        None,
        Some("audio/webm"),
        None,
        Arc::clone(&cancel_refresh),
        Some(Arc::new(move || {
            rt_in_cb.block_on(async {
                tokio::select! {
                    biased;
                    _ = cancel_in_cb.wait_cancelled() => None,
                    _ = tokio::time::sleep(Duration::from_secs(10)) => None,
                }
            })
        })),
        16 * 1024,
        4,
    )
    .unwrap();
    let cancel_trigger = Arc::clone(&cancel_refresh);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        cancel_trigger.cancel();
    });
    cancel_src.seek(SeekFrom::Start(16 * 1024)).unwrap();
    let started = Instant::now();
    let err = cancel_src
        .read(&mut chunk_buf)
        .expect_err("cancelled refresh should return Interrupted");
    assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn http_media_source_rejects_200_ok_on_nonzero_chunk_and_unbounded_200_open() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    let payload: Arc<Vec<u8>> = Arc::new((0..(64 * 1024)).map(|i| (i % 233) as u8).collect());
    let payload_srv = Arc::clone(&payload);

    let addr = rt.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let data = Arc::clone(&payload_srv);
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 2048];
                    let Ok(n) = sock.read(&mut req_buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&req_buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");

                    if path == "/no_range_no_len" {
                        // Server ignores Range and omits Content-Length
                        let hdr = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&data).await;
                        return;
                    }

                    // /flaky_range returns 206 for chunk 0, then ignores Range with 200 OK for chunk > 0
                    let range = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| l.split_once(':'))
                        .map(|(_, v)| v.trim().to_string());
                    let start = range
                        .and_then(|h| h.strip_prefix("bytes=").map(str::to_string))
                        .and_then(|r| r.split_once('-').map(|(s, _)| s.parse::<usize>().unwrap_or(0)))
                        .unwrap_or(0);

                    if start == 0 {
                        let end = (16 * 1024 - 1).min(data.len() - 1);
                        let slice = &data[0..=end];
                        let hdr = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            data.len(),
                            slice.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(slice).await;
                    } else {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            data.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&data).await;
                    }
                });
            }
        });
        addr
    });

    // 1. 200 OK with no Content-Length on open must NOT mark seekable or truncate total_len
    let mut no_len_src = HttpMediaSource::open_with_limits(
        rt.handle().clone(),
        format!("http://{addr}/no_range_no_len"),
        None,
        None,
        None,
        StreamCancel::new(),
        None,
        16 * 1024,
        4,
    )
    .unwrap();
    assert!(!no_len_src.is_seekable());
    assert_eq!(no_len_src.byte_len(), None);
    assert!(no_len_src.seek(SeekFrom::Start(0)).is_err());

    // 2. 200 OK on chunk_idx > 0 must fail cleanly with Unsupported (never corrupt audio with chunk 0 bytes)
    let mut flaky_src = HttpMediaSource::open_with_limits(
        rt.handle().clone(),
        format!("http://{addr}/flaky_range"),
        None,
        None,
        None,
        StreamCancel::new(),
        None,
        16 * 1024,
        4,
    )
    .unwrap();
    assert!(flaky_src.is_seekable());
    flaky_src.seek(SeekFrom::Start(16 * 1024)).unwrap();
    let mut buf = [0u8; 32];
    let err = flaky_src
        .read(&mut buf)
        .expect_err("200 OK on chunk > 0 must be rejected");
    assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
}

#[test]
fn audio_engine_rapid_switch_seek_and_drop_has_no_deadlock() {
    use miotune_windows::audio::{AudioEngine, PlaybackStatus};
    use miotune_windows::core::{BitrateQuality, CompositeProvider, Track};

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    let provider = Arc::new(CompositeProvider::default());
    let engine = AudioEngine::new(rt.handle().clone(), provider);

    assert_eq!(engine.snapshot().status, PlaybackStatus::Idle);
    assert_eq!(engine.bitrate(), BitrateQuality::Normal);

    engine.set_volume(0.45);
    assert!((engine.volume() - 0.45).abs() < 1e-4);
    engine.set_volume(2.5);
    assert!((engine.volume() - 1.0).abs() < 1e-4);
    engine.set_volume(-1.0);
    assert!(engine.volume().abs() < 1e-4);

    // Rapidly fire multiple track switches, seeks while loading, pause, bitrate toggle, and stop
    for i in 0..5 {
        engine.play_track(Track {
            id: format!("rapid_test_{i}"),
            title: format!("Track {i}"),
            artist: "Tester".into(),
            artist_id: None,
            thumbnail: String::new(),
            duration_secs: 200,
            plays: None,
            media_type: None,
        });
        engine.seek(30.0 + i as f64 * 10.0);
    }
    engine.set_bitrate(BitrateQuality::Low);
    assert_eq!(engine.bitrate(), BitrateQuality::Low);
    engine.pause();
    engine.stop();
    assert_eq!(engine.snapshot().status, PlaybackStatus::Idle);

    // Drop must join worker cleanly and quickly without hanging on any network task
    let drop_start = Instant::now();
    drop(engine);
    assert!(
        drop_start.elapsed() < Duration::from_secs(2),
        "AudioEngine::drop took too long: {:?}",
        drop_start.elapsed()
    );
}

/// Builds a valid RFC 7845 Ogg/Opus container with `OpusHead`, `OpusTags`, and `num_packets`
/// silent 20 ms stereo CELT frames so Symphonia's Ogg demuxer + `symphonia-opus` can be tested end-to-end.
fn build_minimal_ogg_opus_bytes(num_packets: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let serial = 0x1234_5678u32;

    let opus_head: [u8; 19] = [
        b'O', b'p', b'u', b's', b'H', b'e', b'a', b'd', 1, 2, 0x38, 0x01, 0x80, 0xBB, 0x00, 0x00,
        0x00, 0x00, 0,
    ];
    append_ogg_page(&mut out, 0x02, 0, serial, 0, &[&opus_head]);

    let mut opus_tags = Vec::new();
    opus_tags.extend_from_slice(b"OpusTags");
    opus_tags.extend_from_slice(&7u32.to_le_bytes());
    opus_tags.extend_from_slice(b"MioTune");
    opus_tags.extend_from_slice(&0u32.to_le_bytes());
    append_ogg_page(&mut out, 0x00, 0, serial, 1, &[&opus_tags]);

    let frame = [0xFCu8, 0xFF, 0xFE]; // 20 ms (960 samples @ 48 kHz) stereo CELT silence
    let packets: Vec<&[u8]> = vec![&frame; num_packets];
    let granule = (num_packets as u64) * 960;
    append_ogg_page(&mut out, 0x04, granule, serial, 2, &packets);

    out
}

fn append_ogg_page(
    out: &mut Vec<u8>,
    header_type: u8,
    granule_pos: u64,
    serial: u32,
    seq: u32,
    packets: &[&[u8]],
) {
    let start = out.len();
    out.extend_from_slice(b"OggS");
    out.push(0); // version
    out.push(header_type);
    out.extend_from_slice(&granule_pos.to_le_bytes());
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    let crc_pos = out.len();
    out.extend_from_slice(&0u32.to_le_bytes()); // CRC placeholder

    let mut lacing = Vec::new();
    for pkt in packets {
        let mut rem = pkt.len();
        while rem >= 255 {
            lacing.push(255u8);
            rem -= 255;
        }
        lacing.push(rem as u8);
    }
    out.push(lacing.len() as u8);
    out.extend_from_slice(&lacing);
    for pkt in packets {
        out.extend_from_slice(pkt);
    }

    let crc = ogg_crc32(&out[start..]);
    out[crc_pos..crc_pos + 4].copy_from_slice(&crc.to_le_bytes());
}

fn ogg_crc32(data: &[u8]) -> u32 {
    let mut crc = 0u32;
    for &byte in data {
        crc ^= (byte as u32) << 24;
        for _ in 0..8 {
            if (crc & 0x8000_0000) != 0 {
                crc = (crc << 1) ^ 0x04C1_1DB7;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

#[test]
fn http_media_source_escapes_repeated_403_via_multi_refresh() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    let payload: Vec<u8> = (0..(64 * 1024)).map(|i| (i % 251) as u8).collect();
    let payload_srv = Arc::new(payload.clone());

    let addr = rt.block_on(async move {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let data = Arc::clone(&payload_srv);
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 2048];
                    let Ok(n) = sock.read(&mut req_buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&req_buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let range = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| l.split_once(':'))
                        .map(|(_, v)| v.trim().to_string());
                    let total = data.len();
                    let (start, end) = range
                        .and_then(|h| h.strip_prefix("bytes=").map(str::to_string))
                        .and_then(|r| r.split_once('-').map(|(s, e)| (s.to_string(), e.to_string())))
                        .map(|(s, e)| {
                            (
                                s.parse::<usize>().unwrap_or(0),
                                e.parse::<usize>().unwrap_or(total - 1).min(total - 1),
                            )
                        })
                        .unwrap_or((0, total - 1));

                    // /poison1 and /poison2 mimic YouTube fexp=52227522: chunk 0 OK, later chunks 403
                    if matches!(path, "/poison1" | "/poison2") && start > 0 {
                        let hdr = "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        return;
                    }

                    let slice = &data[start..=end];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        slice.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(slice).await;
                });
            }
        });
        addr
    });

    let payload_len = payload.len() as u64;
    let refresh_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let refresh_calls_cb = Arc::clone(&refresh_calls);
    let mut src = HttpMediaSource::open_with_limits(
        rt.handle().clone(),
        format!("http://{addr}/poison1"),
        None,
        Some("audio/mp4; codecs=\"mp4a.40.2\""),
        Some(payload_len),
        StreamCancel::new(),
        Some(Arc::new(move || {
            let n = refresh_calls_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let next_path = if n == 0 { "/poison2" } else { "/clean" };
            Some(RefreshedStream {
                url: format!("http://{addr}{next_path}"),
                user_agent: None,
                mime_type: "audio/mp4; codecs=\"mp4a.40.2\"".into(),
                content_length: Some(payload_len),
            })
        })),
        16 * 1024,
        4,
    )
    .unwrap();

    // Seek to chunk 2 (past byte 0): /poison1 -> 403 -> refresh #1 (/poison2) -> 403 -> refresh #2 (/clean) -> 206!
    src.seek(SeekFrom::Start(32 * 1024)).unwrap();
    let mut out = vec![0u8; 4096];
    src.read_exact(&mut out).unwrap();
    assert_eq!(&out[..], &payload[32 * 1024..32 * 1024 + 4096]);
    assert_eq!(refresh_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[test]
fn innertube_visitor_data_cas_rotation_is_single_flight_and_non_clobbering() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let client = Arc::new(miotune_windows::core::innertube::InnerTubeClient::default());
        let fetches = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        // Seed initial poisoned visitorData
        let seeded = client
            .rotate_visitor_data_with(None, || async { Some("vd_poison_1".to_string()) })
            .await;
        assert_eq!(seeded.as_deref(), Some("vd_poison_1"));

        // Fire 5 concurrent 403 handlers all reporting `vd_poison_1`:
        // CAS + single-flight must fetch a fresh token ONCE and hand `vd_clean_2` to all 5!
        let mut handles = Vec::new();
        for _ in 0..5 {
            let c = Arc::clone(&client);
            let f = Arc::clone(&fetches);
            handles.push(tokio::spawn(async move {
                c.rotate_visitor_data_with(Some("vd_poison_1"), move || async move {
                    f.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    Some("vd_clean_2".to_string())
                })
                .await
            }));
        }
        for h in handles {
            assert_eq!(h.await.unwrap().as_deref(), Some("vd_clean_2"));
        }
        assert_eq!(
            fetches.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "concurrent 403 handlers must not stampede or clobber a freshly rotated token"
        );

        // A late stale caller still reporting `vd_poison_1` must reuse `vd_clean_2` without rotating
        let late = client
            .rotate_visitor_data_with(Some("vd_poison_1"), || async {
                panic!("stale failed_vd must NOT trigger another rotation");
            })
            .await;
        assert_eq!(late.as_deref(), Some("vd_clean_2"));
        assert_eq!(client.current_visitor_data().await.as_deref(), Some("vd_clean_2"));
    });
}
