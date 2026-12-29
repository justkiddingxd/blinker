//! MP4 writer on ffmpeg: one H.264 / HEVC video track plus any number of AAC
//! audio tracks. Everything goes down one pipe as an uncompressed Matroska
//! stream, so every frame and every piece of sound keeps its own time.

use crate::media::{Error, Result};
use crate::win::ffmpeg;
use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

pub const AUDIO_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u32 = 2;

/// 100 ns units per second (the time base shared with the Windows build).
pub const HNS: i64 = 10_000_000;

/// How far ahead of the video the sound is fed when a file is written offline.
pub const AUDIO_LEAD: i64 = HNS / 2;

#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Codec {
    H264,
    Hevc,
    /// Not written on Linux: H.264 instead.
    Av1,
}

/// A hardware H.265 encoder exists (checked once).
pub fn hevc_available() -> bool {
    ffmpeg::encoder(true, 1920, 1080).is_some()
}

#[allow(dead_code)]
pub fn has_codec(codec: Codec, _encoder: bool) -> bool {
    match codec {
        Codec::H264 => true,
        Codec::Hevc => hevc_available(),
        Codec::Av1 => false,
    }
}

#[derive(Clone, Copy)]
pub struct VideoSpec {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Mean bitrate, bits per second (unused in quality mode).
    pub bitrate: u32,
    pub codec: Codec,
    /// Constant quality 1..100 (like CRF): size follows how much moves.
    pub quality: Option<u32>,
    /// Keyframe interval (seeking / trimming precision).
    pub keyframe_secs: u32,
}

// ---------------------------------------------------------------------------
// The Matroska stream

/// An element: its id, its size, its content.
fn el(id: &[u8], body: &[u8]) -> Vec<u8> {
    let mut out = id.to_vec();
    out.extend_from_slice(&(0x0100_0000_0000_0000u64 | body.len() as u64).to_be_bytes());
    out.extend_from_slice(body);
    out
}

fn uint(id: &[u8], v: u64) -> Vec<u8> {
    el(id, &v.to_be_bytes())
}

/// Matroska time units per second: a tenth of a millisecond.
const TICK: i64 = HNS / 10_000;

