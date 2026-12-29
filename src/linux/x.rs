//! The connection to the X server and what is read from it: monitors,
//! windows, the pointer, the keyboard, pictures of the screen.

use super::vk::Keymap;
use crate::geom::{IRect, Monitor};
use image::RgbaImage;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::composite::ConnectionExt as _;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, ImageFormat};
use x11rb::rust_connection::RustConnection;

x11rb::atom_manager! {
    pub Atoms: AtomsCookie {
        _NET_WM_STATE,
        _NET_WM_STATE_ABOVE,
        _NET_WM_STATE_FULLSCREEN,
        _NET_WM_STATE_HIDDEN,
        _NET_WM_STATE_SKIP_TASKBAR,
        _NET_WM_STATE_SKIP_PAGER,
        _NET_WM_FULLSCREEN_MONITORS,
        _NET_WM_WINDOW_OPACITY,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_DESKTOP,
        _NET_WM_WINDOW_TYPE_DOCK,
        _NET_WM_PID,
        _NET_WM_NAME,
        _NET_WM_DESKTOP,
        _NET_CURRENT_DESKTOP,
        _NET_ACTIVE_WINDOW,
        _NET_CLIENT_LIST_STACKING,
        _NET_WORKAREA,
        _NET_FRAME_EXTENTS,
        _GTK_FRAME_EXTENTS,
        _GTK_WORKAREAS_D0,
        _XKB_RULES_NAMES,
        UTF8_STRING,
    }
}

pub struct X {
    pub c: RustConnection,
    pub root: u32,
    pub depth: u8,
    pub a: Atoms,
}

/// A connection of its own (for a thread that waits for events).
pub fn connect() -> Option<X> {
    let (c, n) = RustConnection::connect(None).ok()?;
    let a = Atoms::new(&c).ok()?.reply().ok()?;
    let screen = &c.setup().roots[n];
    let (root, depth) = (screen.root, screen.root_depth);
    let _ = c.randr_query_version(1, 5).ok()?.reply();
    if let Ok(q) = c.xfixes_query_version(4, 0) {
        let _ = q.reply();
    }
    Some(X { c, root, depth, a })
}

/// The process' connection; None without an X server.
pub fn get() -> Option<&'static X> {
    static X: OnceLock<Option<X>> = OnceLock::new();
    X.get_or_init(|| {
        let x = connect();
        if x.is_none() {
            eprintln!("[blinker] no X server (DISPLAY): on Wayland it takes XWayland");
        }
        x
    })
    .as_ref()
}

fn prop(x: &X, w: u32, atom: u32) -> Vec<u32> {
    let r = x.c.get_property(false, w, atom, AtomEnum::ANY, 0, 4096).ok().and_then(|c| c.reply().ok());
    r.and_then(|r| r.value32().map(|v| v.collect())).unwrap_or_default()
}

fn text_prop(x: &X, w: u32, atom: u32) -> String {
    let r = x.c.get_property(false, w, atom, AtomEnum::ANY, 0, 1024).ok().and_then(|c| c.reply().ok());
    r.map(|r| String::from_utf8_lossy(&r.value).into_owned()).unwrap_or_default()
}

/// The UI scale: X11 has one for all the monitors (Xft.dpi, 96 = 1).
pub fn scale() -> f32 {
    static S: OnceLock<f32> = OnceLock::new();
    *S.get_or_init(|| {
        let env = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<f32>().ok()).filter(|v| *v > 0.0);
        let dpi = || {
            let db = x11rb::resource_manager::new_from_default(&get()?.c).ok()?;
            db.get_value::<f32>("Xft.dpi", "Xft.Dpi").ok().flatten().filter(|d| *d > 0.0).map(|d| d / 96.0)
        };
        env("WINIT_X11_SCALE_FACTOR").or_else(dpi).or_else(|| env("GDK_SCALE")).unwrap_or(1.0).clamp(0.5, 4.0)
    })
}

