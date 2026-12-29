//! Process-wide state shared between the shell thread (tray + hotkeys) and the
//! UI thread, plus the helper that opens one eframe window on demand.
//!
//! Blinker keeps no window (and no GPU context) alive while idle: each
//! overlay/editor/home window is a separate `run_native` call that returns when
//! the window closes. That keeps the idle footprint to a few megabytes.

use crate::config::{self, Config, log};
use crate::theme;
use eframe::egui;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging::WM_APP;
#[cfg(not(windows))]
const WM_APP: u32 = 0x8000;

pub const WM_RELOAD_HOTKEYS: u32 = WM_APP + 1;
pub const WM_SUSPEND_HOTKEYS: u32 = WM_APP + 2;
/// From the settings after an update was installed: quit and start again.
pub const WM_RESTART: u32 = WM_APP + 3;
/// To the tray thread: the instant replay started or stopped (icon color).
#[cfg_attr(not(windows), allow(dead_code))]
pub const WM_TRAY_STATE: u32 = WM_APP + 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum HomeTab {
    #[default]
    Capture,
    /// The card after a capture or a recording.
    Notify,
    /// Text and QR codes read off the screen.
    Text,
    Record,
    Replay,
    /// The video editor: opening it, subtitles from speech.
    Editor,
    Storage,
    Upload,
    Hotkeys,
    /// The tray icon's clicks and its menu, laid out by dragging.
    Tray,
    /// The theme, the accent, theme.css.
    Look,
    /// Discord, ShareX, NVIDIA.
    Integrations,
    System,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    CaptureRegion,
    CaptureScreen,
    CaptureWindow,
    CaptureLast,
    /// The color picker: a frozen screen with the loupe, a click copies.
    PickColor,
    /// Select an area, read its text.
    CaptureText,
    /// Start a screen recording, or stop the running one.
    Record,
    /// Same, recorded straight into a GIF.
    RecordGif,
    /// Record the whole display under the pointer, no selecting.
    RecordScreen,
    RecordPause,
    /// Save the instant replay buffer.
    ReplaySave,
    /// Settings changed in another process (replay on/off...).
    Reconfigure,
    OpenHome(HomeTab),
    /// `blinker://update`: the settings open and install the new version.
    OpenUpdate,
    /// The history window (screenshots, recordings, uploads).
    OpenHistory,
    OpenFolder,
    Quit,
    /// Quit and start the (just updated) app again.
    Restart,
}

impl Command {
    pub fn is_capture(&self) -> bool {
        matches!(
            self,
            Command::CaptureRegion | Command::CaptureScreen | Command::CaptureWindow | Command::CaptureLast | Command::PickColor | Command::CaptureText
        )
    }
}

/// Key combinations that failed to register (taken by another program).
#[derive(Default, Clone)]
pub struct HotkeyStatus {
    pub failed: std::collections::HashSet<String>,
}

pub struct Shared {
    queue: Mutex<VecDeque<Command>>,
    cv: Condvar,
    ctx: Mutex<Option<egui::Context>>,
    /// Cached config + the file time it was read at (reloaded when another process saves).
    config: Mutex<(Config, Option<std::time::SystemTime>)>,
    pub hotkeys: Mutex<HotkeyStatus>,
    pub shell_thread: AtomicU32,
    /// Last captured region (absolute physical px) for "repeat region".
    pub last_region: Mutex<Option<crate::win::IRect>>,
    /// A recording is running (the tray menu offers stop / pause then).
    pub recording: std::sync::atomic::AtomicBool,
    /// The instant replay is buffering (the tray icon turns red).
    pub replay_live: std::sync::atomic::AtomicBool,
    /// The recording going on: when it started (unix seconds) and what it
    /// is ("1920 × 1080 · 60 fps"), for the Discord status.
    pub recording_note: Mutex<Option<(u64, String)>>,
    /// The coming restart is an automatic update's: the new copy starts in
    /// the background (no settings window stealing focus from a game).
    pub quiet_restart: std::sync::atomic::AtomicBool,
}

impl Shared {
    pub fn new(config: Config) -> Arc<Self> {
        Arc::new(Self {
            queue: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
            ctx: Mutex::new(None),
            config: Mutex::new((config, config::modified())),
            hotkeys: Mutex::new(HotkeyStatus::default()),
            shell_thread: AtomicU32::new(0),
            last_region: Mutex::new(None),
            recording: std::sync::atomic::AtomicBool::new(false),
            replay_live: std::sync::atomic::AtomicBool::new(false),
            recording_note: Mutex::new(None),
            quiet_restart: std::sync::atomic::AtomicBool::new(false),
        })
    }

    pub fn push(&self, cmd: Command) {
        let mut q = self.queue.lock().unwrap();
        // Collapse repeated presses of the same key while we're busy.
        if q.back() != Some(&cmd) {
            q.push_back(cmd);
        }
        drop(q);
        self.cv.notify_all();
        #[cfg(target_os = "macos")]
        crate::win::wake_main_loop();
        if let Some(ctx) = self.ctx.lock().unwrap().as_ref() {
            ctx.request_repaint();
        }
    }

