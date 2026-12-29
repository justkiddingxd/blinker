//! Linux platform layer with the API of the Win32 one (`src/win.rs`), so the
//! rest of blinker is shared.
//!
//! Windows go through X11 (XWayland in a Wayland session): only there can a
//! program place its own windows, which the capture and the card need. What
//! X11 can't do in a Wayland session (pictures of the screen, global
//! shortcuts) goes through the desktop portal, see `portal`.

#![allow(dead_code)]

pub mod ffmpeg;
pub mod gnome;
pub mod portal;
pub mod vk;
pub mod x;

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::ffi::c_void;
use std::os::fd::{AsRawFd, IntoRawFd};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use x11rb::connection::Connection;
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{self, ConnectionExt as _};
use x11rb::wrapper::ConnectionExt as _;

pub use crate::geom::{IRect, Monitor};
pub use x::{cursor_pos, monitors, refresh_rate, virtual_screen, window_bounds};

/// An X11 window (its id).
#[allow(clippy::upper_case_acronyms)]
pub type HWND = *mut c_void;

fn id(hwnd: HWND) -> u32 {
    hwnd as usize as u32
}

/// The session is a Wayland one (our windows are then XWayland's).
pub fn wayland() -> bool {
    static W: OnceLock<bool> = OnceLock::new();
    *W.get_or_init(|| {
        std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()) || std::env::var("XDG_SESSION_TYPE").is_ok_and(|v| v == "wayland")
    })
}

/// The desktop, in lower case ("gnome", "kde", "sway"…).
pub fn desktop() -> String {
    std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_lowercase()
}

pub fn monitor_at(monitors: &[Monitor], x: i32, y: i32) -> Option<Monitor> {
    monitors.iter().find(|m| m.rect.contains(x, y)).or_else(|| monitors.first()).copied()
}

// ---------------------------------------------------------------------------
// Process

static EXE: OnceLock<PathBuf> = OnceLock::new();

/// blinker's file as it was when this process started: after an update
/// `current_exe` follows the old file to its new name.
pub fn exe() -> PathBuf {
    EXE.get_or_init(|| std::env::current_exe().unwrap_or_default()).clone()
}

pub fn init_process() {
    exe();
    wayland();
    // winit works the scale out its own way: one answer for both
    if std::env::var_os("WINIT_X11_SCALE_FACTOR").is_none() {
        // SAFETY: the first thing `main` does, no other thread runs yet
        unsafe { std::env::set_var("WINIT_X11_SCALE_FACTOR", format!("{}", x::scale())) };
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |f: &str| args.iter().any(|a| a == f);
    // settings, editors and pins go away with the tray
    let windowed = ["--pin", "--text", "--settings", "--history", "--edit", "--video"].iter().any(|f| has(f));
    if windowed || args.iter().any(|a| !a.starts_with("--") && Path::new(a).is_file()) {
        if let Some(s) = bind(&format!("proc-{}", std::process::id())) {
            std::thread::spawn(move || {
                while let Some(m) = receive(&s) {
                    if m == "quit" {
                        let _ = std::fs::remove_file(socket_path(&format!("proc-{}", std::process::id())));
                        std::process::exit(0);
                    }
                }
            });
        }
    }
}

pub fn trim_memory() {
    unsafe { libc::malloc_trim(0) };
}

pub fn current_thread_id() -> u32 {
    0
}

pub fn post_thread_message(_thread_id: u32, _msg: u32) {}

/// A system program by name, if it's installed.
pub fn tool(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into());
    std::env::split_paths(&path).map(|d| d.join(name)).find(|p| p.is_file())
}

/// Runs a system program without waiting for it.
fn start(cmd: &mut Command) -> bool {
    match cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
        Ok(mut c) => {
            // reaped when it ends
            std::thread::spawn(move || c.wait());
            true
        }
        Err(_) => false,
    }
}

