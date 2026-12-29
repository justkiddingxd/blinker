//! Screen frames on Linux: from the X server (a monitor's area, or a single
//! window through its composite pixmap), or in a Wayland session from the
//! desktop portal's PipeWire stream, read by GStreamer. They land in a
//! "latest frame" slot; a pacer thread turns that into a steady stream for
//! the encoder, as on the other systems.

use super::encoder::HNS;
use super::fx::Fx;
use super::{Clock, VideoOut};
use crate::media::Error;
use crate::win::{self, IRect, Monitor};
use std::os::fd::AsRawFd;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// One captured frame: BGRA rows without gaps.
#[derive(Clone)]
pub struct Frame {
    pub data: Arc<Vec<u8>>,
    pub w: u32,
    pub h: u32,
}

impl Frame {
    fn to_rgba(&self) -> Option<image::RgbaImage> {
        let px = self.data.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0], 255]).collect();
        image::RgbaImage::from_raw(self.w, self.h, px)
    }
}

/// Name of the capture API (for error messages).
pub const GPU_API: &str = "X11";

/// Nothing to share on Linux: frames are in memory.
pub struct Gpu {
    pub device: (),
}

impl Gpu {
    pub fn new() -> Result<Self, String> {
        Ok(Gpu { device: () })
    }
}

/// Monotonic clock in 100 ns units.
pub fn qpc_now() -> i64 {
    static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    // never zero: a start some seconds back
    (T0.get_or_init(Instant::now).elapsed().as_nanos() / 100) as i64 + 100 * HNS
}

/// What to capture.
#[derive(Clone, Copy)]
pub enum Target {
    /// `area`: on the screen (px); `monitor`: the one it is on.
    Monitor { area: IRect, monitor: IRect },
    /// Follows the window wherever it is, even when covered.
    Window { id: u32, size: (u32, u32) },
}

impl Target {
    pub fn size(&self) -> (u32, u32) {
        match self {
            Target::Monitor { area, .. } => (area.w as u32, area.h as u32),
            Target::Window { size, .. } => *size,
        }
    }
}

/// Capture target for one window: the target and its bounds (even size).
pub fn window_target(h: isize) -> (Target, IRect) {
    let id = h as u32;
    let b = win::x::plain_bounds(id).unwrap_or_default();
    let size = ((b.w as u32) & !1, (b.h as u32) & !1);
    (Target::Window { id, size }, IRect::new(b.x, b.y, size.0 as i32, size.1 as i32))
}

/// Capture target for `r` (absolute px, even size) on `monitor`.
pub fn monitor_target(r: IRect, monitor: &Monitor) -> Target {
    Target::Monitor { area: r, monitor: monitor.rect }
}

/// The newest captured frame.
struct Latest {
    tex: Option<Frame>,
    t: i64,
    fresh: bool,
}

type Slot = Arc<Mutex<Latest>>;

fn put(slot: &Slot, clock: &Clock, frame: Frame) {
    let Some(t) = clock.map(qpc_now()).filter(|t| *t >= 0) else { return };
    let mut l = slot.lock().unwrap();
    // a still screen makes no new frames
    if l.tex.as_ref().is_some_and(|f| f.data == frame.data) {
        return;
    }
    l.tex = Some(frame);
    l.t = t;
    l.fresh = true;
}

pub struct Capture {
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
    /// The reader of the portal's stream, and the stream.
    cast: Mutex<Option<(Child, win::portal::Cast)>>,
    latest: Slot,
}

impl Capture {
    pub fn start(_gpu: &Arc<Gpu>, target: Target, fps: u32, cursor: bool, clock: Arc<Clock>) -> Result<Self, Error> {
        let latest: Slot = Arc::new(Mutex::new(Latest { tex: None, t: 0, fresh: false }));
        let stop = Arc::new(AtomicBool::new(false));
        let (slot, st) = (latest.clone(), stop.clone());
        if win::wayland() {
            let Target::Monitor { area, monitor } = target else {
                return Err(Error::new(crate::i18n::l("в сессии wayland отдельное окно не записать: выдели область", "in a wayland session a single window can't be recorded: select an area")));
            };
            let (child, cast) = open_cast(monitor, fps, cursor).map_err(Error::new)?;
            let mut c = Self { stop, thread: Mutex::new(None), cast: Mutex::new(Some((child, cast))), latest };
            let out = c.cast.get_mut().unwrap().as_mut().and_then(|(ch, _)| ch.stdout.take());
            *c.thread.get_mut().unwrap() = out.map(|o| std::thread::spawn(move || read_cast(o, area.offset(-monitor.x, -monitor.y), (monitor.w, monitor.h), &slot, &clock, &st)));
            return Ok(c);
        }
        // the first frame here: what's wrong is said at once
        let mut g = win::x::Grabber::new().ok_or_else(|| Error::new("no X server"))?;
        let first = shoot(&mut g, target, cursor, &mut Vec::new()).map_err(Error::new)?;
        put(&slot, &clock, first);
        let thread = std::thread::spawn(move || {
            let tick = Duration::from_secs_f64(1.0 / fps.clamp(1, 240) as f64);
            let mut next = Instant::now();
            let mut buf = Vec::new();
            while !st.load(Ordering::SeqCst) {
                if clock.is_paused() {
                    std::thread::sleep(Duration::from_millis(20));
                    next = Instant::now();
                    continue;
                }
                // a window closed in the meantime: its last picture stays
                match shoot(&mut g, target, cursor, &mut buf) {
                    Ok(f) => put(&slot, &clock, f),
                    Err(_) => std::thread::sleep(Duration::from_millis(100)),
                }
                next += tick;
                let now = Instant::now();
                if next > now { std::thread::sleep(next - now) } else { next = now }
            }
        });
        Ok(Self { stop, thread: Mutex::new(Some(thread)), cast: Mutex::new(None), latest })
    }

