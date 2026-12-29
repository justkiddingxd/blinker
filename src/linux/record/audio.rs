//! Sound from the system's sound server (PulseAudio, or PipeWire speaking
//! its protocol) through `parec`: what plays on the default output, and the
//! microphone, each into its own track, as 48 kHz stereo 16-bit.

use super::encoder::{AUDIO_CHANNELS, AUDIO_RATE, HNS};
use super::{AudioSink, Clock};
use crate::media::Error;
use crate::win;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    Desktop,
    Mic,
}

static MIC: Mutex<String> = Mutex::new(String::new());

/// Records from this microphone from now on (`""` = the system default).
pub fn use_mic(id: &str) {
    *MIC.lock().unwrap() = id.to_string();
}

/// The microphones there are: (the server's name for it, a readable one).
pub fn mics() -> Vec<(String, String)> {
    let out = Command::new("pactl").args(["list", "sources"]).env("LC_ALL", "C.UTF-8").stderr(Stdio::null()).output();
    out.map(|o| parse_sources(&String::from_utf8_lossy(&o.stdout))).unwrap_or_default()
}

/// `pactl list sources`: each source's Name and Description, without the
/// "monitors" (what an output plays).
fn parse_sources(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut name = None;
    for line in text.lines().map(str::trim) {
        if let Some(n) = line.strip_prefix("Name: ") {
            name = Some(n.to_string());
        } else if let Some(d) = line.strip_prefix("Description: ")
            && let Some(n) = name.take()
            && !n.ends_with(".monitor")
        {
            out.push((n, d.to_string()));
        }
    }
    out
}

/// Whether a source can be recorded.
pub fn available(source: Source) -> bool {
    // a computer with no microphone has no track for it
    (win::tool("parec").is_some() || win::tool("ffmpeg").is_some()) && (source == Source::Desktop || win::tool("pactl").is_none() || !mics().is_empty())
}

struct Track {
    sink: Arc<dyn AudioSink>,
    track: usize,
    clock: Arc<Clock>,
    /// Frames on the track so far.
    written: i64,
}

/// Frames → 100 ns.
fn frames_to_hns(f: i64) -> i64 {
    f * HNS / AUDIO_RATE as i64
}

impl Track {
    fn silence(&mut self, frames: i64) {
        let mut left = frames;
        while left > 0 {
            let n = left.min(AUDIO_RATE as i64 / 10);
            let z = vec![0i16; n as usize * AUDIO_CHANNELS as usize];
            self.sink.write_audio(self.track, &z, frames_to_hns(self.written));
            self.written += n;
            left -= n;
        }
    }

    /// A piece whose first sample was heard at `t` (our clock). It is stamped
    /// as it arrives, give or take some milliseconds: only a real gap
    /// (nothing playing, a pause) is filled with silence.
    fn packet(&mut self, pcm: &[i16], t: i64) {
        // dropped while paused
        let Some(at) = self.clock.map(t) else { return };
        let frames = (pcm.len() / AUDIO_CHANNELS as usize) as i64;
        let skip = if at < 0 { (-at * AUDIO_RATE as i64 / HNS).min(frames) } else { 0 };
        let start = at.max(0) * AUDIO_RATE as i64 / HNS;
        if start > self.written + AUDIO_RATE as i64 / 10 {
            self.silence(start - self.written);
        }
        if frames > skip {
            self.sink.write_audio(self.track, &pcm[skip as usize * AUDIO_CHANNELS as usize..], frames_to_hns(self.written));
            self.written += frames - skip;
        }
    }
}

/// How long a sound is on its way to us.
const LATENCY_MS: i64 = 20;

fn recorder(source: Source) -> Command {
    let device = match source {
        Source::Desktop => "@DEFAULT_MONITOR@".to_string(),
        Source::Mic => Some(MIC.lock().unwrap().clone()).filter(|m| !m.is_empty()).unwrap_or_else(|| "@DEFAULT_SOURCE@".into()),
    };
    match win::tool("parec") {
        Some(p) => {
            let mut c = Command::new(p);
            c.args(["--raw", "--format=s16le", "--rate=48000", "--channels=2", "--client-name=blinker", &format!("--latency-msec={LATENCY_MS}"), &format!("--device={device}")]);
            c
        }
        None => {
            let mut c = Command::new("ffmpeg");
            c.args(["-loglevel", "error", "-f", "pulse", "-fragment_size", "3840", "-i", &device, "-ac", "2", "-ar", "48000", "-f", "s16le", "-flush_packets", "1", "pipe:1"]);
            c
        }
    }
}

pub struct AudioCapture {
    child: Child,
    thread: Option<JoinHandle<Track>>,
    end: Arc<AtomicI64>,
}

impl AudioCapture {
    /// Starts capturing into `track` of `sink`.
    /// `end`: 0 while recording; set to the stop time (recording clock) before `join`.
    pub fn start(source: Source, sink: Arc<dyn AudioSink>, track: usize, clock: Arc<Clock>, end: Arc<AtomicI64>) -> Result<Self, Error> {
        let mut child = recorder(source)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| Error::new(format!("parec: {e}")))?;
        let mut out = child.stdout.take().ok_or_else(|| Error::new("parec: no output"))?;
        let mut track = Track { sink, track, clock, written: 0 };
        let thread = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            // a read may end in the middle of a sample
            let mut have = 0;
            while let Ok(n) = out.read(&mut buf[have..]) {
                if n == 0 {
                    break;
                }
                have += n;
                let whole = have - have % 4;
                let pcm: Vec<i16> = buf[..whole].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
                let long = frames_to_hns(whole as i64 / 4) + LATENCY_MS * HNS / 1000;
                track.packet(&pcm, super::video::qpc_now() - long);
                buf.copy_within(whole..have, 0);
                have -= whole;
            }
            track
        });
        Ok(Self { child, thread: Some(thread), end })
    }

    /// Stops and pads the track with silence up to the stop moment, so it is
    /// as long as the video.
    pub fn join(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let Some(mut track) = self.thread.take().and_then(|t| t.join().ok()) else { return };
        let end = self.end.load(Ordering::SeqCst);
        let end = if end > 0 { end } else { track.clock.now() };
        let gap = end * AUDIO_RATE as i64 / HNS - track.written;
        track.silence(gap);
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sources() {
        let text = "Source #1\n\tState: IDLE\n\tName: alsa_output.pci.monitor\n\tDescription: Monitor of Speakers\n\nSource #2\n\tName: alsa_input.usb-mic\n\tDescription: Blue Yeti\n";
        assert_eq!(super::parse_sources(text), vec![("alsa_input.usb-mic".to_string(), "Blue Yeti".to_string())]);
    }
}