// ---------------------------------------------------------------------------
// Single instance and signals between processes: a lock file held while a
// process lives, datagram sockets to poke it.

fn run_dir() -> PathBuf {
    // sockets: a folder only this user gets into, gone with the session
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|d| d.is_dir()).map(|d| d.join("blinker")).unwrap_or_else(|| crate::config::cache_dir().join("run"));
    use std::os::unix::fs::DirBuilderExt;
    let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir);
    dir
}

fn clean(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c.to_ascii_lowercase() } else { '-' }).collect()
}

fn socket_path(name: &str) -> PathBuf {
    run_dir().join(format!("{}.sock", clean(name)))
}

fn bind(name: &str) -> Option<UnixDatagram> {
    let path = socket_path(name);
    let _ = std::fs::remove_file(&path);
    UnixDatagram::bind(path).ok()
}

/// The next message; None when the socket is broken.
fn receive(s: &UnixDatagram) -> Option<String> {
    let mut buf = [0u8; 4096];
    let n = s.recv(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf[..n]).into_owned())
}

/// Sends `msg` to the process listening as `name`; false if there is none.
pub fn send_to(name: &str, msg: &str) -> bool {
    let Ok(s) = UnixDatagram::unbound() else { return false };
    let _ = s.set_nonblocking(true);
    match s.send_to(msg.as_bytes(), socket_path(name)) {
        Ok(_) => true,
        // its queue is full of the same: it is there, and awake soon
        Err(e) => e.kind() == std::io::ErrorKind::WouldBlock,
    }
}

const SHELL: &str = "BlinkerShell";

/// The tray process' messages: `each` gets them on a thread of their own.
pub fn listen(each: impl Fn(&str) + Send + 'static) {
    let Some(s) = bind(SHELL) else {
        crate::config::log::error("tray: no socket for messages");
        return;
    };
    std::thread::spawn(move || {
        while let Some(m) = receive(&s) {
            each(&m);
        }
    });
}

fn lock_file(name: &str) -> Option<std::fs::File> {
    std::fs::File::options().create(true).truncate(false).write(true).open(run_dir().join(format!("{}.lock", clean(name)))).ok()
}

