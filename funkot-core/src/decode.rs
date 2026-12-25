//! Audio decoding via symphonia.

use std::fs::File;
use std::path::Path;
#[cfg(any(test, feature = "testutil"))]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};

use symphonia::core::codecs::audio::well_known::CODEC_ID_ALAC;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::{Hint, ProbeableFormat};
use symphonia::core::formats::{FormatOptions, FormatReader, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::default::formats::IsoMp4Reader;

use crate::{Error, Result};

/// Test/helper counter for how often [`decode_file`] opens a demuxer.
#[cfg(any(test, feature = "testutil"))]
pub static DECODE_FILE_CALLS: AtomicU64 = AtomicU64::new(0);

#[cfg(any(test, feature = "testutil"))]
pub fn reset_decode_file_calls() {
    DECODE_FILE_CALLS.store(0, Ordering::SeqCst);
}

#[cfg(any(test, feature = "testutil"))]
pub fn decode_file_calls() -> u64 {
    DECODE_FILE_CALLS.load(Ordering::SeqCst)
}

/// Fully decoded audio: interleaved stereo f32 at the file's native sample rate.
#[derive(Debug, Clone)]
pub struct AudioBuffer {
    pub sample_rate: u32,
    /// Number of frames (per-channel samples).
    pub frames: u64,
    /// Interleaved stereo, `len == frames * 2`.
    pub samples: Vec<f32>,
}

impl AudioBuffer {
    /// Mixdown of the whole buffer to mono.
    pub fn mono(&self) -> Vec<f32> {
        self.mono_range(0, self.frames)
    }

    /// Mixdown of frames `[start, start+len)` to mono. Clamps to buffer end.
    pub fn mono_range(&self, start: u64, len: u64) -> Vec<f32> {
        let start = start.min(self.frames);
        let end = start.saturating_add(len).min(self.frames);
        let n = (end - start) as usize;
        let mut out = Vec::with_capacity(n);
        let base = start as usize * 2;
        for i in 0..n {
            let l = self.samples[base + i * 2];
            let r = self.samples[base + i * 2 + 1];
            out.push(0.5 * (l + r));
        }
        out
    }
}

fn extension_lower(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
}

fn is_isomp4_extension(ext: &str) -> bool {
    // Match symphonia-format-isomp4's registered extensions (not raw `.aac`).
    matches!(ext, "m4a" | "mp4" | "m4b" | "m4p" | "m4r" | "m4v" | "mov")
}

/// Open a demuxer for `path`.
///
/// ISO BMFF (m4a/mp4/…) is opened via [`IsoMp4Reader`] directly. Symphonia's
/// generic probe searches for the `ftyp` marker at offset 4 and warns
/// `skipped 4 bytes of junk at 0` on every normal file — those bytes are the
/// atom size, not junk. Direct open avoids that false-positive WARN on each
/// prepare. Other formats still use the probe (with an extension hint).
fn open_format<'s>(
    path: &Path,
    mss: MediaSourceStream<'s>,
    fmt_opts: FormatOptions,
    meta_opts: MetadataOptions,
) -> Result<Box<dyn FormatReader + 's>> {
    let ext = extension_lower(path);
    if ext.as_deref().is_some_and(is_isomp4_extension) {
        match IsoMp4Reader::try_probe_new(mss, fmt_opts.clone()) {
            Ok(format) => return Ok(format),
            Err(e) => {
                let file = File::open(path).map_err(|io| {
                    Error::Decode(format!(
                        "isomp4 open failed for '{}' ({e}); re-open: {io}",
                        path.display()
                    ))
                })?;
                let mss = MediaSourceStream::new(Box::new(file), Default::default());
                return probe_format(path, mss, fmt_opts, meta_opts);
            }
        }
    }
    probe_format(path, mss, fmt_opts, meta_opts)
}

fn probe_format<'s>(
    path: &Path,
    mss: MediaSourceStream<'s>,
    fmt_opts: FormatOptions,
    meta_opts: MetadataOptions,
) -> Result<Box<dyn FormatReader + 's>> {
    let mut hint = Hint::new();
    if let Some(ext) = extension_lower(path) {
        hint.with_extension(&ext);
    }
    symphonia::default::get_probe()
        .probe(&hint, mss, fmt_opts, meta_opts)
        .map_err(|e| {
            let ext = extension_lower(path).unwrap_or_else(|| "(none)".into());
            Error::UnsupportedFormat(format!(
                "cannot probe '{}': {} (extension: {})",
                path.display(),
                e,
                ext
            ))
        })
}

