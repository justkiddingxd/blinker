//! ffmpeg does the video on Linux: encoding, decoding, putting files
//! together. It is the system's own (every distribution has it), started as
//! a separate program.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// `ffmpeg` / `ffprobe`: from the PATH, or lying next to blinker.
pub fn command(name: &str) -> Result<Command, String> {
    let beside = || crate::win::exe().parent().map(|d| d.join(name)).filter(|p| p.is_file());
    let path: PathBuf = beside().or_else(|| crate::win::tool(name)).ok_or_else(|| {
        crate::i18n::l(
            "нужен ffmpeg: поставь его из пакетов системы (sudo apt install ffmpeg, sudo dnf install ffmpeg-free, sudo pacman -S ffmpeg)",
            "ffmpeg is needed: install it from your system's packages (sudo apt install ffmpeg, sudo dnf install ffmpeg-free, sudo pacman -S ffmpeg)",
        )
        .to_string()
    })?;
    let mut c = Command::new(path);
    c.args(["-hide_banner", "-loglevel", "error"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    Ok(c)
}

/// The last words of an error output.
pub fn tail(err: &[u8]) -> String {
    let text = String::from_utf8_lossy(err);
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    lines[lines.len().saturating_sub(3)..].join(" · ")
}

/// Runs it to the end: its output.
pub fn run(mut c: Command) -> Result<Vec<u8>, String> {
    let o = c.stdout(Stdio::piped()).output().map_err(|e| format!("ffmpeg: {e}"))?;
    if o.status.success() { Ok(o.stdout) } else { Err(format!("ffmpeg: {}", tail(&o.stderr))) }
}

/// The option for "frames keep their times" (renamed in ffmpeg 5.1).
pub fn vfr() -> [&'static str; 2] {
    static NEW: OnceLock<bool> = OnceLock::new();
    let new = *NEW.get_or_init(|| {
        let text = Command::new(crate::win::tool("ffmpeg").unwrap_or("ffmpeg".into())).arg("-version").output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
        // "ffmpeg version 4.4.2-0ubuntu…", "n7.1", "N-109…" (built from git)
        let v = text.ok().and_then(|t| t.split_whitespace().nth(2).map(|v| v.trim_start_matches('n').to_string())).unwrap_or_default();
        v.split(['.', '-']).next().and_then(|m| m.parse::<u32>().ok()).is_none_or(|m| m >= 6)
    });
    if new { ["-fps_mode", "vfr"] } else { ["-vsync", "vfr"] }
}

/// A video encoder that works on this computer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Enc {
    pub name: &'static str,
    kind: Kind,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Nvenc,
    Vaapi,
    X26x,
    /// Cisco's encoder: only a bitrate (what Fedora ships instead of x264).
    Open,
}

const fn enc(name: &'static str, kind: Kind) -> Enc {
    Enc { name, kind }
}

const H264: &[Enc] = &[enc("h264_nvenc", Kind::Nvenc), enc("h264_vaapi", Kind::Vaapi), enc("libx264", Kind::X26x), enc("libopenh264", Kind::Open)];
// in software H.265 at a screen's size and rate is out of reach
const HEVC: &[Enc] = &[enc("hevc_nvenc", Kind::Nvenc), enc("hevc_vaapi", Kind::Vaapi)];

const VAAPI_DEVICE: &str = "/dev/dri/renderD128";

impl Enc {
    pub fn hardware(&self) -> bool {
        matches!(self.kind, Kind::Nvenc | Kind::Vaapi)
    }

    /// Options before the inputs.
    pub fn global(&self) -> Vec<String> {
        if self.kind == Kind::Vaapi { vec!["-vaapi_device".into(), VAAPI_DEVICE.into()] } else { Vec::new() }
    }

    /// Options of the output. `quality`: 1..100, else `bitrate`. `live`:
    /// it has to keep up with the screen.
    pub fn options(&self, quality: Option<u32>, bitrate: u32, live: bool) -> Vec<String> {
        // the screen's RGB as HD video's colors
        let mut filter = "scale=out_color_matrix=bt709:out_range=tv,format=".to_string();
        filter += if self.kind == Kind::Vaapi { "nv12,hwupload" } else { "yuv420p" };
        let mut o: Vec<String> = ["-vf", &filter, "-c:v", self.name].map(String::from).to_vec();
        let mut add = |list: &[&str]| o.extend(list.iter().map(|s| s.to_string()));
        // 1..100 → CRF 35..15, the scale all of them share more or less
        let crf = quality.map(|q| (35.0 - q.clamp(1, 100) as f32 * 0.2).round() as u32);
        let rate = bitrate.max(100_000).to_string();
        match (self.kind, crf) {
            (Kind::Nvenc, Some(q)) => add(&["-preset", "p4", "-rc", "vbr", "-cq", &q.to_string(), "-b:v", "0"]),
            (Kind::Nvenc, None) => add(&["-preset", "p4", "-b:v", &rate]),
            (Kind::Vaapi, Some(q)) => add(&["-rc_mode", "CQP", "-qp", &q.to_string()]),
            (Kind::Vaapi, None) => add(&["-b:v", &rate]),
            (Kind::X26x, q) => {
                add(&["-preset", if live { "superfast" } else { "veryfast" }]);
                match q {
                    Some(q) => add(&["-crf", &q.to_string()]),
                    None => add(&["-b:v", &rate]),
                }
            }
            (Kind::Open, _) => add(&["-b:v", &rate]),
        }
        // a frame asked to be a keyframe is one the video can start from
        if matches!(self.kind, Kind::Nvenc | Kind::X26x) {
            add(&["-forced-idr", "1"]);
        }
        // and there are no others: x264 puts one in wherever the picture jumps
        if self.kind == Kind::X26x {
            add(&["-sc_threshold", "0"]);
        }
        if self.name.starts_with("hevc") {
            add(&["-tag:v", "hvc1"]);
        }
        add(&["-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709", "-color_range", "tv"]);
        o
    }

    /// Encodes a few frames of nothing: whether the driver is there shows
    /// only when it's tried.
    fn works(&self) -> bool {
        let Ok(mut c) = command("ffmpeg") else { return false };
        c.args(self.global()).args(["-f", "lavfi", "-i", "color=black:s=320x256:r=30", "-frames:v", "3"]);
        c.args(self.options(None, 1_000_000, true)).args(["-f", "null", "-"]);
        run(c).is_ok()
    }
}

/// The best encoder here (tried once), for a picture of `w` × `h`.
pub fn encoder(hevc: bool, w: u32, h: u32) -> Option<Enc> {
    static FOUND: [OnceLock<Vec<Enc>>; 2] = [OnceLock::new(), OnceLock::new()];
    let found = FOUND[hevc as usize].get_or_init(|| {
        let mut list = Vec::new();
        for e in if hevc { HEVC } else { H264 } {
            // one of each kind is enough: the graphics card's, and one in software
            if !list.iter().any(|l: &Enc| l.hardware() == e.hardware()) && e.works() {
                list.push(*e);
            }
        }
        let names: Vec<&str> = list.iter().map(|e| e.name).collect();
        crate::config::log::info(format!("video encoders ({}): {}", if hevc { "h.265" } else { "h.264" }, if names.is_empty() { "none".into() } else { names.join(", ") }));
        list
    });
    // hardware ones refuse small pictures
    found.iter().find(|e| !e.hardware() || (w >= 256 && h >= 256)).copied()
}