pub struct InstanceGuard(#[allow(dead_code)] std::fs::File);

pub fn acquire_instance() -> Option<InstanceGuard> {
    let f = lock_file(SHELL)?;
    f.try_lock().ok()?;
    Some(InstanceGuard(f))
}

/// What another start asks the running tray for: `blinker --capture` and
/// the like can be put on a key in the desktop's settings.
pub fn signal_existing_instance() {
    let args: Vec<String> = std::env::args().collect();
    let action = crate::shell::ACTIONS.iter().map(|(name, _)| *name).find(|n| args.iter().any(|a| a.strip_prefix("--") == Some(n)));
    send_to(SHELL, action.unwrap_or("activate"));
}

/// Tells every blinker process to quit (the tray included).
pub fn signal_quit() {
    send_to(SHELL, "quit");
    let me = format!("proc-{}", std::process::id());
    for e in std::fs::read_dir(run_dir()).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(n) = name.strip_suffix(".sock").filter(|n| n.starts_with("proc-") && *n != me)
            && !send_to(n, "quit")
        {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// A named event this process waits on (see `wait_event`).
pub fn create_event(name: &str) -> Option<isize> {
    bind(name).map(|s| s.into_raw_fd() as isize)
}

pub fn wait_event(event: isize, ms: u32) -> bool {
    let fd = event as i32;
    let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    if unsafe { libc::poll(&mut p, 1, ms as i32) } <= 0 || p.revents & libc::POLLIN == 0 {
        return false;
    }
    // several signals in a row are one
    let mut buf = [0u8; 64];
    while unsafe { libc::recv(fd, buf.as_mut_ptr() as *mut c_void, buf.len(), libc::MSG_DONTWAIT) } >= 0 {}
    true
}

/// Signals a named event; false if no process waits on it.
pub fn signal_event(name: &str) -> bool {
    send_to(name, "1")
}

/// "The tray process is running" (its lock is held).
pub fn window_class_exists(class: &str) -> bool {
    let Some(f) = lock_file(class) else { return false };
    match f.try_lock() {
        Ok(()) => {
            let _ = f.unlock();
            false
        }
        Err(_) => true,
    }
}

/// Message to the tray process (`runtime::WM_*` codes).
pub fn post_to_window_class(class: &str, msg: u32) {
    send_to(class, &format!("msg {msg}"));
}

// ---------------------------------------------------------------------------
// The clipboard: X11 keeps nothing itself, the program that copied answers
// for it as long as it runs. So the tray holds what windows about to close copy.

/// What was copied, held by this process.
pub fn clipboard<R>(f: impl FnOnce(&mut arboard::Clipboard) -> Result<R, arboard::Error>) -> Result<R, arboard::Error> {
    static C: Mutex<Option<arboard::Clipboard>> = Mutex::new(None);
    let mut c = C.lock().unwrap();
    if c.is_none() {
        *c = Some(arboard::Clipboard::new()?);
    }
    f(c.as_mut().expect("just made"))
}

/// Hands a copy over to the tray through a file; false without a tray (or
/// when this is the tray).
pub fn copy_in_tray(kind: &str, write: impl FnOnce(&Path) -> bool) -> bool {
    if crate::shell::is_tray() || !window_class_exists(SHELL) {
        return false;
    }
    let dir = crate::config::cache_dir().join("copy");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("{}-{kind}", std::process::id()));
    write(&path) && send_to(SHELL, &format!("copy-{kind} {}", path.display()))
}

// ---------------------------------------------------------------------------
// Our windows

pub fn hwnd_of(h: &impl HasWindowHandle) -> Option<HWND> {
    match h.window_handle().ok()?.as_raw() {
        RawWindowHandle::Xlib(h) => Some(h.window as usize as HWND),
        RawWindowHandle::Xcb(h) => Some(h.window.get() as usize as HWND),
        _ => None,
    }
}

/// Windows the window manager keeps its hands off (see `unmanage`).
static OWN: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// The window manager leaves the window alone: no focus taken, its place
/// exactly as given. Only before it is shown.
fn unmanage(w: u32) {
    let Some(x) = x::get() else { return };
    let _ = x.c.change_window_attributes(w, &xproto::ChangeWindowAttributesAux::new().override_redirect(1));
    let _ = x.c.flush();
    let mut own = OWN.lock().unwrap();
    if !own.contains(&w) {
        own.push(w);
    }
}

fn unmanaged(w: u32) -> bool {
    OWN.lock().unwrap().contains(&w)
}

/// Asks the window manager for something about `w`.
fn ask_wm(w: u32, kind: u32, data: [u32; 5]) {
    let Some(x) = x::get() else { return };
    let e = xproto::ClientMessageEvent::new(32, w, kind, data);
    let mask = xproto::EventMask::SUBSTRUCTURE_REDIRECT | xproto::EventMask::SUBSTRUCTURE_NOTIFY;
    let _ = x.c.send_event(false, x.root, mask, e);
    let _ = x.c.flush();
}

/// One of our windows by its title.
pub fn find_window(title: &str) -> Option<HWND> {
    x::clients().into_iter().find(|w| x::title(*w) == title).map(|w| w as usize as HWND)
}

pub fn set_window_rect(hwnd: HWND, r: IRect, topmost: bool) {
    let Some(x) = x::get() else { return };
    let w = id(hwnd);
    let mut aux = xproto::ConfigureWindowAux::new().x(r.x).y(r.y).width(r.w.max(1) as u32).height(r.h.max(1) as u32);
    if topmost && unmanaged(w) {
        aux = aux.stack_mode(xproto::StackMode::ABOVE);
    }
    let _ = x.c.configure_window(w, &aux);
    let _ = x.c.flush();
    if topmost && !unmanaged(w) {
        ask_wm(w, x.a._NET_WM_STATE, [1, x.a._NET_WM_STATE_ABOVE, 0, 1, 0]);
    }
}

pub fn window_rect(hwnd: HWND) -> IRect {
    x::plain_bounds(id(hwnd)).unwrap_or_default()
}

/// X11 has one scale for all the monitors.
pub fn window_scale(_hwnd: HWND) -> f32 {
    x::scale()
}

pub fn disable_transitions(_hwnd: HWND) {}

/// The card: placed to the pixel, never takes the focus.
pub fn no_dwm_border(hwnd: HWND) {
    unmanage(id(hwnd));
}

/// Windows only (see `src/win.rs`): the whole window is the client area here.
pub const TOP_ROW: i32 = 0;

/// The parts of the window that are there: the rest is neither seen nor
/// catches the mouse.
pub fn set_shape(hwnd: HWND, parts: &[IRect]) {
    let Some(x) = x::get() else { return };
    let rects: Vec<xproto::Rectangle> =
        parts.iter().map(|r| xproto::Rectangle { x: r.x as i16, y: r.y as i16, width: r.w.max(0) as u16, height: r.h.max(0) as u16 }).collect();
    for kind in [shape::SK::BOUNDING, shape::SK::INPUT] {
        let _ = x.c.shape_rectangles(shape::SO::SET, kind, xproto::ClipOrdering::UNSORTED, id(hwnd), 0, 0, &rects);
    }
    let _ = x.c.flush();
}

/// The capture's window, over everything. X11: kept away from the window
/// manager. In a Wayland session the keyboard goes only to a window that is
/// managed: a full-screen one over all the monitors.
pub fn make_overlay(hwnd: HWND) {
    let Some(x) = x::get() else { return };
    let w = id(hwnd);
    if !wayland() {
        unmanage(w);
        return;
    }
    let a = &x.a;
    let states = [a._NET_WM_STATE_FULLSCREEN, a._NET_WM_STATE_ABOVE, a._NET_WM_STATE_SKIP_TASKBAR, a._NET_WM_STATE_SKIP_PAGER];
    let _ = x.c.change_property32(xproto::PropMode::REPLACE, w, a._NET_WM_STATE, xproto::AtomEnum::ATOM, &states);
    let ms = monitors();
    let by = |key: &dyn Fn(&Monitor) -> i32| (0..ms.len()).min_by_key(|i| key(&ms[*i])).unwrap_or(0) as u32;
    let edges = [by(&|m| m.rect.y), by(&|m| -m.rect.bottom()), by(&|m| m.rect.x), by(&|m| -m.rect.right())];
    let _ = x.c.change_property32(xproto::PropMode::REPLACE, w, a._NET_WM_FULLSCREEN_MONITORS, xproto::AtomEnum::CARDINAL, &edges);
    let _ = x.c.flush();
    ask_wm(w, a._NET_WM_FULLSCREEN_MONITORS, [edges[0], edges[1], edges[2], edges[3], 1]);
}

/// Invisible but rendering (revealed after its first real frames). Up to the
/// compositor: without one the window is simply there.
pub fn cloak(hwnd: HWND, on: bool) {
    let Some(x) = x::get() else { return };
    let p = x.a._NET_WM_WINDOW_OPACITY;
    if on {
        let _ = x.c.change_property32(xproto::PropMode::REPLACE, id(hwnd), p, xproto::AtomEnum::CARDINAL, &[0]);
    } else {
        let _ = x.c.delete_property(id(hwnd), p);
    }
    let _ = x.c.flush();
}

/// A window already open, asked for again: back from the taskbar, in front.
pub fn raise(hwnd: HWND) {
    force_foreground(hwnd);
}

pub fn force_foreground(hwnd: HWND) {
    let Some(x) = x::get() else { return };
    let w = id(hwnd);
    let _ = x.c.configure_window(w, &xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE));
    if unmanaged(w) {
        // nobody else gives it the focus; refused while it isn't shown yet
        if let Ok(c) = x.c.set_input_focus(xproto::InputFocus::POINTER_ROOT, w, x11rb::CURRENT_TIME) {
            c.ignore_error();
        }
        let _ = x.c.flush();
    } else {
        // 2: asked by the user's own action, as from a taskbar
        ask_wm(w, x.a._NET_ACTIVE_WINDOW, [2, x11rb::CURRENT_TIME, 0, 0, 0]);
    }
}

pub fn is_foreground(hwnd: HWND) -> bool {
    let Some(x) = x::get() else { return true };
    let focus = x.c.get_input_focus().ok().and_then(|c| c.reply().ok()).map(|r| r.focus);
    focus == Some(id(hwnd)) || (!unmanaged(id(hwnd)) && x::active() == Some(id(hwnd)))
}

/// Liquid Glass is a Mac's.
pub fn glass_available() -> bool {
    false
}

pub fn window_glass(_hwnd: HWND, _rect: (f32, f32, f32, f32), _radius: f32, _bg: u32) -> bool {
    false
}

pub fn window_backdrop(_hwnd: HWND, _tint: u32, _alpha: f32) -> bool {
    false
}

/// winit already asks for no title bar.
pub fn style_borderless(_hwnd: HWND) {}

/// Shows / hides without activating.
pub fn show_window(hwnd: HWND, show: bool) {
    let Some(x) = x::get() else { return };
    let w = id(hwnd);
    if show {
        let _ = x.c.map_window(w);
    } else {
        let _ = x.c.unmap_window(w);
        // for the window manager: hidden, not minimized (ICCCM 4.1.4)
        let e = xproto::UnmapNotifyEvent { response_type: xproto::UNMAP_NOTIFY_EVENT, sequence: 0, event: x.root, window: w, from_configure: false };
        let mask = xproto::EventMask::SUBSTRUCTURE_REDIRECT | xproto::EventMask::SUBSTRUCTURE_NOTIFY;
        let _ = x.c.send_event(false, x.root, mask, e);
    }
    let _ = x.c.flush();
}

pub fn safe_top_at(_x: i32, _y: i32) -> i32 {
    0
}

pub fn key_down(vk: u32) -> bool {
    // the shift, ctrl, alt and super on either side
    let either = match vk as u16 {
        vk::VK_SHIFT => [vk::VK_LSHIFT, vk::VK_RSHIFT],
        vk::VK_CONTROL => [vk::VK_LCONTROL, vk::VK_RCONTROL],
        vk::VK_MENU => [vk::VK_LMENU, vk::VK_RMENU],
        v => [v, v],
    };
    let down = x::keys_down();
    either.iter().any(|v| x::keymap().code(*v as u32).is_some_and(|c| down[c as usize / 8] & (1 << (c % 8)) != 0))
}

// ---------------------------------------------------------------------------
// Shell helpers

pub fn message_box(title: &str, text: &str) {
    crate::config::log::info(format!("message: {title}: {text}"));
    let tries: [(&str, Vec<String>); 3] = [
        ("zenity", vec!["--info".into(), "--no-markup".into(), format!("--title={title}"), format!("--text={text}")]),
        ("kdialog", vec!["--title".into(), title.into(), "--msgbox".into(), text.into()]),
        ("notify-send", vec!["-a".into(), "blinker".into(), "--".into(), title.into(), text.into()]),
    ];
    for (name, args) in tries {
        if let Some(p) = tool(name)
            && Command::new(p).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok()
        {
            return;
        }
    }
}

/// Windows only: the NVIDIA overlay doesn't run on Linux.
pub fn nvidia_overlay() -> bool {
    false
}

/// Into the desktop's trash.
pub fn trash(path: &Path) -> bool {
    let gone = |c: &mut Command| c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    gone(Command::new("gio").args(["trash", "--"]).arg(path)) || gone(Command::new("kioclient").arg("move").arg(path).arg("trash:/"))
}

/// `path` as a file:// address.
pub fn file_uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut out = String::from("file://");
    for b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(b) { out.push(*b as char) } else { out.push_str(&format!("%{b:02X}")) }
    }
    out
}