fn head(video: Option<&VideoSpec>, tracks: usize) -> Vec<u8> {
    let mut out = el(&[0x1A, 0x45, 0xDF, 0xA3], &[el(&[0x42, 0x82], b"matroska"), uint(&[0x42, 0x87], 4), uint(&[0x42, 0x85], 2)].concat());
    // the segment goes on until the pipe closes
    out.extend_from_slice(&[0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
    out.extend(el(&[0x15, 0x49, 0xA9, 0x66], &uint(&[0x2A, 0xD7, 0xB1], TICK as u64 * 100)));
    let mut list = Vec::new();
    if let Some(v) = video {
        let picture = [uint(&[0xB0], v.width as u64), uint(&[0xBA], v.height as u64), el(&[0x2E, 0xB5, 0x24], b"BGRA")].concat();
        let frame = 1_000_000_000 / v.fps.max(1) as u64;
        list.extend(el(&[0xAE], &[uint(&[0xD7], 1), uint(&[0x73, 0xC5], 1), uint(&[0x83], 1), el(&[0x86], b"V_UNCOMPRESSED"), uint(&[0x23, 0xE3, 0x83], frame), el(&[0xE0], &picture)].concat()));
    }
    for i in 0..tracks as u64 {
        let sound = [el(&[0xB5], &(AUDIO_RATE as f64).to_be_bytes()), uint(&[0x9F], AUDIO_CHANNELS as u64), uint(&[0x62, 0x64], 16)].concat();
        list.extend(el(&[0xAE], &[uint(&[0xD7], i + 2), uint(&[0x73, 0xC5], i + 2), uint(&[0x83], 2), el(&[0x86], b"A_PCM/INT/LIT"), el(&[0xE1], &sound)].concat()));
    }
    out.extend(el(&[0x16, 0x54, 0xAE, 0x6B], &list));
    out
}

/// What comes before a block's data: a cluster of its own with its time.
fn block_head(track: u8, t: i64, len: usize) -> Vec<u8> {
    let size = |n: usize| 0x0100_0000_0000_0000u64 | n as u64;
    let time = uint(&[0xE7], (t.max(0) / TICK) as u64);
    let block = 4 + len;
    let mut out = vec![0x1F, 0x43, 0xB6, 0x75];
    out.extend_from_slice(&size(time.len() + 9 + block).to_be_bytes());
    out.extend(time);
    out.push(0xA3);
    out.extend_from_slice(&size(block).to_be_bytes());
    // track, time within the cluster, a keyframe
    out.extend_from_slice(&[0x80 | track, 0, 0, 0x80]);
    out
}

// ---------------------------------------------------------------------------

enum Data {
    Frame(Arc<Vec<u8>>),
    Sound(Vec<u8>),
}

struct Queue {
    list: VecDeque<(u8, i64, Data)>,
    /// Frames waiting in `list`.
    frames: usize,
    ended: bool,
    /// ffmpeg is gone: nothing more to write to.
    broken: bool,
    dropped: u64,
}

struct Shared {
    q: Mutex<Queue>,
    cv: Condvar,
}

/// Frames waiting for ffmpeg at most: a live capture then loses the next
/// one, a file being written waits.
const WAITING: usize = 6;

struct Running {
    child: Child,
    writer: JoinHandle<()>,
    err: JoinHandle<Vec<u8>>,
}

pub struct Encoder {
    shared: Arc<Shared>,
    run: Mutex<Option<Running>>,
    live: bool,
    frame_len: usize,
    path: PathBuf,
}

fn write_all(s: &Shared, mut pipe: ChildStdin, head: Vec<u8>) {
    let mut ok = pipe.write_all(&head).is_ok();
    while ok {
        let (track, t, data) = {
            let mut q = s.q.lock().unwrap();
            loop {
                if let Some(x) = q.list.pop_front() {
                    if matches!(x.2, Data::Frame(_)) {
                        q.frames -= 1;
                    }
                    break x;
                }
                if q.ended {
                    return;
                }
                q = s.cv.wait(q).unwrap();
            }
        };
        s.cv.notify_all();
        let bytes: &[u8] = match &data {
            Data::Frame(f) => f,
            Data::Sound(b) => b,
        };
        ok = pipe.write_all(&block_head(track, t, bytes.len())).and_then(|_| pipe.write_all(bytes)).is_ok();
    }
    s.q.lock().unwrap().broken = true;
    s.cv.notify_all();
}

impl Encoder {
    /// For a recording or the replay: frames come live from a capture.
    pub fn live(path: &Path, video: &VideoSpec, audio_tracks: usize, device: &()) -> Result<Self> {
        Self::new(path, Some(video), audio_tracks, Some(device))
    }

    /// `device`: frames come live from a capture (a slow frame is dropped
    /// rather than waited for). Without it, every frame is written.
    pub fn new(path: &Path, video: Option<&VideoSpec>, audio_tracks: usize, device: Option<&()>) -> Result<Self> {
        let live = device.is_some();
        let mut c = ffmpeg::command("ffmpeg").map_err(Error::new)?;
        let enc = match video {
            Some(v) => {
                let e = ffmpeg::encoder(v.codec == Codec::Hevc, v.width, v.height);
                Some(e.ok_or_else(|| Error::new(crate::i18n::l("у ffmpeg нет кодировщика видео (libx264)", "ffmpeg has no video encoder (libx264)")))?)
            }
            None => None,
        };
        if let Some(e) = &enc {
            c.args(e.global());
        }
        c.args(["-y", "-probesize", "32", "-analyzeduration", "0", "-f", "matroska", "-i", "pipe:0", "-map", "0", "-max_muxing_queue_size", "4096"]);
        if let (Some(e), Some(v)) = (&enc, video) {
            c.args(e.options(v.quality, v.bitrate, live)).args(ffmpeg::vfr());
            c.args(["-force_key_frames", &format!("expr:gte(t,n_forced*{})", v.keyframe_secs.max(1))]);
        }
        if audio_tracks > 0 {
            c.args(["-c:a", "aac", "-b:a", "160k"]);
        }
        if video.is_some() && !live {
            c.args(["-movflags", "+faststart"]);
        }
        c.args(["-f", "mp4"]).arg(path).stdin(Stdio::piped());
        let mut child = c.spawn().map_err(|e| Error::new(format!("ffmpeg: {e}")))?;
        let (stdin, stderr) = (child.stdin.take(), child.stderr.take());
        let shared = Arc::new(Shared { q: Mutex::new(Queue { list: VecDeque::new(), frames: 0, ended: false, broken: false, dropped: 0 }), cv: Condvar::new() });
        let (s, first) = (shared.clone(), head(video, audio_tracks));
        let writer = std::thread::spawn(move || {
            if let Some(p) = stdin {
                write_all(&s, p, first);
            }
        });
        let err = std::thread::spawn(move || {
            let mut out = Vec::new();
            if let Some(mut e) = stderr {
                let _ = std::io::Read::read_to_end(&mut e, &mut out);
            }
            out
        });
        Ok(Self {
            shared,
            run: Mutex::new(Some(Running { child, writer, err })),
            live,
            frame_len: video.map_or(0, |v| v.width as usize * v.height as usize * 4),
            path: path.to_path_buf(),
        })
    }

    fn push(&self, track: u8, t: i64, data: Data) -> Result<()> {
        let mut q = self.shared.q.lock().unwrap();
        if matches!(data, Data::Frame(_)) {
            while q.frames >= WAITING && !q.broken {
                if self.live {
                    q.dropped += 1;
                    return Ok(());
                }
                q = self.shared.cv.wait(q).unwrap();
            }
            q.frames += 1;
        }
        if q.broken || q.ended {
            return Err(Error::new("ffmpeg ended early"));
        }
        q.list.push_back((track, t, data));
        drop(q);
        self.shared.cv.notify_all();
        Ok(())
    }

    /// One captured frame (exactly the video size).
    pub fn write_texture(&self, frame: &super::video::Frame, t: i64, _dur: i64) -> Result<()> {
        if frame.data.len() != self.frame_len {
            return Err(Error::new("a frame of another size"));
        }
        self.push(1, t, Data::Frame(frame.data.clone()))
    }

    /// One frame from memory: top-down BGRA rows of `width * 4` bytes.
    pub fn write_bgra(&self, data: &[u8], t: i64, _dur: i64) -> Result<()> {
        if data.len() != self.frame_len {
            return Err(Error::new("a frame of another size"));
        }
        self.push(1, t, Data::Frame(Arc::new(data.to_vec())))
    }

    /// Interleaved stereo 16-bit PCM at 48 kHz starting at `t`.
    pub fn write_audio(&self, track: usize, pcm: &[i16], t: i64) -> Result<()> {
        if pcm.is_empty() {
            return Ok(());
        }
        self.push(track as u8 + 2, t, Data::Sound(pcm.iter().flat_map(|s| s.to_le_bytes()).collect()))
    }

    /// No more sound will come (ffmpeg holds nothing back for it).
    pub fn end_audio(&self) -> Result<()> {
        Ok(())
    }

    pub fn finish(&self) -> Result<()> {
        self.finish_part()?;
        crate::strip::file(&self.path);
        Ok(())
    }

    /// Finished as a piece of something bigger (a replay segment): its
    /// metadata stays, the file made from the pieces loses it.
    pub fn finish_part(&self) -> Result<()> {
        let Some(mut r) = self.run.lock().unwrap().take() else { return Ok(()) };
        self.shared.q.lock().unwrap().ended = true;
        self.shared.cv.notify_all();
        // the pipe closes as the writer ends, and ffmpeg finishes the file
        let _ = r.writer.join();
        let status = r.child.wait().map_err(|e| Error::new(e.to_string()))?;
        let err = r.err.join().unwrap_or_default();
        let dropped = self.shared.q.lock().unwrap().dropped;
        if dropped > 0 {
            crate::config::log::info(format!("video encoder: {dropped} frames dropped, it couldn't keep up"));
        }
        if status.success() { Ok(()) } else { Err(Error::new(format!("ffmpeg: {}", ffmpeg::tail(&err)))) }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // never finished: given up on
        if let Some(mut r) = self.run.lock().unwrap().take() {
            let _ = r.child.kill();
            let mut q = self.shared.q.lock().unwrap();
            q.ended = true;
            q.list.clear();
            q.frames = 0;
            drop(q);
            self.shared.cv.notify_all();
            let _ = r.writer.join();
            let _ = r.child.wait();
        }
    }
}

// ---------------------------------------------------------------------------
// The replay's segments

/// A segment's compressed frames: (time, a keyframe) and where the last ends.
fn packets(path: &Path) -> Result<(Vec<(i64, bool)>, i64)> {
    let mut c = ffmpeg::command("ffprobe").map_err(Error::new)?;
    c.args(["-select_streams", "v:0", "-show_entries", "packet=pts_time,duration_time,flags", "-of", "json"]).arg(path);
    let out = ffmpeg::run(c).map_err(Error::new)?;
    let v: serde_json::Value = serde_json::from_slice(&out).map_err(|e| Error::new(e.to_string()))?;
    let hns = |v: Option<&serde_json::Value>| v.and_then(|v| v.as_str()).and_then(|s| s.parse::<f64>().ok()).map(|s| (s * HNS as f64).round() as i64);
    let (mut list, mut end) = (Vec::new(), 0);
    for p in v["packets"].as_array().into_iter().flatten() {
        let Some(t) = hns(p.get("pts_time")) else { continue };
        end = end.max(t + hns(p.get("duration_time")).unwrap_or(0));
        list.push((t, p["flags"].as_str().is_some_and(|f| f.starts_with('K'))));
    }
    Ok((list, end))
}

/// Instant replay: the stretch of `segs` (path, start on the replay clock) to
/// save: (first keyframe at or after `from`, length up to `to`).
pub fn scan_segments(segs: &[(PathBuf, i64)], from: i64, to: i64) -> Result<(i64, i64)> {
    let mut base = None;
    let mut last = 0;
    for (path, start) in segs {
        let (list, end) = packets(path)?;
        if base.is_none() {
            base = list.iter().filter(|(_, key)| *key).map(|(t, _)| start + t).find(|t| *t >= from && *t < to);
        }
        last = last.max(start + end);
    }
    let base = base.ok_or_else(|| Error::new(crate::i18n::l("буфер повтора ещё пуст", "the replay buffer is still empty")))?;
    Ok((base, last.min(to) - base))
}

/// Writes `dst` from the segments' video (copied, not re-encoded) between
/// `base` and `end`, with one AAC track per `pcm` (stereo, starting at `base`).
pub fn remux_segments(segs: &[(PathBuf, i64)], dst: &Path, base: i64, end: i64, pcm: &[Vec<i16>]) -> Result<()> {
    let dir = std::env::temp_dir().join(format!("blinker-remux-{}-{}", std::process::id(), base));
    std::fs::create_dir_all(&dir).map_err(|e| Error::new(e.to_string()))?;
    let r = remux_in(&dir, segs, dst, base, end, pcm);
    let _ = std::fs::remove_dir_all(&dir);
    r
}

fn remux_in(dir: &Path, segs: &[(PathBuf, i64)], dst: &Path, base: i64, end: i64, pcm: &[Vec<i16>]) -> Result<()> {
    let io = |e: std::io::Error| Error::new(e.to_string());
    let secs = |t: i64| format!("{:.6}", t as f64 / HNS as f64);
    // the ones `base` and `end` leave something of
    let next = |i: usize| segs.get(i + 1).map_or(i64::MAX, |s| s.1);
    let used: Vec<usize> = (0..segs.len()).filter(|&i| next(i) > base && segs[i].1 < end).collect();
    let mut list = String::from("ffconcat version 1.0\n");
    for &i in &used {
        let (path, start) = &segs[i];
        list += &format!("file '{}'\n", path.to_string_lossy().replace('\\', "/").replace('\'', "'\\''"));
        let begin = base.max(*start);
        if begin > *start {
            // a hair later: the keyframe at `base` is found, not the one before
            list += &format!("inpoint {}\n", secs(begin - start + HNS / 1000));
        }
        let stop = next(i).min(end);
        if stop - start < i64::MAX / 2 && stop == end {
            list += &format!("outpoint {}\n", secs(end - start));
        }
        // each on its place on the clock, gaps between them kept
        list += &format!("duration {}\n", secs(stop - begin));
    }
    let concat = dir.join("list.txt");
    std::fs::write(&concat, list).map_err(io)?;
    let mut c = ffmpeg::command("ffmpeg").map_err(Error::new)?;
    c.args(["-y", "-f", "concat", "-safe", "0", "-i"]).arg(&concat);
    for (i, p) in pcm.iter().enumerate() {
        let raw = dir.join(format!("{i}.pcm"));
        std::fs::write(&raw, p.iter().flat_map(|s| s.to_le_bytes()).collect::<Vec<u8>>()).map_err(io)?;
        c.args(["-f", "s16le", "-ar", "48000", "-ac", "2", "-i"]).arg(raw);
    }
    c.args(["-map", "0:v"]);
    for i in 0..pcm.len() {
        c.args(["-map", &format!("{}:a", i + 1)]);
    }
    c.args(["-c:v", "copy", "-c:a", "aac", "-b:a", "160k", "-movflags", "+faststart", "-f", "mp4"]).arg(dst);
    ffmpeg::run(c).map(|_| ()).map_err(Error::new)
}

/// Sound only, as MP3 (192 kbit/s): interleaved stereo 16-bit PCM at 48 kHz.
/// `progress` gets 0..1.
pub fn write_mp3(dst: &Path, pcm: &[i16], progress: &dyn Fn(f32)) -> std::result::Result<(), String> {
    let mut c = ffmpeg::command("ffmpeg")?;
    c.args(["-y", "-f", "s16le", "-ar", "48000", "-ac", "2", "-i", "pipe:0", "-c:a", "libmp3lame", "-b:a", "192k", "-f", "mp3"]).arg(dst);
    let mut child = c.stdin(Stdio::piped()).spawn().map_err(|e| format!("ffmpeg: {e}"))?;
    if let Some(mut pipe) = child.stdin.take() {
        let chunk = (AUDIO_RATE * AUDIO_CHANNELS) as usize; // one second
        let n = pcm.len().div_ceil(chunk).max(1);
        for (i, part) in pcm.chunks(chunk).enumerate() {
            let bytes: Vec<u8> = part.iter().flat_map(|s| s.to_le_bytes()).collect();
            if pipe.write_all(&bytes).is_err() {
                break;
            }
            progress((i + 1) as f32 / n as f32);
        }
    }
    let o = child.wait_with_output().map_err(|e| e.to_string())?;
    if !o.status.success() {
        return Err(format!("ffmpeg: {}", ffmpeg::tail(&o.stderr)));
    }
    crate::strip::file(dst);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes 2 s of a moving gradient with a 440 Hz tone, reads it back.
    #[test]
    fn encoder_roundtrip() {
        let dir = std::env::temp_dir().join(format!("blinker-enc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.mp4");
        let (w, h, fps) = (320u32, 200u32, 30u32);
        let ntracks: usize = std::env::var("BK_TRACKS").ok().and_then(|v| v.parse().ok()).unwrap_or(2);
        let qs: Vec<Option<u32>> = match std::env::var("BK_Q").as_deref() { Ok("none") => vec![None], Ok(_) => vec![Some(60)], _ => vec![Some(60), None] };
        for quality in qs {
            let spec = VideoSpec { width: w, height: h, fps, bitrate: 2_000_000, codec: Codec::H264, quality, keyframe_secs: 1 };
            let enc = Encoder::new(&path, Some(&spec), ntracks, None).expect("encoder");
            let frame_t = HNS / fps as i64;
            let chunk = (AUDIO_RATE / 10) as usize;
            let mut a = 0usize;
            for f in 0..(2 * fps) as i64 {
                let t = f * frame_t;
                while (a as i64) * HNS / AUDIO_RATE as i64 <= t + AUDIO_LEAD && a < 2 * AUDIO_RATE as usize {
                    let pcm: Vec<i16> = (0..chunk)
                        .flat_map(|i| {
                            let s = (((a + i) as f32 / AUDIO_RATE as f32 * 440.0 * std::f32::consts::TAU).sin() * 8000.0) as i16;
                            [s, s]
                        })
                        .collect();
                    let at = a as i64 * HNS / AUDIO_RATE as i64;
                    for tr in 0..ntracks {
                        enc.write_audio(tr, &pcm, at).unwrap();
                    }
                    a += chunk;
                }
                if a >= 2 * AUDIO_RATE as usize {
                    enc.end_audio().unwrap();
                }
                let bgra: Vec<u8> = (0..w * h).flat_map(|i| [(i % w) as u8, (f * 4) as u8, (i / w) as u8, 255]).collect();
                if let Err(e) = enc.write_bgra(&bgra, t, frame_t) { panic!("frame {f} at {t}: {e}"); }
            }
            enc.finish().expect("finish");
            let info = crate::media::probe(&path).expect("probe");
            eprintln!("quality {quality:?}: {info:?} {} bytes", std::fs::metadata(&path).unwrap().len());
            assert_eq!((info.width, info.height), (w, h));
            assert_eq!(info.audio_tracks, 2);
            assert!((19_000_000..21_500_000).contains(&info.duration), "{}", info.duration);
            let (r, _) = crate::media::VideoReader::open(&path, 160, 100).unwrap();
            r.seek(HNS).unwrap();
            let (ts, img) = r.next().unwrap().expect("frame");
            assert!(ts >= HNS - frame_t, "{ts}");
            assert_eq!(img.dimensions(), (160, 100));
            let ar = crate::media::AudioReader::open(&path, info.audio_streams[1]).unwrap();
            let mut total = 0;
            while let Some((_, pcm)) = ar.next().unwrap() {
                total += pcm.len();
            }
            assert!(total > 2 * 90_000, "{total}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Writes a 4 s sample clip (moving bars, two tones on two tracks) to
    /// `BLINKER_TEST_SAMPLE`, for the export / GIF / replay tests.
    #[test]
    fn make_sample() {
        let Ok(path) = std::env::var("BLINKER_TEST_SAMPLE") else { return };
        let (w, h, fps) = (640u32, 360u32, 30u32);
        let spec = VideoSpec { width: w, height: h, fps, bitrate: 3_000_000, codec: Codec::H264, quality: Some(60), keyframe_secs: 1 };
        let enc = Encoder::new(Path::new(&path), Some(&spec), 2, None).expect("encoder");
        let (secs, frame_t, chunk) = (4usize, HNS / fps as i64, (AUDIO_RATE / 10) as usize);
        let mut a = 0usize;
        for f in 0..(secs as i64 * fps as i64) {
            let t = f * frame_t;
            while a < secs * AUDIO_RATE as usize && (a as i64) * HNS / AUDIO_RATE as i64 <= t + AUDIO_LEAD {
                for (tr, hz) in [(0usize, 440.0f32), (1, 660.0)] {
                    let pcm: Vec<i16> = (0..chunk)
                        .flat_map(|i| {
                            let s = (((a + i) as f32 / AUDIO_RATE as f32 * hz * std::f32::consts::TAU).sin() * 6000.0) as i16;
                            [s, s]
                        })
                        .collect();
                    enc.write_audio(tr, &pcm, a as i64 * HNS / AUDIO_RATE as i64).unwrap();
                }
                a += chunk;
            }
            if a >= secs * AUDIO_RATE as usize {
                enc.end_audio().unwrap();
            }
            let x0 = (f as u32 * 8) % w;
            let bgra: Vec<u8> = (0..w * h)
                .flat_map(|i| {
                    let (x, y) = (i % w, i / w);
                    let bar = (x + w - x0) % w < 80;
                    if bar { [40, 200, 240, 255] } else { [(y / 2) as u8, 60, (x / 3) as u8, 255] }
                })
                .collect();
            enc.write_bgra(&bgra, t, frame_t).unwrap();
        }
        enc.finish().unwrap();
        eprintln!("{:?}", crate::media::probe(Path::new(&path)).unwrap());
    }

    /// Three 2 s segments glued from 1.5 s to 5.5 s: starts at the keyframe
    /// at 2 s, copies the video, encodes the sound.
    #[test]
    fn replay_remux() {
        let dir = std::env::temp_dir().join(format!("blinker-remux-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (w, h, fps) = (320u32, 192u32, 30u32);
        let spec = VideoSpec { width: w, height: h, fps, bitrate: 1_000_000, codec: Codec::H264, quality: None, keyframe_secs: 1 };
        let frame_t = HNS / fps as i64;
        let mut segs = Vec::new();
        for s in 0..3i64 {
            let path = dir.join(format!("seg-{s}.mp4"));
            let enc = Encoder::new(&path, Some(&spec), 0, None).unwrap();
            for f in 0..(2 * fps) as i64 {
                let shade = ((s * 60 + f) * 2) as u8;
                let bgra: Vec<u8> = (0..w * h).flat_map(|_| [shade, 128, 255 - shade, 255]).collect();
                enc.write_bgra(&bgra, f * frame_t, frame_t).unwrap();
            }
            enc.finish().unwrap();
            segs.push((path, s * 2 * HNS));
        }
        let (base, len) = scan_segments(&segs, 15 * HNS / 10, 55 * HNS / 10).unwrap();
        eprintln!("base {base} len {len}");
        assert!((base - 2 * HNS).abs() <= frame_t, "{base}");
        let pcm = vec![vec![1000i16; (len * AUDIO_RATE as i64 / HNS) as usize * 2]];
        let dst = dir.join("replay.mp4");
        remux_segments(&segs, &dst, base, base + len, &pcm).unwrap();
        let info = crate::media::probe(&dst).unwrap();
        eprintln!("{info:?}");
        assert_eq!(info.audio_tracks, 1);
        assert!((info.duration - len).abs() < HNS / 5, "{} vs {len}", info.duration);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
