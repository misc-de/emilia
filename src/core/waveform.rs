//! Waveform decoding and destructive region-cut for the recording editor.
//!
//! Recordings are short per-song captures, so the cut decodes the whole file to
//! interleaved S16 PCM in memory, drops the marked ranges, and re-encodes to the
//! same codec (MP3 / FLAC / Ogg-Opus). AAC has no reliably working encoder/muxer
//! across GStreamer installs, so an AAC source is rewritten as MP3 — its
//! extension (and thus path) then changes. The caller updates the DB row.

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSrc};
use std::path::{Path, PathBuf};

/// Outcome of a cut: the (possibly changed) file path and the new duration (ms).
pub struct CutResult {
    pub path: PathBuf,
    pub duration_ms: i64,
}

/// Hard ceiling on the decoded PCM held in memory: 512 MB, i.e. ~100 minutes of
/// 44.1 kHz mono (waveform) or ~50 minutes stereo (cut).
///
/// The module is written for short per-song captures, but nothing *enforced*
/// that — pointing the editor at a long recording decoded until the allocator
/// (or, on the phone, the OOM killer) gave up. Comfortably above any real
/// recording, and a clean error instead of a dead process beyond it.
const MAX_PCM_SAMPLES: usize = 256 * 1024 * 1024;

/// Decodes `path` into `buckets` mono peak amplitudes (0.0–1.0) for the waveform
/// display, plus the total duration in seconds. Synchronous — run off the UI thread.
pub fn decode_peaks(path: &Path, buckets: usize) -> Result<(Vec<f32>, f64)> {
    let _ = gst::init();
    let buckets = buckets.max(1);
    let (samples, rate, _ch) = decode_pcm(path, true)?;
    if samples.is_empty() || rate == 0 {
        bail!("no audio decoded");
    }
    let duration = samples.len() as f64 / f64::from(rate);
    let mut peaks = vec![0.0f32; buckets];
    let n = samples.len();
    for (i, s) in samples.iter().enumerate() {
        let b = (i * buckets / n).min(buckets - 1);
        let a = f32::from(s.unsigned_abs()) / f32::from(i16::MAX);
        if a > peaks[b] {
            peaks[b] = a;
        }
    }
    Ok((peaks, duration))
}

/// Analysis frame and silence thresholds for [`snap_to_silence`].
const SNAP_HOP_SECS: f64 = 0.02;
/// A hop counts as "silence" when it sits clearly below the window's median
/// loudness — a real dip, not just a soft passage.
const SNAP_SILENCE_FACTOR: f32 = 0.35;
/// …or below this absolute RMS (≈ −34 dBFS), whichever is larger, so a loud
/// crossfade (no true gap) never triggers a false snap.
const SNAP_ABS_FLOOR: f32 = 0.02;

/// Decodes `path` (a short window cut from a stream buffer) to mono PCM and
/// returns the time — in seconds from the start of `path` — of the silence gap
/// closest to `target_secs`. Used to snap a raw ICY cut point onto the actual
/// quiet point between songs. Returns `None` when the window has no genuine
/// silence dip (e.g. a crossfade), so the caller keeps the raw ICY offset.
/// Synchronous — run off the UI thread.
pub fn snap_to_silence(path: &Path, target_secs: f64) -> Option<f64> {
    let _ = gst::init();
    let (samples, rate, _ch) = decode_pcm(path, true).ok()?;
    if samples.is_empty() || rate == 0 {
        return None;
    }
    let hop = ((f64::from(rate) * SNAP_HOP_SECS) as usize).max(1);
    // Short-term RMS per hop, normalised to 0.0–1.0.
    let rms: Vec<f32> = samples
        .chunks(hop)
        .map(|frame| {
            let sum: f64 = frame
                .iter()
                .map(|&s| {
                    let v = f64::from(s);
                    v * v
                })
                .sum();
            ((sum / frame.len() as f64).sqrt() as f32) / f32::from(i16::MAX)
        })
        .collect();
    if rms.len() < 3 {
        return None;
    }
    // Threshold from the window's own loudness: loud material (crossfade) keeps a
    // high bar that a mere soft passage can't clear, while a quiet window still
    // has the absolute floor to catch its gaps.
    let mut sorted = rms.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median = sorted[sorted.len() / 2];
    let threshold = (median * SNAP_SILENCE_FACTOR).max(SNAP_ABS_FLOOR);
    // Among the silent hops, the one nearest the raw ICY marker: trust the
    // metadata's rough location and snap only to the local gap.
    let target_hop = (target_secs / SNAP_HOP_SECS).max(0.0) as usize;
    let best = rms
        .iter()
        .enumerate()
        .filter(|&(_, &r)| r < threshold)
        .min_by_key(|(i, _)| i.abs_diff(target_hop))?;
    Some(best.0 as f64 * SNAP_HOP_SECS + SNAP_HOP_SECS / 2.0)
}