/// The file manager with the file selected, or just its folder.
pub fn reveal_in_explorer(path: &Path) {
    let path = path.to_path_buf();
    std::thread::spawn(move || {
        if portal::show_in_folder(&file_uri(&path)).is_err()
            && let Some(dir) = path.parent()
        {
            open_path(dir);
        }
    });
}

pub fn open_path(path: &Path) {
    start(Command::new("xdg-open").arg(path));
}

/// Opens a web address in the default browser.
pub fn open_url(url: &str) {
    start(Command::new("xdg-open").arg(url));
}

/// Some program opens `scheme://` links.
pub fn url_scheme_registered(scheme: &str) -> bool {
    Command::new("xdg-mime")
        .args(["query", "default", &format!("x-scheme-handler/{scheme}")])
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|o| !o.stdout.trim_ascii().is_empty())
}

/// The language or any of the keyboard layouts is Russian, Ukrainian,
/// Belarusian or Kazakh.
pub fn system_is_russian() -> bool {
    let lang = ["LC_ALL", "LC_MESSAGES", "LANG"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty())).unwrap_or_default();
    if ["ru", "uk", "be", "kk"].iter().any(|l| lang.starts_with(l)) {
        return true;
    }
    x::layouts().iter().any(|l| ["ru", "ua", "by", "kz"].contains(&l.as_str()))
}

