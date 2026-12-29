//! Reading media files on Linux (ffprobe and ffmpeg, frames and sound over a
//! pipe): the same API the Windows build has over Media Foundation.

use crate::win::ffmpeg;
use std::cell::{Cell, RefCell};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};

const HNS: i64 = 10_000_000;

/// Error of the media layer.
#[derive(Debug, Clone)]
pub struct Error(String);

impl Error {
    pub fn new(msg: impl Into<String>) -> Self {
        Error(msg.into())
    }
    pub fn message(&self) -> String {
        self.0.clone()
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Nothing to set up on Linux (kept for the shared code).
pub fn mark_main_thread() {}

pub fn startup() {}

#[derive(Debug, Clone, Default)]
pub struct MediaInfo {
    pub width: u32,
    pub height: u32,
    /// Frames per second (nominal).
    pub fps: f64,
    /// Duration in 100 ns units.
    pub duration: i64,
    /// Stream index of the video.
    pub video_stream: Option<u32>,
    /// Stream indices of the audio tracks, in file order.
    pub audio_streams: Vec<u32>,
    pub audio_tracks: usize,
}

pub fn probe(path: &Path) -> Result<MediaInfo> {
    let mut c = ffmpeg::command("ffprobe").map_err(Error)?;
    c.args(["-show_streams", "-show_format", "-of", "json"]).arg(path);
    let out = ffmpeg::run(c).map_err(Error)?;
    let v: serde_json::Value = serde_json::from_slice(&out).map_err(|e| Error(e.to_string()))?;
    let text = |v: &serde_json::Value, k: &str| v[k].as_str().map(str::to_string);
    let ratio = |s: Option<String>| -> f64 {
        let s = s.unwrap_or_default();
        let (a, b) = s.split_once('/').unwrap_or((&s, "1"));
        let (a, b) = (a.parse::<f64>().unwrap_or(0.0), b.parse::<f64>().unwrap_or(0.0));
        if b > 0.0 { a / b } else { 0.0 }
    };
    let hns = |s: Option<String>| s.and_then(|s| s.parse::<f64>().ok()).map_or(0, |s| (s * HNS as f64).round() as i64);
    let mut info = MediaInfo { duration: hns(text(&v["format"], "duration")), ..Default::default() };
    for s in v["streams"].as_array().into_iter().flatten() {
        let Some(i) = s["index"].as_u64().map(|i| i as u32) else { continue };
        match s["codec_type"].as_str() {
            // a cover picture in a song isn't a video
            Some("video") if info.video_stream.is_none() && s["disposition"]["attached_pic"].as_u64() != Some(1) => {
                let (w, h) = (s["width"].as_u64().unwrap_or(0) as u32, s["height"].as_u64().unwrap_or(0) as u32);
                let turned = s["side_data_list"].as_array().into_iter().flatten().filter_map(|d| d["rotation"].as_f64()).any(|r| (r.abs() / 90.0).round() as i64 % 2 == 1);
                (info.width, info.height) = if turned { (h, w) } else { (w, h) };
                let (nominal, mean) = (ratio(text(s, "r_frame_rate")), ratio(text(s, "avg_frame_rate")));
                info.fps = if (1.0..=240.0).contains(&nominal) { nominal } else { mean };
                info.video_stream = Some(i);
                info.duration = info.duration.max(hns(text(s, "duration")));
            }
            Some("audio") => info.audio_streams.push(i),
            _ => {}
        }
    }
    if !(1.0..=480.0).contains(&info.fps) {
        info.fps = 30.0;
    }
    info.audio_tracks = info.audio_streams.len();
    if info.video_stream.is_none() && info.audio_streams.is_empty() {
        return Err(Error::new(crate::i18n::l("в файле нет ни видео, ни звука", "no video and no sound in the file")));
    }
    Ok(info)
}

/// A decoding ffmpeg and its output.
struct Decoder(Child);

impl Decoder {
    /// `path` from `t` on, decoded as `args` say, to a pipe.
    fn start(path: &Path, t: i64, args: &[&str]) -> Result<Self> {
        let mut c = ffmpeg::command("ffmpeg").map_err(Error)?;
        c.args(["-ss", &format!("{:.6}", t.max(0) as f64 / HNS as f64), "-i"]).arg(path).args(args).arg("pipe:1");
        // nobody reads its complaints: a full pipe of them would stop it
        c.stdout(Stdio::piped()).stderr(Stdio::null());
        c.spawn().map(Decoder).map_err(|e| Error(format!("ffmpeg: {e}")))
    }

    /// Fills `buf` as far as there is something: how much.
    fn read(&mut self, buf: &mut [u8]) -> usize {
        let Some(out) = self.0.stdout.as_mut() else { return 0 };
        let mut n = 0;
        while n < buf.len() {
            match out.read(&mut buf[n..]) {
                Ok(0) => break,
                Ok(k) => n += k,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        n
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Decodes video frames as RGBA, scaled to fit. Frames come at an even rate
/// (a frame that stood still for a while comes several times).
pub struct VideoReader {
    path: PathBuf,
    stream: u32,
    fps: f64,
    dec: RefCell<Option<Decoder>>,
    from: Cell<i64>,
    n: Cell<i64>,
    pub width: u32,
    pub height: u32,
}

impl VideoReader {
    /// Opens the first video track, output fitted inside `max_w × max_h`.
    pub fn open(path: &Path, max_w: u32, max_h: u32) -> Result<(Self, MediaInfo)> {
        let info = probe(path)?;
        let stream = info.video_stream.ok_or_else(|| Error::new("no video"))?;
        let k = (max_w as f64 / info.width.max(1) as f64).min(max_h as f64 / info.height.max(1) as f64).min(1.0);
        let w = (((info.width as f64 * k) as u32) & !1).max(2);
        let h = (((info.height as f64 * k) as u32) & !1).max(2);
        let r = Self { path: path.to_path_buf(), stream, fps: info.fps, dec: RefCell::new(None), from: Cell::new(0), n: Cell::new(0), width: w, height: h };
        r.seek(0)?;
        Ok((r, info))
    }

    pub fn seek(&self, t: i64) -> Result<()> {
        // the old one first: two at a time are twice the memory
        self.dec.replace(None);
        let map = format!("0:{}", self.stream);
        let filter = format!("fps={:.6}:start_time=0,scale={}:{}", self.fps, self.width, self.height);
        let args = ["-map", &map, "-an", "-sn", "-vf", &filter, "-pix_fmt", "rgba", "-f", "rawvideo"];
        self.dec.replace(Some(Decoder::start(&self.path, t, &args)?));
        self.from.set(t.max(0));
        self.n.set(0);
        Ok(())
    }

    /// Next decoded frame: (timestamp, image). `None` at the end.
    pub fn next(&self) -> Result<Option<(i64, image::RgbaImage)>> {
        let mut dec = self.dec.borrow_mut();
        let Some(d) = dec.as_mut() else { return Ok(None) };
        let mut buf = vec![0u8; self.width as usize * self.height as usize * 4];
        if d.read(&mut buf) < buf.len() {
            *dec = None;
            return Ok(None);
        }
        let n = self.n.get();
        self.n.set(n + 1);
        let ts = self.from.get() + (n as f64 * HNS as f64 / self.fps).round() as i64;
        Ok(image::RgbaImage::from_raw(self.width, self.height, buf).map(|img| (ts, img)))
    }
}

/// Decodes one audio track to interleaved 16-bit PCM (48 kHz stereo).
pub struct AudioReader {
    path: PathBuf,
    stream: u32,
    dec: RefCell<Option<Decoder>>,
    from: Cell<i64>,
    frames: Cell<i64>,
}

impl AudioReader {
    pub fn open(path: &Path, stream: u32) -> Result<Self> {
        let r = Self { path: path.to_path_buf(), stream, dec: RefCell::new(None), from: Cell::new(0), frames: Cell::new(0) };
        r.seek(0)?;
        Ok(r)
    }

    pub fn seek(&self, t: i64) -> Result<()> {
        self.dec.replace(None);
        let map = format!("0:{}", self.stream);
        // holes in the track are silence, so its samples count the time
        let args = ["-map", &map, "-vn", "-sn", "-af", "aresample=48000:async=1:first_pts=0", "-ac", "2", "-ar", "48000", "-f", "s16le"];
        self.dec.replace(Some(Decoder::start(&self.path, t, &args)?));
        self.from.set(t.max(0));
        self.frames.set(0);
        Ok(())
    }

    /// Next chunk: (timestamp, samples). `None` at the end.
    pub fn next(&self) -> Result<Option<(i64, Vec<i16>)>> {
        let mut dec = self.dec.borrow_mut();
        let Some(d) = dec.as_mut() else { return Ok(None) };
        let mut buf = [0u8; 2048 * 4];
        let n = d.read(&mut buf) / 4;
        if n == 0 {
            *dec = None;
            return Ok(None);
        }
        let done = self.frames.get();
        self.frames.set(done + n as i64);
        let ts = self.from.get() + done * HNS / 48_000;
        Ok(Some((ts, buf[..n * 4].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect())))
    }
}