/// Removes the given time ranges (seconds) from the recording, re-encoding to the
/// same codec (AAC → MP3), and writes the result. Returns the final path and the
/// new duration. Tags are re-applied best-effort. The caller overwrites the row.
pub fn cut(
    path: &Path,
    cut_ranges: &[(f64, f64)],
    artist: Option<&str>,
    title: &str,
    album: Option<&str>,
) -> Result<CutResult> {
    let _ = gst::init();
    if cut_ranges.is_empty() {
        bail!("no cut ranges");
    }

    let (samples, rate, channels) = decode_pcm(path, false)?;
    if samples.is_empty() || rate == 0 || channels == 0 {
        bail!("no audio decoded");
    }
    let ch = channels as usize;
    let frames = samples.len() / ch;
    let to_frame = |t: f64| ((t.max(0.0) * f64::from(rate)).round() as usize).min(frames);

    // Marked ranges → frame ranges, sorted + merged.
    let mut cuts: Vec<(usize, usize)> = cut_ranges
        .iter()
        .map(|&(a, b)| {
            let (a, b) = if a <= b { (a, b) } else { (b, a) };
            (to_frame(a), to_frame(b))
        })
        .filter(|&(a, b)| b > a)
        .collect();
    cuts.sort_by_key(|r| r.0);

    // Keep = complement of the merged cuts within [0, frames]. Size the buffer
    // to what actually survives rather than to the full input: the merged ranges
    // are disjoint and clamped to `frames`, so this is exact — and on a long
    // recording it saves holding a second full-size copy of the audio.
    let merged = merge_ranges(&cuts);
    let cut_frames: usize = merged.iter().map(|&(a, b)| b.saturating_sub(a)).sum();
    let mut kept: Vec<i16> = Vec::with_capacity(frames.saturating_sub(cut_frames) * ch);
    let mut cursor = 0usize;
    for (a, b) in merged {
        if a > cursor {
            kept.extend_from_slice(&samples[cursor * ch..a * ch]);
        }
        cursor = cursor.max(b);
    }
    if cursor < frames {
        kept.extend_from_slice(&samples[cursor * ch..frames * ch]);
    }
    // The source PCM is no longer needed, and `encode_pcm` below allocates
    // another copy of `kept` as bytes — release it before that peak, not at the
    // end of the function.
    drop(samples);
    if kept.is_empty() {
        bail!("the cut would remove the whole recording");
    }

    let kept_frames = kept.len() / ch;
    let duration_ms = (kept_frames as f64 / f64::from(rate) * 1000.0).round() as i64;

    // Encoder by source container; AAC has no working encoder here → MP3.
    let src_ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("mp3")
        .to_ascii_lowercase();
    let (out_ext, enc): (&str, &str) = match src_ext.as_str() {
        "flac" => ("flac", "flacenc"),
        "ogg" | "oga" | "opus" => ("ogg", "opusenc ! oggmux"),
        // mp3 + aac/m4a/unknown all go to MP3 (lame is universally available).
        _ => ("mp3", "lamemp3enc"),
    };
    let out_path = path.with_extension(out_ext);
    let tmp = path.with_extension(format!("{out_ext}.emilia-cut"));

    encode_pcm(&kept, rate, channels, enc, &tmp)
        .with_context(|| format!("encoding the edited recording ({out_ext}) failed"))?;

    // Place the result. If the extension changed (AAC → MP3), drop the original.
    if out_path != path {
        let _ = std::fs::remove_file(path);
    }
    std::fs::rename(&tmp, &out_path)
        .or_else(|_| {
            std::fs::copy(&tmp, &out_path)
                .map(|_| ())
                .and_then(|_| std::fs::remove_file(&tmp))
        })
        .context("failed to write the edited recording")?;

    reembed_tags(&out_path, out_ext, artist, title, album);
    Ok(CutResult {
        path: out_path,
        duration_ms,
    })
}