const MAX_PREALLOC_FRAMES: u64 = 48_000 * 60 * 30;

#[derive(Clone, Copy)]
pub(crate) enum DecodeLimit {
    Frames(u64),
    Secs(f64),
}

type HeadCallback<'a> = Option<(f64, &'a mut dyn FnMut(AudioBuffer) -> Result<()>)>;

fn decode_native(
    path: &Path,
    limit: Option<DecodeLimit>,
    cancelled: &dyn Fn() -> bool,
    head: &mut HeadCallback<'_>,
) -> Result<AudioBuffer> {
    if cancelled() {
        return Err(Error::Engine("cancelled".into()));
    }
    let file = File::open(path)?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let fmt_opts = FormatOptions::default();
    let meta_opts = MetadataOptions::default();

    let mut format = open_format(path, mss, fmt_opts, meta_opts)?;

    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| Error::Decode(format!("no audio track in '{}'", path.display())))?;

    let track_id = track.id;
    let audio_params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.audio())
        .ok_or_else(|| {
            Error::Decode(format!(
                "missing audio codec parameters in '{}'",
                path.display()
            ))
        })?;

    if audio_params.sample_rate == Some(0) {
        return Err(Error::Decode(format!(
            "sample rate is 0 in '{}'",
            path.display()
        )));
    }

    let mut sample_rate = audio_params.sample_rate.filter(|&r| r > 0);
    let mut max_frames = match (&limit, sample_rate) {
        (Some(DecodeLimit::Frames(frames)), _) => Some((*frames).max(1)),
        (Some(DecodeLimit::Secs(secs)), Some(sr)) => {
            Some(((secs * f64::from(sr)).round() as u64).max(1))
        }
        _ => None,
    };

    let dec_opts = AudioDecoderOptions::default();
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(audio_params, &dec_opts)
        .map_err(|e| {
            Error::UnsupportedFormat(format!(
                "cannot create decoder for '{}': {}",
                path.display(),
                e
            ))
        })?;

    let mut fast_alac = match (audio_params.codec, &audio_params.extra_data) {
        (CODEC_ID_ALAC, Some(cookie)) => crate::alac::PacketDecoder::new(cookie),
        _ => None,
    };

    let capacity_frames = match (track.num_frames, max_frames) {
        (Some(n), Some(m)) => n.min(m),
        (Some(n), None) => n,
        (None, Some(m)) => m,
        (None, None) => 0,
    }
    .min(MAX_PREALLOC_FRAMES) as usize;
    let mut samples = Vec::with_capacity(capacity_frames.saturating_mul(2));
    let mut packet_buf = Vec::new();

    loop {
        if cancelled() {
            return Err(Error::Engine("cancelled".into()));
        }
        if let (Some((seconds, _)), Some(rate)) = (head.as_ref(), sample_rate) {
            let frames = (*seconds * f64::from(rate)).round() as usize;
            if samples.len() / 2 > frames {
                let (_, publish) = head.take().unwrap();
                publish(AudioBuffer {
                    sample_rate: rate,
                    frames: frames as u64,
                    samples: samples[..2 * frames].to_vec(),
                })?;
            }
        }
        if max_frames.is_some_and(|m| (samples.len() / 2) as u64 >= m) {
            break;
        }
        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            Err(SymphoniaError::ResetRequired) => break,
            Err(SymphoniaError::DecodeError(_)) => continue,
            // Any I/O error on the underlying file is not recoverable by
            // retrying next_packet(); treat it as end-of-stream.
            Err(SymphoniaError::IoError(_)) => break,
            Err(e) => {
                return Err(Error::Decode(format!(
                    "demux error in '{}': {}",
                    path.display(),
                    e
                )));
            }
        };

        if packet.track_id != track_id {
            continue;
        }

        if let (Some(fast), Some(_)) = (&mut fast_alac, sample_rate) {
            if fast.decode(&packet.data, &mut samples).is_some() {
                continue;
            }
        }

        match decoder.decode(&packet) {
            Ok(audio_buf) => {
                let rate = audio_buf.spec().rate();
                if rate == 0 {
                    return Err(Error::Decode(format!(
                        "decoded sample rate is 0 in '{}'",
                        path.display()
                    )));
                }
                if sample_rate.is_none() {
                    sample_rate = Some(rate);
                    if max_frames.is_none() {
                        if let Some(DecodeLimit::Secs(secs)) = &limit {
                            max_frames = Some(((secs * f64::from(rate)).round() as u64).max(1));
                        }
                    }
                }

                let channels = audio_buf.spec().channels().count();
                if channels == 0 {
                    continue;
                }

                audio_buf.copy_to_vec_interleaved(&mut packet_buf);
                append_as_stereo(&mut samples, &packet_buf, channels);
            }
            Err(SymphoniaError::DecodeError(_)) | Err(SymphoniaError::IoError(_)) => continue,
            Err(SymphoniaError::ResetRequired) => break,
            Err(e) => {
                return Err(Error::Decode(format!(
                    "decode error in '{}': {}",
                    path.display(),
                    e
                )));
            }
        }
    }

    if let Some(m) = max_frames {
        let max_samples = (m as usize).saturating_mul(2);
        if samples.len() > max_samples {
            samples.truncate(max_samples);
        }
    }

    let sample_rate = sample_rate.ok_or_else(|| {
        Error::Decode(format!(
            "could not determine sample rate for '{}'",
            path.display()
        ))
    })?;

    let frames = (samples.len() / 2) as u64;
    Ok(AudioBuffer {
        sample_rate,
        frames,
        samples,
    })
}

