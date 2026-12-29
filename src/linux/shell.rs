//! The always-on part of blinker on Linux: the tray icon (StatusNotifierItem),
//! the global hotkeys (X11 key grabs; on Wayland the desktop portal or GNOME's
//! own shortcuts) and the messages of the other blinker processes.

use crate::config::{HotkeyAction, TrayAction};
use crate::hotkey;
use crate::i18n::l;
use crate::runtime::{Command, HomeTab, Shared, WM_RELOAD_HOTKEYS, WM_RESTART, WM_SUSPEND_HOTKEYS};
use crate::win::{self, vk, x};
use ksni::blocking::{Handle, TrayMethods};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{ConnectionExt as _, GrabMode, ModMask};

/// `blinker --capture` and so on with blinker running: does it. For the
/// desktop's own shortcuts, where programs can't have global ones.
pub const ACTIONS: [(&str, HotkeyAction); 10] = [
    ("capture", HotkeyAction::Region),
    ("screen", HotkeyAction::Screen),
    ("window", HotkeyAction::Window),
    ("last", HotkeyAction::Last),
    ("read-text", HotkeyAction::Text),
    ("pick", HotkeyAction::Pick),
    ("record", HotkeyAction::Record),
    ("gif", HotkeyAction::RecordGif),
    ("pause", HotkeyAction::Pause),
    ("replay", HotkeyAction::Replay),
];

static TRAY: OnceLock<Handle<Icon>> = OnceLock::new();
static IS_TRAY: AtomicBool = AtomicBool::new(false);
/// Which set of hotkeys is on: a thread with an older one ends.
static KEYS: AtomicU32 = AtomicU32::new(0);
/// The keys are among GNOME's own shortcuts; held while they change.
static IN_GNOME: Mutex<bool> = Mutex::new(false);

/// This process is the tray's.
pub fn is_tray() -> bool {
    IS_TRAY.load(Ordering::Relaxed)
}

pub struct ShellHandle;

impl ShellHandle {
    pub fn shutdown(self) {
        KEYS.fetch_add(1, Ordering::SeqCst);
        leave_gnome();
        if let Some(t) = TRAY.get() {
            t.shutdown().wait();
        }
    }
}

pub fn spawn(shared: Arc<Shared>) -> ShellHandle {
    IS_TRAY.store(true, Ordering::Relaxed);
    let s = shared.clone();
    win::listen(move |m| message(&s, m));
    if let Some(k) = missing() {
        crate::config::log::error(k);
    }
    let s = shared.clone();
    // no tray to sit in yet (a session still starting, GNOME without the
    // extension): it waits for one
    std::thread::spawn(move || match (Icon { shared: s }).assume_sni_available(true).spawn() {
        Ok(h) => {
            let _ = TRAY.set(h);
        }
        Err(e) => crate::config::log::error(format!("tray icon: {e}")),
    });
    register(&shared);
    ShellHandle
}

/// What blinker needs from the system and doesn't find, for the log.
fn missing() -> Option<String> {
    let mut list: Vec<&str> = ["ffmpeg", "ffprobe", "curl", "xdg-open"].into_iter().filter(|t| win::tool(t).is_none()).collect();
    if win::tool("parec").is_none() {
        list.push("parec (pulseaudio-utils)");
    }
    if win::wayland() && win::tool("gst-launch-1.0").is_none() {
        list.push("gst-launch-1.0 (gstreamer1.0-tools)");
    }
    (!list.is_empty()).then(|| format!("not installed: {}", list.join(", ")))
}