    pub fn wait(&self) -> Command {
        // macOS: the tray icon and the global hotkeys live on the main thread,
        // so between windows the controller keeps the AppKit event queue moving.
        #[cfg(target_os = "macos")]
        loop {
            if let Some(c) = self.queue.lock().unwrap().pop_front() {
                return c;
            }
            crate::win::run_idle();
        }
        #[cfg(not(target_os = "macos"))]
        {
            let mut q = self.queue.lock().unwrap();
            loop {
                if let Some(c) = q.pop_front() {
                    return c;
                }
                q = self.cv.wait(q).unwrap();
            }
        }
    }

    pub fn peek(&self) -> Option<Command> {
        self.queue.lock().unwrap().front().cloned()
    }

    /// Removes queued commands matching `pred`, returning whether any matched.
    pub fn take_where(&self, pred: impl Fn(&Command) -> bool) -> bool {
        let mut q = self.queue.lock().unwrap();
        let before = q.len();
        q.retain(|c| !pred(c));
        before != q.len()
    }

    pub fn config(&self) -> Config {
        let mut guard = self.config.lock().unwrap();
        let disk = config::modified();
        if disk.is_some() && disk != guard.1 {
            *guard = (config::load(), disk);
        }
        guard.0.clone()
    }

    /// Read-modify-write against the file, so changes made by other Blinker
    /// processes (settings, editor) are never overwritten with a stale copy.
    pub fn update_config(&self, f: impl FnOnce(&mut Config)) {
        let mut guard = self.config.lock().unwrap();
        let mut c = config::load();
        f(&mut c);
        // `load` applied the language from disk; the new value wins
        crate::i18n::apply(&c.lang);
        crate::ui::set_panels(c.toast_style == config::ToastStyle::Panel);
        config::save(&c);
        *guard = (c, config::modified());
    }

    pub fn reload_hotkeys(&self) {
        self.post_to_shell(WM_RELOAD_HOTKEYS);
    }

    pub fn suspend_hotkeys(&self) {
        self.post_to_shell(WM_SUSPEND_HOTKEYS);
    }

    /// The replay started or stopped: the tray icon shows it.
    pub fn set_replay_live(&self, on: bool) {
        if self.replay_live.swap(on, Ordering::SeqCst) != on {
            crate::shell::tray_state_changed(self);
        }
    }

    /// In the tray process: its own shell thread. In settings/editor
    /// processes: the tray process's hidden window.
    fn post_to_shell(&self, msg: u32) {
        let tid = self.shell_thread.load(Ordering::Relaxed);
        if tid != 0 {
            crate::win::post_thread_message(tid, msg);
        } else {
            crate::win::post_to_window_class("BlinkerShell", msg);
        }
    }
}

/// Opens one native window and blocks until it closes. `scope`: which
/// window it is to the theme ("overlay", "editor"…).
pub fn run_window<A: eframe::App + 'static>(
    shared: &Arc<Shared>,
    scope: &'static str,
    viewport: egui::ViewportBuilder,
    centered: bool,
    make: impl FnOnce(&eframe::CreationContext<'_>) -> A + 'static,
) {
    run_with(shared, scope, viewport, centered, eframe::Renderer::Glow, make);
}

/// `run_window` for a window people move around in (settings, history).
/// On a Mac it's drawn with Metal: OpenGL stops at 60 Hz there and judders
/// on 120 Hz screens. Windows keeps OpenGL, which follows the screen's
/// rate anyway: a DirectX window makes the NVIDIA overlay take blinker for
/// a game ("Press Alt+Z to open NVIDIA Overlay" on every open).
pub fn run_smooth_window<A: eframe::App + 'static>(
    shared: &Arc<Shared>,
    scope: &'static str,
    viewport: egui::ViewportBuilder,
    centered: bool,
    make: impl FnOnce(&eframe::CreationContext<'_>) -> A + 'static,
) {
    #[cfg(target_os = "macos")]
    let renderer = eframe::Renderer::Wgpu;
    #[cfg(not(target_os = "macos"))]
    let renderer = eframe::Renderer::Glow;
    run_with(shared, scope, viewport, centered, renderer, make);
}

fn run_with<A: eframe::App + 'static>(
    shared: &Arc<Shared>,
    scope: &'static str,
    viewport: egui::ViewportBuilder,
    centered: bool,
    renderer: eframe::Renderer,
    make: impl FnOnce(&eframe::CreationContext<'_>) -> A + 'static,
) {
    let options = eframe::NativeOptions {
        viewport,
        renderer,
        run_and_return: true,
        centered,
        persist_window: false,
        #[cfg(target_os = "macos")]
        event_loop_builder: Some(Box::new(crate::win::configure_event_loop)),
        ..Default::default()
    };
    #[cfg(target_os = "macos")]
    let focus = crate::win::FocusGuard::take();
    let shared2 = shared.clone();
    let result = eframe::run_native(
        "Blinker",
        options,
        Box::new(move |cc| {
            theme::set_scope(scope);
            theme::apply(&cc.egui_ctx);
            *shared2.ctx.lock().unwrap() = Some(cc.egui_ctx.clone());
            Ok(Box::new(make(cc)))
        }),
    );
    *shared.ctx.lock().unwrap() = None;
    #[cfg(target_os = "macos")]
    drop(focus);
    crate::win::trim_memory();
    if let Err(e) = result {
        log::error(format!("window failed: {e}"));
    }
}