/// Names of the keyboard layouts ("us", "ru").
pub fn layouts() -> Vec<String> {
    let Some(x) = get() else { return Vec::new() };
    // rules, model, layouts, variants, options, each ended by a zero
    let s = text_prop(x, x.root, x.a._XKB_RULES_NAMES);
    s.split('\0').nth(2).unwrap_or_default().split(',').map(str::to_string).collect()
}

// ---------------------------------------------------------------------------
// Monitors

/// The monitors, primary first.
pub fn monitors() -> Vec<Monitor> {
    static SEEN: Mutex<Option<(Instant, Vec<Monitor>)>> = Mutex::new(None);
    let mut seen = SEEN.lock().unwrap();
    if let Some((at, list)) = seen.as_ref()
        && at.elapsed() < Duration::from_millis(300)
    {
        return list.clone();
    }
    let list = read_monitors();
    *seen = Some((Instant::now(), list.clone()));
    list
}

fn read_monitors() -> Vec<Monitor> {
    let Some(x) = get() else { return Vec::new() };
    let scale = scale();
    let mut raw: Vec<(bool, IRect)> = x
        .c
        .randr_get_monitors(x.root, true)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.monitors.iter().map(|m| (m.primary, IRect::new(m.x as i32, m.y as i32, m.width as i32, m.height as i32))).collect())
        .unwrap_or_default();
    raw.retain(|(_, r)| !r.is_empty());
    if raw.is_empty()
        && let Some(g) = x.c.get_geometry(x.root).ok().and_then(|c| c.reply().ok())
    {
        raw.push((true, IRect::new(0, 0, g.width as i32, g.height as i32)));
    }
    raw.sort_by_key(|(primary, r)| (!primary, r.x, r.y));
    // work areas: a list per monitor (GNOME), or one rectangle for them all
    let rects = |v: Vec<u32>| -> Vec<IRect> { v.chunks_exact(4).map(|c| IRect::new(c[0] as i32, c[1] as i32, c[2] as i32, c[3] as i32)).collect() };
    let per = rects(prop(x, x.root, x.a._GTK_WORKAREAS_D0));
    let desk = prop(x, x.root, x.a._NET_CURRENT_DESKTOP).first().copied().unwrap_or(0) as usize;
    let all = rects(prop(x, x.root, x.a._NET_WORKAREA));
    let all = all.get(desk).or(all.first()).copied();
    raw.into_iter()
        .map(|(_, rect)| {
            let cut = |w: &IRect| w.intersect(&rect);
            // something far too small is no work area
            let sane = |w: &IRect| w.w > rect.w / 2 && w.h > rect.h / 2;
            let work = per.iter().map(cut).find(sane).or_else(|| all.as_ref().map(cut).filter(sane)).unwrap_or(rect);
            Monitor { rect, work, scale }
        })
        .collect()
}

pub fn virtual_screen() -> IRect {
    let list = monitors();
    let Some(first) = list.first() else { return IRect::new(0, 0, 1920, 1080) };
    let start = (first.rect.x, first.rect.y, first.rect.right(), first.rect.bottom());
    let (l, t, r, b) = list.iter().fold(start, |a, m| (a.0.min(m.rect.x), a.1.min(m.rect.y), a.2.max(m.rect.right()), a.3.max(m.rect.bottom())));
    IRect::from_ltrb(l, t, r, b)
}

/// Refresh rate (Hz) of the monitor at a screen point; 60 if unknown.
pub fn refresh_rate(px: i32, py: i32) -> u32 {
    let read = || {
        let x = get()?;
        let res = x.c.randr_get_screen_resources_current(x.root).ok()?.reply().ok()?;
        for crtc in &res.crtcs {
            let Some(i) = x.c.randr_get_crtc_info(*crtc, res.config_timestamp).ok().and_then(|c| c.reply().ok()) else { continue };
            if i.mode != 0 && IRect::new(i.x as i32, i.y as i32, i.width as i32, i.height as i32).contains(px, py) {
                let m = res.modes.iter().find(|m| m.id == i.mode)?;
                let total = m.htotal as f64 * m.vtotal as f64;
                return (total > 0.0).then(|| (m.dot_clock as f64 / total).round() as u32);
            }
        }
        None
    };
    read().filter(|r| (20..=1000).contains(r)).unwrap_or(60)
}