pub(crate) fn decode_file_bounded(
    path: &Path,
    limit: Option<DecodeLimit>,
    shutdown: Option<&AtomicBool>,
) -> Result<AudioBuffer> {
    decode_or_convert(
        path,
        limit,
        &|| shutdown.is_some_and(|flag| flag.load(Ordering::SeqCst)),
        &mut None,
    )
}

pub(crate) fn decode_with_head(
    path: &Path,
    shutdown: &AtomicBool,
    seconds: f64,
    publish: &mut dyn FnMut(AudioBuffer) -> Result<()>,
) -> Result<AudioBuffer> {
    decode_or_convert(
        path,
        None,
        &|| shutdown.load(Ordering::SeqCst),
        &mut Some((seconds, publish)),
    )
}

fn decode_or_convert(
    path: &Path,
    limit: Option<DecodeLimit>,
    cancelled: &dyn Fn() -> bool,
    head: &mut HeadCallback<'_>,
) -> Result<AudioBuffer> {
    #[cfg(any(test, feature = "testutil"))]
    DECODE_FILE_CALLS.fetch_add(1, Ordering::SeqCst);

    match decode_native(path, limit, cancelled, head) {
        Err(Error::UnsupportedFormat(why)) => {
            let converted = crate::convert::to_flac_cached(path)
                .map_err(|e| with_native_failure_context(e, &why))?;
            decode_native(&converted, limit, cancelled, head).map_err(|e| {
                Error::Decode(format!(
                    "'{}': native decode failed ({why}); ffmpeg conversion to '{}' \
                     succeeded but decoding the converted file also failed: {e}",
                    path.display(),
                    converted.display()
                ))
            })
        }
        other => other,
    }
}

/// Decode an entire audio file to stereo f32 at native sample rate.
///
/// Supported natively: MP3, AAC (m4a), ALAC (m4a), FLAC, Ogg Vorbis, WAV.
///
/// When ffmpeg is available on `PATH`, formats symphonia can't decode
/// directly (Opus, WMA, AIFF, APE, …) are transparently converted to FLAC
/// first and decoded from there; the converted file is cached under
/// [`crate::convert::cache_dir`] and reused on later calls. The track's
/// identity is always the original file at `path`: content hashing
/// ([`crate::cache::content_hash`]) and everything keyed by it
/// (`funkot-cache`, `labels.tsv`) never sees the converted file, only this
/// one. Without ffmpeg on `PATH`, such formats fail with
/// [`Error::UnsupportedFormat`].
pub fn decode_file(path: &Path) -> Result<AudioBuffer> {
    decode_file_bounded(path, None, None)
}