/// Decodes `path` to interleaved S16 PCM. With `mono`, downmixes to one channel
/// (waveform); otherwise keeps the native channel count (cut). Returns
/// (samples, rate, channels).
fn decode_pcm(path: &Path, mono: bool) -> Result<(Vec<i16>, u32, u32)> {
    let caps = if mono {
        "audio/x-raw,format=S16LE,channels=1,layout=interleaved"
    } else {
        "audio/x-raw,format=S16LE,layout=interleaved"
    };
    let desc = format!(
        "filesrc name=src ! decodebin ! audioconvert ! audioresample ! \
         {caps} ! appsink name=sink sync=false"
    );
    let pipeline = gst::parse::launch(&desc)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
    pipeline
        .by_name("src")
        .context("no filesrc")?
        .set_property("location", path.to_string_lossy().as_ref());
    let appsink = pipeline
        .by_name("sink")
        .context("no appsink")?
        .downcast::<AppSink>()
        .map_err(|_| anyhow!("sink is not an appsink"))?;

    pipeline
        .set_state(gst::State::Playing)
        .context("failed to start the decode pipeline")?;

    let mut samples: Vec<i16> = Vec::new();
    let mut rate = 0u32;
    let mut channels = 0u32;
    let bus = pipeline.bus().context("no bus")?;
    loop {
        // An error (data nothing can decode) reaches only the bus, the sink would
        // wait for its next buffer forever: look there whenever none comes.
        let Some(sample) = appsink.try_pull_sample(gst::ClockTime::from_mseconds(200)) else {
            if appsink.is_eos() {
                break;
            }
            if let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error]) {
                let _ = pipeline.set_state(gst::State::Null);
                if let gst::MessageView::Error(e) = msg.view() {
                    bail!("could not decode {}: {}", path.display(), e.error());
                }
            }
            continue;
        };
        if rate == 0
            && let Some(s) = sample
                .caps()
                .and_then(|c| c.structure(0).map(|s| s.to_owned()))
        {
            rate = s.get::<i32>("rate").unwrap_or(0).max(0) as u32;
            channels = s.get::<i32>("channels").unwrap_or(0).max(0) as u32;
        }
        if let Some(buf) = sample.buffer()
            && let Ok(map) = buf.map_readable()
        {
            let data = map.as_slice();
            if samples.len() + data.len() / 2 > MAX_PCM_SAMPLES {
                let _ = pipeline.set_state(gst::State::Null);
                bail!("recording is too long to edit (over {MAX_PCM_SAMPLES} samples)");
            }
            samples.reserve(data.len() / 2);
            for c in data.as_chunks::<2>().0 {
                samples.push(i16::from_le_bytes(*c));
            }
        }
    }
    let _ = pipeline.set_state(gst::State::Null);
    Ok((samples, rate, channels))
}

/// Pushes interleaved S16 PCM through `appsrc ! audioconvert ! {enc} ! filesink`
/// and waits for EOS (or an encoder error) on the bus.
fn encode_pcm(samples: &[i16], rate: u32, channels: u32, enc: &str, out: &Path) -> Result<()> {
    let desc =
        format!("appsrc name=src ! audioconvert ! audioresample ! {enc} ! filesink name=sink");
    let pipeline = gst::parse::launch(&desc)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
    let appsrc = pipeline
        .by_name("src")
        .context("no appsrc")?
        .downcast::<AppSrc>()
        .map_err(|_| anyhow!("src is not an appsrc"))?;
    pipeline
        .by_name("sink")
        .context("no filesink")?
        .set_property("location", out.to_string_lossy().as_ref());

    let caps = gst::Caps::builder("audio/x-raw")
        .field("format", "S16LE")
        .field("layout", "interleaved")
        .field("rate", rate as i32)
        .field("channels", channels as i32)
        .build();
    appsrc.set_caps(Some(&caps));
    appsrc.set_property("format", gst::Format::Time);
    appsrc.set_is_live(false);
    appsrc.set_property("block", true);

    pipeline
        .set_state(gst::State::Playing)
        .context("failed to start the encode pipeline")?;

    // One buffer with the whole kept PCM (recordings are short). PTS/duration are
    // set so timestamp-sensitive encoders/muxers are happy.
    let frames = (samples.len() / channels.max(1) as usize) as u64;
    let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let mut buffer = gst::Buffer::from_mut_slice(bytes);
    {
        let b = buffer.get_mut().expect("fresh buffer is writable");
        b.set_pts(gst::ClockTime::ZERO);
        b.set_duration(gst::ClockTime::from_nseconds(
            frames * 1_000_000_000 / u64::from(rate.max(1)),
        ));
    }
    appsrc
        .push_buffer(buffer)
        .map_err(|e| anyhow!("pushing PCM failed: {e:?}"))?;
    appsrc
        .end_of_stream()
        .map_err(|e| anyhow!("signalling EOS failed: {e:?}"))?;

    let bus = pipeline.bus().context("no bus")?;
    let result = match bus.timed_pop_filtered(
        gst::ClockTime::from_seconds(120),
        &[gst::MessageType::Eos, gst::MessageType::Error],
    ) {
        Some(msg) => match msg.view() {
            gst::MessageView::Error(e) => Err(anyhow!("encoder error: {}", e.error())),
            _ => Ok(()),
        },
        None => Err(anyhow!("the encoder timed out")),
    };
    let _ = pipeline.set_state(gst::State::Null);
    result
}