fn message(shared: &Arc<Shared>, m: &str) {
    let (what, rest) = m.split_once(' ').unwrap_or((m, ""));
    match what {
        "activate" => shared.push(Command::OpenHome(HomeTab::Capture)),
        "quit" => shared.push(Command::Quit),
        "msg" => match rest.parse::<u32>() {
            Ok(WM_RELOAD_HOTKEYS) => {
                register(shared);
                shared.push(Command::Reconfigure);
            }
            Ok(WM_SUSPEND_HOTKEYS) => {
                KEYS.fetch_add(1, Ordering::SeqCst);
                leave_gnome();
            }
            Ok(WM_RESTART) => shared.push(Command::Restart),
            _ => {}
        },
        "copy-text" | "copy-image" | "copy-file" => {
            let path = std::path::Path::new(rest);
            match what {
                "copy-text" => crate::output::copy_text(&std::fs::read_to_string(path).unwrap_or_default()),
                "copy-image" => {
                    if let Ok(img) = image::ImageReader::open(path).and_then(|r| r.with_guessed_format()).map_err(|e| e.to_string()).and_then(|r| r.decode().map_err(|e| e.to_string())) {
                        crate::output::copy_image(&img.to_rgba8());
                    }
                }
                _ => {
                    use std::os::unix::ffi::OsStringExt;
                    let name = std::ffi::OsString::from_vec(std::fs::read(path).unwrap_or_default());
                    crate::output::copy_file(std::path::Path::new(&name));
                }
            }
            let _ = std::fs::remove_file(path);
        }
        _ => {
            if let Some((_, a)) = ACTIONS.iter().find(|(n, _)| *n == what) {
                shared.push(command_of(*a));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Hotkeys

fn command_of(a: HotkeyAction) -> Command {
    match a {
        HotkeyAction::Region => Command::CaptureRegion,
        HotkeyAction::Screen => Command::CaptureScreen,
        HotkeyAction::Window => Command::CaptureWindow,
        HotkeyAction::Last => Command::CaptureLast,
        HotkeyAction::Record => Command::Record,
        HotkeyAction::RecordGif => Command::RecordGif,
        HotkeyAction::Pause => Command::RecordPause,
        HotkeyAction::Replay => Command::ReplaySave,
        HotkeyAction::Pick => Command::PickColor,
        HotkeyAction::Text => Command::CaptureText,
    }
}

/// The settings' keys, taken anew (the ones before are let go).
fn register(shared: &Arc<Shared>) {
    let n = KEYS.fetch_add(1, Ordering::SeqCst) + 1;
    let s = shared.clone();
    std::thread::spawn(move || {
        // the thread before gives its keys back first
        std::thread::sleep(Duration::from_millis(120));
        if KEYS.load(Ordering::SeqCst) != n {
            return;
        }
        if win::wayland() { ask_portal(&s, n) } else { grab_keys(&s, n) }
    });
}

fn failed(shared: &Shared, list: std::collections::HashSet<String>) {
    crate::config::save_failed_hotkeys(&list);
    shared.hotkeys.lock().unwrap().failed = list;
}

fn grab_keys(shared: &Shared, n: u32) {
    let cfg = shared.config();
    let mut bad = std::collections::HashSet::new();
    let Some(x) = x::connect() else { return };
    let map = x::read_keymap(&x).unwrap_or_default();
    let mut taken: Vec<(u8, u16, HotkeyAction)> = Vec::new();
    // caps lock and num lock don't make it another combination
    let locks = [0u16, 2, 16, 18];
    for action in HotkeyAction::ALL {
        for binding in cfg.bindings(action) {
            let key = hotkey::parse(binding).and_then(|c| Some((map.code(c.vk)?, vk::x_mods(c.mods))));
            let ok = key.is_some_and(|(code, mods)| {
                locks.iter().all(|l| {
                    let grab = x.c.grab_key(false, x.root, ModMask::from(mods | l), code, GrabMode::ASYNC, GrabMode::ASYNC);
                    grab.is_ok_and(|c| c.check().is_ok())
                })
            });
            match key {
                Some((code, mods)) if ok => taken.push((code, mods, action)),
                _ => {
                    bad.insert(binding.clone());
                }
            }
        }
    }
    if !bad.is_empty() {
        crate::config::log::error(format!("hotkeys: another program has {}", sorted(&bad)));
    }
    failed(shared, bad);
    // a key held down repeats: only its first press counts
    let mut last = (0u8, 0u32);
    while KEYS.load(Ordering::SeqCst) == n {
        match x.c.poll_for_event() {
            Ok(Some(Event::KeyPress(e))) => {
                let repeat = last.0 == e.detail && e.time.wrapping_sub(last.1) < 40;
                last = (e.detail, e.time);
                let mods = u16::from(e.state) & (1 | 4 | 8 | 64);
                if let Some((_, _, a)) = taken.iter().find(|(c, m, _)| *c == e.detail && *m == mods)
                    && !repeat
                {
                    shared.push(command_of(*a));
                }
            }
            Ok(Some(Event::KeyRelease(e))) => last = (e.detail, e.time),
            Ok(Some(_)) => {}
            Ok(None) => std::thread::sleep(Duration::from_millis(8)),
            Err(e) => {
                crate::config::log::error(format!("hotkeys: {e}"));
                return;
            }
        }
    }
    // the connection closes here, and its grabs with it
}

/// "Ctrl+Shift+4" the way the shortcuts portal writes it.
fn portal_key(binding: &str) -> Option<String> {
    let c = hotkey::parse(binding)?;
    let mut out = String::new();
    for (m, name) in [(vk::MOD_CONTROL, "CTRL+"), (vk::MOD_ALT, "ALT+"), (vk::MOD_SHIFT, "SHIFT+"), (vk::MOD_WIN, "LOGO+")] {
        if c.mods & m != 0 {
            out += name;
        }
    }
    let name = match hotkey::format(hotkey::Combo { mods: 0, vk: c.vk }).as_str() {
        "PrintScreen" => "Print".into(),
        "ScrollLock" => "Scroll_Lock".into(),
        "PageUp" => "Page_Up".into(),
        "PageDown" => "Page_Down".into(),
        "Enter" => "Return".into(),
        "Backspace" => "BackSpace".into(),
        "Esc" => "Escape".into(),
        "Space" => "space".into(),
        "`" => "grave".into(),
        "-" => "minus".into(),
        "=" => "equal".into(),
        "[" => "bracketleft".into(),
        "]" => "bracketright".into(),
        ";" => "semicolon".into(),
        "'" => "apostrophe".into(),
        "," => "comma".into(),
        "." => "period".into(),
        "/" => "slash".into(),
        "\\" => "backslash".into(),
        k if k.starts_with("Num") => k.replace("Num", "KP_"),
        k if k.len() == 1 => k.to_lowercase(),
        k => k.to_string(),
    };
    Some(out + &name)
}

fn sorted(list: &std::collections::HashSet<String>) -> String {
    let mut l: Vec<&str> = list.iter().map(String::as_str).collect();
    l.sort_unstable();
    l.join(", ")
}

/// The settings' keys as lines for niri's `binds { }`.
pub fn niri_binds(cfg: &crate::config::Config) -> String {
    let exe = win::launcher().to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"");
    let mut out = String::new();
    for (name, action) in ACTIONS {
        for key in cfg.bindings(action).iter().filter_map(|b| portal_key(b)) {
            let key = key.replace("CTRL+", "Ctrl+").replace("ALT+", "Alt+").replace("SHIFT+", "Shift+").replace("LOGO+", "Super+");
            out += &format!("    {key} {{ spawn \"{exe}\" \"--{name}\"; }}\n");
        }
    }
    out
}

fn ask_portal(shared: &Arc<Shared>, n: u32) {
    let cfg = shared.config();
    let mut list = Vec::new();
    let mut keys = Vec::new();
    // the settings' bindings by the portal's ids
    let mut of_id = std::collections::HashMap::new();
    let mut unknown = std::collections::HashSet::new();
    for (name, action) in ACTIONS {
        for (i, binding) in cfg.bindings(action).iter().enumerate() {
            let Some(key) = portal_key(binding) else {
                unknown.insert(binding.clone());
                continue;
            };
            let id = if i == 0 { name.to_string() } else { format!("{name}#{}", i + 1) };
            let what = format!("blinker: {}", action.label());
            of_id.insert(id.clone(), binding.clone());
            keys.push(win::gnome::Key { action: name, what: what.clone(), key: key.clone(), binding: binding.clone() });
            list.push((id, what, key));
        }
    }
    if list.is_empty() {
        failed(shared, unknown);
        return;
    }
    let (s, s2) = (shared.clone(), shared.clone());
    let bad = unknown.clone();
    let r = win::portal::shortcuts(
        &list,
        move || KEYS.load(Ordering::SeqCst) == n,
        move |without| {
            // left by a blinker that ended badly, or by one on an older GNOME
            if win::gnome::here() {
                win::gnome::clear();
            }
            let mut bad = bad;
            // none of them (Hyprland without binds of its own for them)
            if without.len() == of_id.len() {
                bad.insert(crate::config::KEYS_NONE.to_string());
            }
            bad.extend(without.iter().filter_map(|id| of_id.get(id).cloned()));
            if !bad.is_empty() {
                crate::config::log::error(format!("hotkeys: the desktop gave no {}", sorted(&bad)));
            }
            if KEYS.load(Ordering::SeqCst) == n {
                failed(&s2, bad);
            }
        },
        move |id| {
            let name = id.split('#').next().unwrap_or(id);
            if let Some((_, a)) = ACTIONS.iter().find(|(a, _)| *a == name) {
                s.push(command_of(*a));
            }
        },
    );
    let Err(e) = r else { return };
    let mut on = IN_GNOME.lock().unwrap();
    if KEYS.load(Ordering::SeqCst) != n {
        return;
    }
    let refused = e.is_empty();
    if !refused && win::gnome::here() {
        match win::gnome::set(&keys) {
            Ok(mut bad) => {
                *on = true;
                crate::config::log::info(format!("hotkeys: among the desktop's own shortcuts ({e})"));
                bad.extend(unknown);
                if !bad.is_empty() {
                    crate::config::log::error(format!("hotkeys: the desktop itself has {}", sorted(&bad)));
                }
                failed(shared, bad);
                return;
            }
            Err(g) => crate::config::log::error(format!("hotkeys: {g}")),
        }
    }
    let why = if refused { "refused in the desktop's question".to_string() } else { format!("this desktop gives programs no global ones ({e}); put `blinker --capture` on a key in its settings") };
    crate::config::log::error(format!("hotkeys: {why}"));
    let mut all: std::collections::HashSet<String> = HotkeyAction::ALL.iter().flat_map(|a| cfg.bindings(*a).to_vec()).collect();
    all.insert(if refused { crate::config::KEYS_REFUSED } else { crate::config::KEYS_NONE }.to_string());
    failed(shared, all);
}

/// The keys out of GNOME's settings: blinker quits, or a new one is typed in.
fn leave_gnome() {
    let mut on = IN_GNOME.lock().unwrap();
    if std::mem::take(&mut *on) {
        win::gnome::clear();
    }
}

// ---------------------------------------------------------------------------
// The tray icon

struct Icon {
    shared: Arc<Shared>,
}

/// The replay started or stopped: the star tile with a red dot while it
/// records, without otherwise.
pub fn tray_state_changed(_shared: &Shared) {
    if let Some(t) = TRAY.get() {
        t.update(|_| {});
    }
}

fn argb(size: u32, live: bool) -> ksni::Icon {
    let img = crate::theme::tray_icon(size, live, size as f32 / 18.0);
    let data = img.pixels().flat_map(|p| [p.0[3], p.0[0], p.0[1], p.0[2]]).collect();
    ksni::Icon { width: size as i32, height: size as i32, data }
}

impl Icon {
    fn live(&self) -> bool {
        self.shared.replay_live.load(Ordering::SeqCst)
    }
}

impl ksni::Tray for Icon {
    fn id(&self) -> String {
        "blinker".into()
    }

    fn title(&self) -> String {
        if self.live() { l("blinker · идёт повтор", "blinker · replay is on").into() } else { "blinker".into() }
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        static DRAWN: Mutex<Option<(bool, Vec<ksni::Icon>)>> = Mutex::new(None);
        let live = self.live();
        let mut d = DRAWN.lock().unwrap();
        if d.as_ref().is_none_or(|(l, _)| *l != live) {
            *d = Some((live, [22, 32, 48].map(|s| argb(s, live)).to_vec()));
        }
        d.as_ref().map(|(_, v)| v.clone()).unwrap_or_default()
    }

    fn activate(&mut self, _x: i32, _y: i32, _token: Option<String>) {
        let c = match self.shared.config().tray_click {
            TrayAction::Region => Command::CaptureRegion,
            TrayAction::Screen => Command::CaptureScreen,
            TrayAction::Window => Command::CaptureWindow,
            TrayAction::Last => Command::CaptureLast,
            TrayAction::Record => Command::Record,
            // the menu is the desktop's: only its own click opens it
            TrayAction::Settings | TrayAction::Menu => Command::OpenHome(HomeTab::Capture),
            TrayAction::Nothing => return,
        };
        self.shared.push(c);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use crate::tray::{Row, TrayItem};
        let cfg = self.shared.config();
        let recording = self.shared.recording.load(Ordering::SeqCst);
        let live = self.live();
        let item = |i: TrayItem| -> ksni::MenuItem<Self> {
            let label = if i == TrayItem::Replay && live { l("сохранить повтор · идёт запись", "save the replay · recording") } else { i.label() };
            let shortcut = i.hotkey().and_then(|a| hotkey::parse(cfg.primary_binding(a))).map(keys_of).into_iter().collect();
            ksni::menu::StandardItem {
                label: label.replace('_', "__"),
                shortcut,
                activate: Box::new(move |t: &mut Self, _| t.shared.push(i.command())),
                ..Default::default()
            }
            .into()
        };
        let mut out = Vec::new();
        let mut tiles = false;
        for row in crate::tray::rows(&cfg.tray_menu, recording, cfg.replay_enabled) {
            match row {
                Row::Heading(_) => {}
                // no tiles in a system menu: plain rows, a line between the rows of tiles
                Row::Tiles(t) => {
                    if tiles {
                        out.push(ksni::MenuItem::Separator);
                    }
                    out.extend(t.into_iter().map(&item));
                    tiles = true;
                    continue;
                }
                Row::Item(i) => {
                    if tiles {
                        out.push(ksni::MenuItem::Separator);
                    }
                    out.push(item(i));
                }
                Row::Separator => out.push(ksni::MenuItem::Separator),
            }
            tiles = false;
        }
        out
    }
}

/// A combination the way the menu protocol writes it.
fn keys_of(c: hotkey::Combo) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (m, name) in [(vk::MOD_CONTROL, "Control"), (vk::MOD_ALT, "Alt"), (vk::MOD_SHIFT, "Shift"), (vk::MOD_WIN, "Super")] {
        if c.mods & m != 0 {
            out.push(name.into());
        }
    }
    let key = portal_key(&hotkey::format(hotkey::Combo { mods: 0, vk: c.vk })).unwrap_or_default();
    out.push(key);
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn portal_names() {
        assert_eq!(super::portal_key("Ctrl+Shift+S").as_deref(), Some("CTRL+SHIFT+s"));
        assert_eq!(super::portal_key("PrintScreen").as_deref(), Some("Print"));
        assert_eq!(super::portal_key("Win+Num5").as_deref(), Some("LOGO+KP_5"));
        assert_eq!(super::portal_key("F9").as_deref(), Some("F9"));
    }

    #[test]
    fn lines_for_niri() {
        let cfg = crate::config::Config { hotkey_region: vec!["\\".into()], ..Default::default() };
        let text = super::niri_binds(&cfg);
        assert!(text.lines().next().is_some_and(|l| l.starts_with("    backslash { spawn \"/") && l.ends_with("\" \"--capture\"; }")), "{text}");
        assert!(text.contains("    Ctrl+Shift+Print { spawn "), "{text}");
    }
}