pub fn cursor_pos() -> (i32, i32) {
    pointer().map_or((0, 0), |(x, y, _)| (x, y))
}

/// The pointer and the buttons held (X's mask).
pub fn pointer() -> Option<(i32, i32, u16)> {
    let x = get()?;
    let r = x.c.query_pointer(x.root).ok()?.reply().ok()?;
    Some((r.root_x as i32, r.root_y as i32, r.mask.into()))
}

// ---------------------------------------------------------------------------
// Keyboard

/// The layouts' keysyms, read again every few seconds.
pub fn keymap() -> Keymap {
    static M: Mutex<Option<(Instant, Keymap)>> = Mutex::new(None);
    let mut m = M.lock().unwrap();
    if let Some((at, map)) = m.as_ref()
        && at.elapsed() < Duration::from_secs(5)
    {
        return map.clone();
    }
    let map = get().and_then(read_keymap).unwrap_or_default();
    *m = Some((Instant::now(), map.clone()));
    map
}

pub fn read_keymap(x: &X) -> Option<Keymap> {
    let s = x.c.setup();
    let (first, count) = (s.min_keycode, s.max_keycode - s.min_keycode + 1);
    let r = x.c.get_keyboard_mapping(first, count).ok()?.reply().ok()?;
    Some(Keymap { first, per: r.keysyms_per_keycode as usize, syms: r.keysyms })
}

/// The keys held right now, a bit each (asked at most every few ms).
pub fn keys_down() -> [u8; 32] {
    static K: Mutex<Option<(Instant, [u8; 32])>> = Mutex::new(None);
    let mut k = K.lock().unwrap();
    if let Some((at, keys)) = k.as_ref()
        && at.elapsed() < Duration::from_millis(4)
    {
        return *keys;
    }
    let keys = get().and_then(|x| x.c.query_keymap().ok()?.reply().ok()).map_or([0; 32], |r| r.keys);
    *k = Some((Instant::now(), keys));
    keys
}

// ---------------------------------------------------------------------------
// Windows

/// Every program's windows, bottom to top.
pub fn clients() -> Vec<u32> {
    get().map(|x| prop(x, x.root, x.a._NET_CLIENT_LIST_STACKING)).unwrap_or_default()
}

pub fn title(w: u32) -> String {
    let Some(x) = get() else { return String::new() };
    let t = text_prop(x, w, x.a._NET_WM_NAME);
    if t.is_empty() { text_prop(x, w, AtomEnum::WM_NAME.into()) } else { t }
}

pub fn active() -> Option<u32> {
    let x = get()?;
    prop(x, x.root, x.a._NET_ACTIVE_WINDOW).first().copied().filter(|w| *w != 0)
}

pub fn pid(w: u32) -> Option<u32> {
    let x = get()?;
    prop(x, w, x.a._NET_WM_PID).first().copied()
}

/// The window itself, without what the window manager puts around it.
pub fn plain_bounds(w: u32) -> Option<IRect> {
    let x = get()?;
    let (g, t) = (x.c.get_geometry(w).ok()?, x.c.translate_coordinates(w, x.root, 0, 0).ok()?);
    let (g, t) = (g.reply().ok()?, t.reply().ok()?);
    Some(IRect::new(t.dst_x as i32, t.dst_y as i32, g.width as i32, g.height as i32))
}

/// The margins a program draws its own shadow in: left, right, top, bottom.
fn shadow(w: u32) -> [i32; 4] {
    let Some(x) = get() else { return [0; 4] };
    let e = prop(x, w, x.a._GTK_FRAME_EXTENTS);
    if e.len() == 4 { [e[0] as i32, e[1] as i32, e[2] as i32, e[3] as i32] } else { [0; 4] }
}