    pub fn close(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some((mut child, _cast)) = self.cast.lock().unwrap().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(t) = self.thread.lock().unwrap().take() {
            let _ = t.join();
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.close();
    }
}

/// One picture of the target from the X server.
fn shoot(g: &mut win::x::Grabber, target: Target, cursor: bool, buf: &mut Vec<u8>) -> Result<Frame, String> {
    let (w, h) = target.size();
    let (mut data, origin) = match target {
        Target::Monitor { area, .. } => {
            let root = g.root();
            g.grab(root, area, buf)?;
            (buf.clone(), (area.x, area.y))
        }
        Target::Window { id, .. } => {
            let (p, pw, ph) = g.window_pixmap(id).ok_or("the window is gone")?;
            // resized on the way: cut, or black where there is nothing now
            let r = IRect::new(0, 0, pw.min(w as i32), ph.min(h as i32));
            let got = g.grab(p, r, buf);
            g.free(p);
            got?;
            let data = if (r.w, r.h) == (w as i32, h as i32) {
                buf.clone()
            } else {
                let mut full = vec![0u8; w as usize * h as usize * 4];
                for (row, src) in buf.chunks_exact(r.w as usize * 4).enumerate() {
                    full[row * w as usize * 4..][..src.len()].copy_from_slice(src);
                }
                full
            };
            let b = win::x::plain_bounds(id).unwrap_or_default();
            (data, (b.x, b.y))
        }
    };
    if cursor
        && let Some((x, y, cw, ch, px)) = g.cursor()
    {
        blend_cursor(&mut data, (w as i32, h as i32), (x - origin.0, y - origin.1), (cw, ch), &px);
    }
    Ok(Frame { data: Arc::new(data), w, h })
}

/// Premultiplied ARGB `px` over BGRA `dst`.
fn blend_cursor(dst: &mut [u8], size: (i32, i32), at: (i32, i32), cur: (i32, i32), px: &[u32]) {
    for y in 0..cur.1 {
        for x in 0..cur.0 {
            let (dx, dy) = (at.0 + x, at.1 + y);
            let Some(p) = px.get((y * cur.0 + x) as usize) else { return };
            let a = p >> 24;
            if a == 0 || dx < 0 || dy < 0 || dx >= size.0 || dy >= size.1 {
                continue;
            }
            let d = &mut dst[((dy * size.0 + dx) * 4) as usize..][..3];
            for (i, c) in d.iter_mut().enumerate() {
                *c = (((p >> (8 * i)) & 0xFF) + *c as u32 * (255 - a) / 255).min(255) as u8;
            }
        }
    }
}

/// The portal's stream of a monitor as raw frames of `m`'s size.
fn open_cast(m: IRect, fps: u32, cursor: bool) -> Result<(Child, win::portal::Cast), String> {
    let gst = win::tool("gst-launch-1.0").ok_or_else(|| {
        crate::i18n::l(
            "для записи в сессии wayland нужен gstreamer: пакеты gstreamer1.0-tools и gstreamer1.0-pipewire (в fedora и arch: gstreamer и gst-plugin-pipewire)",
            "recording in a wayland session needs gstreamer: the packages gstreamer1.0-tools and gstreamer1.0-pipewire (fedora and arch: gstreamer and gst-plugin-pipewire)",
        )
        .to_string()
    })?;
    let cast = win::portal::cast(cursor).map_err(|e| if e.is_empty() { crate::i18n::l("рабочий стол не дал записать экран", "the desktop didn't allow recording the screen").into() } else { e })?;
    win::inherit(&cast.fd);
    let child = Command::new(gst)
        .args(["-q", "pipewiresrc", &format!("fd={}", cast.fd.as_raw_fd()), &format!("path={}", cast.node), "do-timestamp=true", "keepalive-time=1000", "!"])
        // no faster than asked, the rest is thrown away early
        .args(["videorate", "drop-only=true", &format!("max-rate={}", fps.clamp(1, 240)), "!", "videoconvert", "!", "videoscale", "!"])
        .args([&format!("video/x-raw,format=BGRx,width={},height={},pixel-aspect-ratio=1/1", m.w, m.h), "!", "fdsink", "fd=1", "sync=false"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("gst-launch-1.0: {e}"))?;
    Ok((child, cast))
}

fn read_cast(mut out: std::process::ChildStdout, area: IRect, full: (i32, i32), slot: &Slot, clock: &Clock, stop: &AtomicBool) {
    use std::io::Read;
    // rows of BGRx have no padding: a pixel is four bytes
    let row = full.0 as usize * 4;
    let mut buf = vec![0u8; row * full.1 as usize];
    let mut any = false;
    while !stop.load(Ordering::SeqCst) {
        if out.read_exact(&mut buf).is_err() {
            if !stop.load(Ordering::SeqCst) {
                crate::config::log::error(format!("screen stream: ended{}", if any { "" } else { " before its first frame (is gstreamer's pipewire plugin installed?)" }));
            }
            return;
        }
        any = true;
        let (x, w) = (area.x as usize * 4, area.w as usize * 4);
        let data: Vec<u8> = (area.y..area.bottom()).flat_map(|y| buf[y as usize * row + x..][..w].iter().copied()).collect();
        put(slot, clock, Frame { data: Arc::new(data), w: area.w as u32, h: area.h as u32 });
    }
}

pub struct Pacer {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<Option<image::RgbaImage>>,
}

impl Pacer {
    /// Feeds `out` from `capture` at up to `fps`, with click / key effects
    /// from `fx` drawn on top. `origin`: screen position of the frame's top-left
    /// (for effects); a window target reads it live.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        _gpu: Arc<Gpu>,
        capture: &Capture,
        target: Target,
        out: VideoOut,
        fps: u32,
        clock: Arc<Clock>,
        fx: Option<Arc<Fx>>,
        origin: (i32, i32),
    ) -> Pacer {
        let stop = Arc::new(AtomicBool::new(false));
        let (st, latest) = (stop.clone(), capture.latest.clone());
        let thread = std::thread::spawn(move || pace(&latest, target, &out, fps, &clock, fx.as_deref(), origin, &st));
        Pacer { stop, thread }
    }

    /// Writes the closing frame and returns the last frame as RGBA.
    pub fn stop(self) -> Option<image::RgbaImage> {
        self.stop.store(true, Ordering::SeqCst);
        self.thread.join().ok().flatten()
    }
}

#[allow(clippy::too_many_arguments)]
fn pace(latest: &Mutex<Latest>, target: Target, out: &VideoOut, fps: u32, clock: &Clock, fx: Option<&Fx>, origin: (i32, i32), stop: &AtomicBool) -> Option<image::RgbaImage> {
    let (w, h) = target.size();
    let interval = HNS / fps.max(1) as i64;
    let tick = Duration::from_nanos((interval * 100) as u64);
    let mut base: Option<Frame> = None; // newest captured frame
    let mut last_t = -1i64;
    let mut next = Instant::now();
    loop {
        let stopping = stop.load(Ordering::SeqCst);
        if clock.is_paused() && !stopping {
            std::thread::sleep(Duration::from_millis(20));
            next = Instant::now();
            continue;
        }
        let (fresh, t_cap) = {
            let mut l = latest.lock().unwrap();
            let f = l.fresh;
            if f {
                base = l.tex.clone();
                l.fresh = false;
            }
            (f, l.t)
        };
        let now = clock.now();
        let animating = fx.is_some_and(|f| f.active());
        let heartbeat = now - last_t >= HNS;
        if let Some(b) = &base
            && (fresh || animating || heartbeat || stopping)
        {
            // the first frame opens the video, whenever it came
            let mut t = if last_t < 0 { 0 } else if fresh && !animating { t_cap } else { now };
            if t <= last_t {
                t = last_t + 1;
            }
            let frame = match fx {
                Some(f) if animating => {
                    let o = match target {
                        Target::Window { id, .. } => win::x::plain_bounds(id).map(|r| (r.x, r.y)).unwrap_or(origin),
                        _ => origin,
                    };
                    let mut data = b.data.to_vec();
                    f.draw(&mut data, (w, h), o);
                    Some(Frame { data: Arc::new(data), w, h })
                }
                _ => None,
            };
            out.write_video(frame.as_ref().unwrap_or(b), t, interval);
            last_t = t;
        }
        if stopping {
            return base.and_then(|b| b.to_rgba());
        }
        out.maintain(clock.now(), base.as_ref());
        next += tick;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else {
            next = now;
        }
    }
}