/// The file that starts blinker: the AppImage when it runs from one.
pub fn launcher() -> PathBuf {
    std::env::var_os("APPIMAGE").map(PathBuf::from).unwrap_or_else(exe)
}

fn desktop_entry(args: &str, extra: &str) -> String {
    // quoted as the desktop entry spec wants it
    let exe = launcher().to_string_lossy().replace('\\', "\\\\\\\\").replace('"', "\\\\\"").replace('`', "\\\\`").replace('$', "\\\\$").replace('%', "%%");
    format!(
        "[Desktop Entry]\nType=Application\nName=blinker\nComment=Screenshots and screen recording\nExec=\"{exe}\" {args}\nIcon=blinker\nTerminal=false\nCategories=Utility;Graphics;\n{extra}"
    )
}

/// Writes `text` if the file doesn't have it already; true if it did.
fn write_changed(path: &Path, text: &[u8]) -> std::io::Result<bool> {
    if std::fs::read(path).is_ok_and(|t| t == text) {
        return Ok(false);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, text)?;
    Ok(true)
}

/// blinker among the desktop's programs, with its icon, and `blinker://`
/// links opening it.
pub fn register_url_scheme() {
    let Some(data) = dirs::data_dir() else { return };
    let icon = crate::theme::logo(256);
    let mut png = Vec::new();
    let _ = image::ImageEncoder::write_image(image::codecs::png::PngEncoder::new(&mut png), icon.as_raw(), 256, 256, image::ExtendedColorType::Rgba8);
    let _ = write_changed(&data.join("icons/hicolor/256x256/apps/blinker.png"), &png);
    let entry = desktop_entry("%u", "MimeType=x-scheme-handler/blinker;\nStartupWMClass=Blinker\n");
    let dir = data.join("applications");
    match write_changed(&dir.join("blinker.desktop"), entry.as_bytes()) {
        Ok(true) => {
            start(Command::new("update-desktop-database").arg(&dir));
            start(Command::new("xdg-mime").args(["default", "blinker.desktop", "x-scheme-handler/blinker"]));
        }
        Ok(false) => {}
        Err(e) => crate::config::log::error(format!("desktop entry: {e}")),
    }
}