/// Bounds of a window as it looks: with its title bar, without its shadow.
pub fn window_bounds(w: u32) -> Option<IRect> {
    let x = get()?;
    let b = plain_bounds(w)?;
    let s = shadow(w);
    if s != [0; 4] {
        return Some(IRect::new(b.x + s[0], b.y + s[2], b.w - s[0] - s[1], b.h - s[2] - s[3]));
    }
    let f = prop(x, w, x.a._NET_FRAME_EXTENTS);
    if f.len() == 4 {
        let [l, r, t, d] = [f[0] as i32, f[1] as i32, f[2] as i32, f[3] as i32];
        return Some(IRect::new(b.x - l, b.y - t, b.w + l + r, b.h + t + d));
    }
    Some(b)
}

/// Bounds of a foreign window passed as a handle.
pub fn frame_bounds(hwnd: super::HWND) -> IRect {
    window_bounds(hwnd as usize as u32).unwrap_or_default()
}

/// Ordinary windows on screen, front to back: (window, bounds, title).
pub fn visible_windows() -> Vec<(u32, IRect, String)> {
    let Some(x) = get() else { return Vec::new() };
    let me = std::process::id();
    let desk = prop(x, x.root, x.a._NET_CURRENT_DESKTOP).first().copied();
    let mut list = clients();
    list.reverse();
    list.into_iter()
        .filter(|w| {
            let on = prop(x, *w, x.a._NET_WM_DESKTOP).first().copied();
            let kind = prop(x, *w, x.a._NET_WM_WINDOW_TYPE);
            pid(*w) != Some(me)
                && !prop(x, *w, x.a._NET_WM_STATE).contains(&x.a._NET_WM_STATE_HIDDEN)
                && (on.is_none() || desk.is_none() || on == desk || on == Some(u32::MAX))
                && !kind.contains(&x.a._NET_WM_WINDOW_TYPE_DESKTOP)
                && !kind.contains(&x.a._NET_WM_WINDOW_TYPE_DOCK)
        })
        .filter_map(|w| window_bounds(w).filter(|r| r.w > 4 && r.h > 4).map(|r| (w, r, title(w))))
        .collect()
}

// ---------------------------------------------------------------------------
// Pictures

/// Shared memory with the X server, for pictures bigger than a few icons.
struct Shm {
    seg: u32,
    ptr: *mut u8,
    len: usize,
}

/// Takes pictures of a window (the root = the screen) over a connection of
/// its own, one after another.
pub struct Grabber {
    x: X,
    shm: Option<Shm>,
    /// The server has no shared memory for us (a remote one).
    plain: bool,
}

// the memory is only touched through `&mut self`
unsafe impl Send for Grabber {}

impl Grabber {
    pub fn new() -> Option<Self> {
        let x = connect()?;
        let plain = !matches!(x.c.extension_information(shm::X11_EXTENSION_NAME), Ok(Some(_)));
        Some(Self { x, shm: None, plain })
    }

    fn drop_shm(&mut self) {
        if let Some(s) = self.shm.take() {
            let _ = self.x.c.shm_detach(s.seg);
            let _ = self.x.c.flush();
            unsafe { libc::shmdt(s.ptr as *const _) };
        }
    }

    fn make_shm(&mut self, len: usize) -> bool {
        if self.shm.as_ref().is_some_and(|s| s.len >= len) {
            return true;
        }
        self.drop_shm();
        unsafe {
            let id = libc::shmget(libc::IPC_PRIVATE, len, libc::IPC_CREAT | 0o600);
            if id < 0 {
                return false;
            }
            let ptr = libc::shmat(id, std::ptr::null(), 0);
            let attached = ptr as isize != -1
                && self.x.c.generate_id().is_ok_and(|seg| {
                    let ok = self.x.c.shm_attach(seg, id as u32, false).is_ok_and(|c| c.check().is_ok());
                    if ok {
                        self.shm = Some(Shm { seg, ptr: ptr as *mut u8, len });
                    }
                    ok
                });
            // gone by itself once both sides have let go of it
            libc::shmctl(id, libc::IPC_RMID, std::ptr::null_mut());
            if !attached && ptr as isize != -1 {
                libc::shmdt(ptr);
            }
            attached
        }
    }