/// Merges a sorted list of `[start, end)` frame ranges.
fn merge_ranges(sorted: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    for &(a, b) in sorted {
        if let Some(last) = out.last_mut()
            && a <= last.1
        {
            last.1 = last.1.max(b);
            continue;
        }
        out.push((a, b));
    }
    out
}

/// Re-applies artist/title/album to the freshly encoded file (best effort). The
/// in-app cover survives via the cover cache (keyed by artist+title), so it is
/// not re-embedded here.
fn reembed_tags(path: &Path, ext: &str, artist: Option<&str>, title: &str, album: Option<&str>) {
    use lofty::config::WriteOptions;
    use lofty::prelude::{Accessor, TagExt};
    use lofty::tag::{Tag, TagType};

    let tag_type = match ext {
        "mp3" => TagType::Id3v2,
        "flac" | "ogg" | "oga" | "opus" => TagType::VorbisComments,
        _ => return,
    };
    let mut tag = Tag::new(tag_type);
    tag.set_title(title.to_string());
    if let Some(a) = artist.filter(|a| !a.trim().is_empty()) {
        tag.set_artist(a.to_string());
    }
    if let Some(al) = album.filter(|a| !a.trim().is_empty()) {
        tag.set_album(al.to_string());
    }
    if let Err(e) = tag.save_to_path(path, WriteOptions::default()) {
        tracing::debug!(
            "Could not re-tag the edited recording {}: {e}",
            path.display()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undecodable_data_is_an_error_and_no_endless_wait() {
        let path = std::env::temp_dir().join(format!("emilia_undecodable_{}", std::process::id()));
        std::fs::write(&path, vec![b'x'; 100_000]).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let file = path.clone();
        std::thread::spawn(move || {
            let _ = gst::init();
            let _ = tx.send((
                decode_pcm(&file, true).is_err(),
                snap_to_silence(&file, 1.0),
            ));
        });
        let result = rx.recv_timeout(std::time::Duration::from_secs(10));
        let _ = std::fs::remove_file(&path);
        assert_eq!(result.expect("still waiting"), (true, None));
    }

    #[test]
    fn decodes_a_file_to_its_end() {
        // One second of a 1 kHz square wave, 8 kHz mono
        let pcm: Vec<u8> = (0..8000)
            .flat_map(|i| (if i % 8 < 4 { 8000i16 } else { -8000 }).to_le_bytes())
            .collect();
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + pcm.len() as u32).to_le_bytes());
        wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
        wav.extend(8000u32.to_le_bytes());
        wav.extend(16000u32.to_le_bytes());
        wav.extend(b"\x02\0\x10\0data");
        wav.extend((pcm.len() as u32).to_le_bytes());
        wav.extend(&pcm);
        let path = std::env::temp_dir().join(format!("emilia_decode_{}.wav", std::process::id()));
        std::fs::write(&path, wav).unwrap();
        let _ = gst::init();
        let decoded = decode_pcm(&path, true);
        let _ = std::fs::remove_file(&path);
        let (samples, rate, channels) = decoded.unwrap();
        assert_eq!((samples.len(), rate, channels), (8000, 8000, 1));
        assert_eq!((samples[0], samples[4]), (8000, -8000));
    }
}