/// [`decode_file`] that gives up as soon as `cancelled` returns `true`, with
/// `Ok(None)`.
///
/// `cancelled` is asked before the file is opened and before each packet, so
/// a background decode can hand the CPU and the disk back within milliseconds.
/// An ffmpeg conversion that already started runs to its end.
pub fn decode_file_unless(
    path: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<AudioBuffer>> {
    let gave_up = std::cell::Cell::new(false);
    let decoded = decode_or_convert(
        path,
        None,
        &|| {
            gave_up.set(gave_up.get() || cancelled());
            gave_up.get()
        },
        &mut None,
    );
    if gave_up.get() {
        return Ok(None);
    }
    decoded.map(Some)
}

fn with_native_failure_context(e: Error, native_why: &str) -> Error {
    match e {
        Error::UnsupportedFormat(m) => {
            Error::UnsupportedFormat(format!("{m} (native decode also failed: {native_why})"))
        }
        Error::Decode(m) => Error::Decode(format!("{m} (native decode also failed: {native_why})")),
        other => other,
    }
}

fn append_as_stereo(dst: &mut Vec<f32>, interleaved: &[f32], channels: usize) {
    if channels == 0 || interleaved.is_empty() {
        return;
    }
    let frames = interleaved.len() / channels;
    match channels {
        1 => {
            for &s in &interleaved[..frames] {
                dst.push(s);
                dst.push(s);
            }
        }
        2 => {
            dst.extend_from_slice(&interleaved[..frames * 2]);
        }
        n => {
            for frame in 0..frames {
                let base = frame * n;
                dst.push(interleaved[base]);
                dst.push(interleaved[base + 1]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;
    use std::path::PathBuf;

    const SAMPLE_RATE: u32 = 44_100;
    const AMPLITUDE: f32 = 0.5;
    const FREQ_HZ: f32 = 440.0;
    const DURATION_SECS: f32 = 0.5;

    fn temp_wav_path(name: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "funkot_decode_{}_{}_{}.wav",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        path
    }

    fn write_sine_wav(path: &Path, channels: u16) {
        let spec = hound::WavSpec {
            channels,
            sample_rate: SAMPLE_RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).expect("create wav");
        let n_frames = (SAMPLE_RATE as f32 * DURATION_SECS) as u32;
        for i in 0..n_frames {
            let t = i as f32 / SAMPLE_RATE as f32;
            let s = (AMPLITUDE * (2.0 * PI * FREQ_HZ * t).sin() * i16::MAX as f32) as i16;
            for _ in 0..channels {
                writer.write_sample(s).expect("write sample");
            }
        }
        writer.finalize().expect("finalize wav");
    }

    fn rms(samples: &[f32]) -> f32 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum_sq: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
        (sum_sq / samples.len() as f64).sqrt() as f32
    }

    #[test]
    fn decode_stereo_sine_wav() {
        let path = temp_wav_path("stereo");
        write_sine_wav(&path, 2);

        let buf = decode_file(&path).expect("decode stereo wav");
        let _ = std::fs::remove_file(&path);

        let expected_frames = (SAMPLE_RATE as f32 * DURATION_SECS).round() as u64;
        assert_eq!(buf.sample_rate, SAMPLE_RATE);
        assert!(
            buf.frames.abs_diff(expected_frames) <= 1,
            "frames {} not within ±1 of {}",
            buf.frames,
            expected_frames
        );
        assert_eq!(buf.samples.len() as u64, buf.frames * 2);

        let expected_rms = 0.707 * AMPLITUDE;
        let actual_rms = rms(&buf.samples);
        let rel_err = (actual_rms - expected_rms).abs() / expected_rms;
        assert!(
            rel_err < 0.01,
            "RMS {actual_rms} vs expected {expected_rms} (rel err {rel_err})"
        );
    }

    #[test]
    fn decode_mono_wav_duplicates_to_stereo() {
        let path = temp_wav_path("mono");
        write_sine_wav(&path, 1);

        let buf = decode_file(&path).expect("decode mono wav");
        let _ = std::fs::remove_file(&path);

        assert_eq!(buf.sample_rate, SAMPLE_RATE);
        assert_eq!(buf.samples.len() as u64, buf.frames * 2);
        for frame in 0..buf.frames as usize {
            let l = buf.samples[frame * 2];
            let r = buf.samples[frame * 2 + 1];
            assert_eq!(l, r, "L != R at frame {frame}");
        }
    }

    #[test]
    fn mono_and_mono_range_clamping() {
        let buf = AudioBuffer {
            sample_rate: 48_000,
            frames: 4,
            samples: vec![1.0, 3.0, 2.0, 4.0, 0.0, 2.0, -2.0, 0.0],
        };

        assert_eq!(buf.mono(), vec![2.0, 3.0, 1.0, -1.0]);
        assert_eq!(buf.mono_range(1, 2), vec![3.0, 1.0]);
        assert!(buf.mono_range(10, 5).is_empty());
        assert_eq!(buf.mono_range(2, 100), vec![1.0, -1.0]);
        assert_eq!(buf.mono_range(u64::MAX - 1, 10), Vec::<f32>::new());
    }

    #[test]
    fn unsupported_format_returns_error() {
        let path = temp_wav_path("bogus");
        std::fs::write(&path, b"not an audio file at all").expect("write bogus");
        let err = decode_file(&path).expect_err("should fail");
        let _ = std::fs::remove_file(&path);
        let msg = match &err {
            Error::UnsupportedFormat(msg) | Error::Decode(msg) => msg,
            other => panic!("expected UnsupportedFormat or Decode, got {other}"),
        };
        assert!(msg.contains("bogus") || msg.contains("extension"));
    }

    #[test]
    fn isomp4_extension_detected() {
        assert!(is_isomp4_extension("m4a"));
        assert!(is_isomp4_extension("mp4"));
        assert!(!is_isomp4_extension("mp3"));
        assert!(!is_isomp4_extension("flac"));
        assert_eq!(
            extension_lower(Path::new("Track.M4A")).as_deref(),
            Some("m4a")
        );
    }

    #[test]
    fn head_is_published_once_before_eof_and_the_pcm_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("head.wav");
        let buf = crate::testutil::synth_track(180.0, 2, 2, 2, SAMPLE_RATE);
        crate::testutil::write_wav_file(File::create(&path).unwrap(), &buf).unwrap();
        let expected = decode_file(&path).unwrap();
        let shutdown = AtomicBool::new(false);
        let mut heads = Vec::new();
        let full = decode_with_head(&path, &shutdown, 0.5, &mut |head| {
            heads.push(head);
            Ok(())
        })
        .unwrap();
        assert_eq!(heads.len(), 1);
        assert_eq!(heads[0].samples, expected.samples[..SAMPLE_RATE as usize]);
        assert_eq!(full.samples, expected.samples);
        assert!(decode_with_head(&path, &shutdown, 0.5, &mut |_| {
            shutdown.store(true, Ordering::SeqCst);
            Ok(())
        })
        .is_err());
    }

    #[test]
    fn decode_file_bounded_caps_frames_and_honors_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bounded.wav");
        let buf = crate::testutil::synth_track(180.0, 2, 2, 2, SAMPLE_RATE);
        crate::testutil::write_wav_file(File::create(&path).unwrap(), &buf).unwrap();

        let limited = decode_file_bounded(&path, Some(DecodeLimit::Frames(1234)), None).unwrap();
        assert_eq!(limited.frames, 1234);
        assert_eq!(limited.samples.len(), 1234 * 2);

        let secs = decode_file_bounded(&path, Some(DecodeLimit::Secs(0.5)), None).unwrap();
        assert_eq!(secs.frames, (SAMPLE_RATE as f64 * 0.5).round() as u64);

        let shutdown = AtomicBool::new(true);
        let err = decode_file_bounded(&path, None, Some(&shutdown)).unwrap_err();
        assert!(matches!(err, Error::Engine(_)));
    }

    #[test]
    fn decode_file_unless_stops_midway_and_otherwise_matches_decode_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unless.wav");
        let buf = crate::testutil::synth_track(180.0, 2, 2, 2, SAMPLE_RATE);
        crate::testutil::write_wav_file(File::create(&path).unwrap(), &buf).unwrap();

        let whole = decode_file_unless(&path, &|| false).unwrap().unwrap();
        assert_eq!(whole.samples, decode_file(&path).unwrap().samples);

        let asked = std::cell::Cell::new(0);
        let stopped = decode_file_unless(&path, &|| {
            asked.set(asked.get() + 1);
            asked.get() == 4
        });
        assert!(stopped.unwrap().is_none());
        assert_eq!(
            asked.get(),
            4,
            "nothing is decoded after the request to stop"
        );

        let missing = dir.path().join("missing.wav");
        assert!(decode_file_unless(&missing, &|| false).is_err());
    }
}