    /// `r` of `drawable` (in its coordinates, all inside it) as BGRA rows into `out`.
    pub fn grab(&mut self, drawable: u32, r: IRect, out: &mut Vec<u8>) -> Result<(), String> {
        let len = r.w.max(0) as usize * r.h.max(0) as usize * 4;
        if len == 0 {
            return Err("an empty area".into());
        }
        if !self.plain && !self.make_shm(len) {
            self.plain = true;
        }
        out.clear();
        if let Some(s) = self.shm.as_ref().filter(|_| !self.plain) {
            let c = self.x.c.shm_get_image(drawable, r.x as i16, r.y as i16, r.w as u16, r.h as u16, !0, ImageFormat::Z_PIXMAP.into(), s.seg, 0);
            let a = c.map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
            check_depth(a.depth)?;
            // the server has written it before it answered
            out.extend_from_slice(unsafe { std::slice::from_raw_parts(s.ptr, len) });
            return Ok(());
        }
        let c = self.x.c.get_image(ImageFormat::Z_PIXMAP, drawable, r.x as i16, r.y as i16, r.w as u16, r.h as u16, !0);
        let a = c.map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
        check_depth(a.depth)?;
        if a.data.len() < len {
            return Err("a short picture".into());
        }
        out.extend_from_slice(&a.data[..len]);
        Ok(())
    }

    pub fn root(&self) -> u32 {
        self.x.root
    }

    /// A picture of `w` alone, also when it's covered: its pixmap (freed
    /// with `free`), and the size.
    pub fn window_pixmap(&self, w: u32) -> Option<(u32, i32, i32)> {
        let c = &self.x.c;
        c.composite_query_version(0, 4).ok()?.reply().ok()?;
        // composited by the desktop already: refused, and that's fine
        if let Ok(k) = c.composite_redirect_window(w, x11rb::protocol::composite::Redirect::AUTOMATIC) {
            k.ignore_error();
        }
        let p = c.generate_id().ok()?;
        c.composite_name_window_pixmap(w, p).ok()?.check().ok()?;
        let g = c.get_geometry(p).ok()?.reply().ok()?;
        Some((p, g.width as i32, g.height as i32))
    }

    pub fn free(&self, pixmap: u32) {
        let _ = self.x.c.free_pixmap(pixmap);
        let _ = self.x.c.flush();
    }

    /// The pointer's picture: its top left corner on the screen, its size,
    /// premultiplied ARGB pixels.
    pub fn cursor(&self) -> Option<(i32, i32, i32, i32, Vec<u32>)> {
        let r = self.x.c.xfixes_get_cursor_image().ok()?.reply().ok()?;
        Some((r.x as i32 - r.xhot as i32, r.y as i32 - r.yhot as i32, r.width as i32, r.height as i32, r.cursor_image))
    }
}

impl Drop for Grabber {
    fn drop(&mut self) {
        self.drop_shm();
    }
}

fn check_depth(d: u8) -> Result<(), String> {
    if d == 24 || d == 32 { Ok(()) } else { Err(format!("a screen of {d} bits per pixel, blinker needs 24")) }
}

/// The part of the screen `r` (inside it).
pub fn grab_screen(r: IRect) -> Result<RgbaImage, String> {
    let mut g = Grabber::new().ok_or("no X server")?;
    let mut px = Vec::new();
    let root = g.root();
    g.grab(root, r, &mut px)?;
    for p in px.chunks_exact_mut(4) {
        p.swap(0, 2);
        p[3] = 255;
    }
    RgbaImage::from_raw(r.w as u32, r.h as u32, px).ok_or_else(|| "bad image size".into())
}