/// Starts with the session (the tray, no window).
pub fn set_autostart(enable: bool) -> bool {
    let Some(path) = dirs::config_dir().map(|d| d.join("autostart/blinker.desktop")) else { return false };
    if !enable {
        return match std::fs::remove_file(&path) {
            Ok(()) => true,
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        };
    }
    write_changed(&path, desktop_entry("--background", "X-GNOME-Autostart-enabled=true\n").as_bytes()).is_ok()
}

/// An HTTP request for `upload`, by curl: (status, response text, curl's
/// error code on failure).
pub fn http_request(method: &str, url: &str, headers: &[(&str, String)], body: &[u8], progress: &AtomicU32) -> (u32, String, Option<i32>) {
    use std::io::{Read, Write};
    use std::os::unix::fs::OpenOptionsExt;
    // the headers (keys among them) and the address go in a file only this
    // user can read: a command line is there for everyone
    static N: AtomicU32 = AtomicU32::new(0);
    let conf = run_dir().join(format!("curl-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let quote = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace(['\r', '\n'], " "));
    let mut text = format!("url = {}\nrequest = {}\nuser-agent = \"Blinker/{}\"\n", quote(url), quote(method), env!("CARGO_PKG_VERSION"));
    for (k, v) in headers {
        text += &format!("header = {}\n", quote(&format!("{k}: {v}")));
    }
    if !body.is_empty() || method != "GET" {
        text += "data-binary = \"@-\"\nheader = \"Expect:\"\n";
        if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
            text += "header = \"Content-Type:\"\n";
        }
    }
    let written = std::fs::OpenOptions::new().create(true).truncate(true).write(true).mode(0o600).open(&conf).and_then(|mut f| f.write_all(text.as_bytes()));
    if let Err(e) = written {
        return (0, e.to_string(), Some(-1));
    }
    let child = Command::new("curl")
        .args(["-q", "-sS", "--proto", "=http,https", "--connect-timeout", "15", "--speed-limit", "1", "--speed-time", "60", "-w", "\n%{http_code}", "-K"])
        .arg(&conf)
        // an upload isn't sent on to somewhere else
        .args((method == "GET").then_some("-L"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_file(&conf);
            return (0, format!("curl: {e}"), Some(-1));
        }
    };
    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let (mut out, mut err) = (Vec::new(), String::new());
    std::thread::scope(|s| {
        s.spawn(|| {
            if let Some(mut i) = stdin {
                let mut sent = 0usize;
                for c in body.chunks(64 * 1024) {
                    if i.write_all(c).is_err() {
                        break;
                    }
                    sent += c.len();
                    // curl takes the whole body in before it sends it: the
                    // last stretch is the server's answer
                    progress.store((sent as f64 / body.len() as f64 * 900.0) as u32, Ordering::Relaxed);
                }
            }
        });
        s.spawn(|| {
            if let Some(mut e) = stderr {
                let _ = e.read_to_string(&mut err);
            }
        });
        if let Some(mut o) = stdout {
            let _ = o.read_to_end(&mut out);
        }
    });
    let status = child.wait();
    let _ = std::fs::remove_file(&conf);
    match status {
        Ok(s) if s.success() => {
            progress.store(1000, Ordering::Relaxed);
            let out = String::from_utf8_lossy(&out).into_owned();
            let (text, code) = out.rsplit_once('\n').unwrap_or(("", &out));
            (code.trim().parse().unwrap_or(0), text.to_string(), None)
        }
        Ok(s) => (0, err.trim().trim_start_matches("curl: ").to_string(), Some(s.code().unwrap_or(-1))),
        Err(e) => (0, e.to_string(), Some(-1)),
    }
}

/// The descriptor a child process may keep (see `portal::Cast`).
pub fn inherit(fd: &impl AsRawFd) {
    unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, 0) };
}
