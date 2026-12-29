//! Post-capture card: a floating preview in a corner of the screen.
//! The picture has no frame around it. What happened and the actions stand
//! apart from it: in a capsule under it that turns into the actions on hover
//! (`ToastStyle::Pill`), or on a panel along its bottom (`ToastStyle::Panel`).
//! The preview can be dragged out as a file.

use crate::config::{Config, Corner, ToastStyle};
use crate::icons::{self, Icon};
use crate::runtime::{self, Shared};
use crate::theme::{self, *};
use crate::ui;
use crate::win::{self, IRect, Monitor};
use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, Rect, Sense, Stroke, StrokeKind, TextureHandle, Vec2, pos2, vec2,
};
use image::RgbaImage;
use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// What the card shows.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Image,
    Video,
    /// A GIF recording (still converting while `saved` is false).
    Gif,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ToastResult {
    Closed,
    Edit,
}

/// Gap between the card and the screen edge.
const GAP: f32 = 16.0;
/// The capsule: its height and the gap between it and the picture.
const PILL_H: f32 = 38.0;
const PILL_GAP: f32 = 8.0;
/// The panel along the picture's bottom.
const PANEL_H: f32 = 44.0;
/// An action's button and the space between two.
const BTN: f32 = 32.0;
const BTN_GAP: f32 = 2.0;
/// Space between a mark, the text and its detail.
const SPACE: f32 = 8.0;
/// A picture is never shown smaller than this (a very wide or tall one gets
/// bars around it).
const MIN_PICTURE: Vec2 = vec2(110.0, 46.0);
/// How long a click's answer (a tick, a chip over the picture) stays.
const FLASH: f64 = 1.3;

/// Where things are in the window, in points.
struct Layout {
    window: Vec2,
    picture: Rect,
    /// The row under the picture: the capsule's or the panel.
    bar: Rect,
    /// The capsule sits at the left end of its row (the card is on the left
    /// of the screen).
    left: bool,
}

fn layout(cfg: &Config, img: &RgbaImage) -> Layout {
    let w = cfg.toast_size.width();
    let (iw, ih) = (img.width().max(1) as f32, img.height().max(1) as f32);
    let left = matches!(cfg.toast_corner, Corner::TopLeft | Corner::BottomLeft);
    match cfg.toast_style {
        ToastStyle::Pill => {
            // as large as fits in a square: no bars around a tall picture
            let k = (w / iw).min(w / ih);
            let size = (vec2(iw, ih) * k).max(MIN_PICTURE).round();
            let picture = Rect::from_min_size(pos2(if left { 0.0 } else { w - size.x }, 0.0), size);
            let bar = Rect::from_min_size(pos2(0.0, size.y + PILL_GAP), vec2(w, PILL_H));
            Layout { window: vec2(w, bar.bottom()), picture, bar, left }
        }
        ToastStyle::Panel => {
            // the whole picture is shown: a very wide or tall one gets bars
            let h = (w * ih / iw).clamp(w * 0.3, w).round();
            let picture = Rect::from_min_size(pos2(0.0, 0.0), vec2(w, h));
            let bar = Rect::from_min_size(pos2(0.0, h), vec2(w, PANEL_H));
            Layout { window: vec2(w, bar.bottom()), picture, bar, left }
        }
    }
}

/// The small sign before the text.
#[derive(Clone, Copy, PartialEq)]
enum Mark {
    None,
    /// Something went wrong.
    Dot,
    Tick,
    Star,
    /// Still being done.
    Spin,
}

/// What the card says.
struct Status {
    mark: Mark,
    text: String,
    detail: String,
    /// Done so far, 0..1.
    progress: Option<f32>,
}

/// A status laid out: its width with the detail, and without it.
struct Laid {
    mark: Mark,
    text: Arc<egui::Galley>,
    detail: Option<Arc<egui::Galley>>,
}

impl Laid {
    fn new(p: &egui::Painter, s: &Status, room: f32) -> Laid {
        let text = p.layout_no_wrap(s.text.clone(), font_medium(13.0), Color32::PLACEHOLDER);
        let detail = (!s.detail.is_empty()).then(|| p.layout_no_wrap(s.detail.clone(), mono(11.5), Color32::PLACEHOLDER));
        let mut laid = Laid { mark: s.mark, text, detail };
        if laid.width() > room {
            laid.detail = None;
        }
        laid
    }

    fn width(&self) -> f32 {
        let mark = if self.mark == Mark::None { 0.0 } else { mark_width(self.mark) + SPACE };
        mark + self.text.size().x + self.detail.as_ref().map_or(0.0, |d| SPACE + d.size().x)
    }

    fn paint(&self, p: &egui::Painter, left: f32, y: f32, now: f64, fg: Color32, dim: Color32) {
        let mut x = left;
        if self.mark != Mark::None {
            let w = mark_width(self.mark);
            paint_mark(p, self.mark, pos2(x + w / 2.0, y), now, fg);
            x += w + SPACE;
        }
        p.galley(pos2(x, y - self.text.size().y / 2.0), self.text.clone(), fg);
        x += self.text.size().x + SPACE;
        if let Some(d) = &self.detail {
            p.galley(pos2(x, y - d.size().y / 2.0 + 0.5), d.clone(), dim);
        }
    }
}

pub fn run(
    shared: &Arc<Shared>,
    image: Arc<RgbaImage>,
    title: String,
    path: Option<PathBuf>,
    saved: Option<Arc<AtomicBool>>,
    monitor: Monitor,
    kind: Kind,
    upload: Option<Arc<crate::upload::Job>>,
    badge: Option<&'static str>,
) -> ToastResult {
    let video = kind != Kind::Image;
    let cfg = shared.config();
    let monitor = cfg
        .toast_monitor
        .and_then(|[x, y, w, h]| win::monitors().into_iter().find(|m| m.rect == crate::geom::IRect::new(x, y, w, h)))
        .unwrap_or(monitor);
    let result = Rc::new(Cell::new(ToastResult::Closed));
    let result2 = result.clone();
    let lay = layout(&cfg, &image);
    // Downscale on the CPU so the GPU texture stays small.
    let tw = ((lay.picture.width() * 2.0) as u32).min(image.width()).max(1);
    let th = ((image.height() as f32 * tw as f32 / image.width() as f32).round() as u32).max(1);
    let thumb = image::imageops::thumbnail(&*image, tw, th);
    // Small PNG used as the cursor image while dragging the file out.
    let drag_thumb = image::imageops::thumbnail(&thumb, 160.min(tw), (160.min(tw) * th / tw).max(1));
    let mut drag_png = Vec::new();
    let _ = image::ImageEncoder::write_image(
        image::codecs::png::PngEncoder::new(&mut drag_png),
        drag_thumb.as_raw(),
        drag_thumb.width(),
        drag_thumb.height(),
        image::ExtendedColorType::Rgba8,
    );
    // The window is the picture and the row under it; its shape leaves out
    // what is empty, so that doesn't catch the mouse.
    let window = lay.window;
    let viewport = egui::ViewportBuilder::default()
        .with_title("blinker")
        .with_decorations(false)
        .with_transparent(true)
        .with_resizable(false)
        .with_taskbar(false)
        .with_always_on_top()
        .with_active(false)
        .with_inner_size(window);
    let shared2 = shared.clone();
    runtime::run_window(shared, "toast", viewport, false, move |cc| {
        let hwnd = win::hwnd_of(cc);
        if let Some(h) = hwnd {
            win::disable_transitions(h);
            win::no_dwm_border(h);
            win::cloak(h, true);
        }
        let tex = cc.egui_ctx.load_texture("toast-thumb", theme::color_image(&thumb), egui::TextureOptions::LINEAR);
        let mut app = ToastApp {
            thumb_size: vec2(thumb.width() as f32, thumb.height() as f32),
            image,
            drag_png,
            shared: shared2,
            cfg,
            lay,
            tex,
            title,
            path,
            saved,
            video,
            gif: kind == Kind::Gif,
            upload,
            note_shown: false,
            hwnd,
            monitor,
            t0: -1.0,
            remaining: 0.0,
            last_t: 0.0,
            closing: None,
            result: result2,
            frame_no: 0,
            size_text: String::new(),
            copied_at: None,
            badge,
            flash: None,
            shaped: Vec::new(),
        };
        app.place(app.slide_dir() * 22.0);
        app
    });
    result.get()
}

struct ToastApp {
    image: Arc<RgbaImage>,
    drag_png: Vec<u8>,
    shared: Arc<Shared>,
    cfg: Config,
    lay: Layout,
    tex: TextureHandle,
    thumb_size: Vec2,
    title: String,
    path: Option<PathBuf>,
    saved: Option<Arc<AtomicBool>>,
    /// A screen recording: `path` is the video, `image` its last frame.
    video: bool,
    gif: bool,
    upload: Option<Arc<crate::upload::Job>>,
    /// The note of a first upload to post.blinker.cool is on the card.
    note_shown: bool,
    hwnd: Option<win::HWND>,
    monitor: Monitor,
    t0: f64,
    /// Seconds left before auto-hide (paused while hovered or saving).
    remaining: f32,
    last_t: f64,
    closing: Option<f64>,
    result: Rc<Cell<ToastResult>>,
    frame_no: u32,
    size_text: String,
    copied_at: Option<f64>,
    badge: Option<&'static str>,
    /// The answer to the last click: a chip over the picture, and since when.
    flash: Option<(String, f64)>,
    /// The window's shape as it was set last.
    shaped: Vec<IRect>,
}

impl ToastApp {
    fn target(&self, scale: f32) -> IRect {
        let w = (self.lay.window.x * scale).round() as i32;
        let h = (self.lay.window.y * scale).round() as i32 + win::TOP_ROW;
        let gap = (GAP * scale).round() as i32;
        let work = self.monitor.work;
        let (left, top) = match self.cfg.toast_corner {
            Corner::TopLeft => (true, true),
            Corner::TopRight => (false, true),
            Corner::BottomLeft => (true, false),
            Corner::BottomRight => (false, false),
        };
        let x = if left { work.x + gap } else { work.right() - w - gap };
        let y = if top { work.y + gap } else { work.bottom() - h - gap };
        IRect::new(x, y, w, h)
    }

    /// Corner of the work area, shifted by `offset` points (the slide animation
    /// moves the window itself).
    fn place(&mut self, offset: Vec2) {
        if let Some(h) = self.hwnd {
            let scale = win::window_scale(h);
            let t = self.target(scale);
            let t = t.offset((offset.x * scale).round() as i32, (offset.y * scale).round() as i32);
            if win::window_rect(h) != t {
                win::set_window_rect(h, t, true);
            }
        }
    }

    fn close(&mut self, ctx: &egui::Context, result: ToastResult) {
        if self.closing.is_none() {
            self.closing = Some(ctx.input(|i| i.time));
            self.result.set(result);
            ctx.request_repaint();
        }
    }

    fn close_now(&mut self, ctx: &egui::Context, result: ToastResult) {
        self.result.set(result);
        self.closing = Some(f64::NEG_INFINITY);
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn is_saving(&self) -> bool {
        self.saved.as_ref().is_some_and(|f| !f.load(Ordering::Acquire))
    }

    fn is_uploading(&self) -> bool {
        self.upload.as_ref().is_some_and(|j| j.result().is_none())
    }

    /// A file on disk for drag-and-drop: the saved capture, or a temp copy.
    fn file_for_drag(&self) -> Option<PathBuf> {
        if let Some(flag) = &self.saved {
            let start = std::time::Instant::now();
            while !flag.load(Ordering::Acquire) && start.elapsed() < std::time::Duration::from_secs(3) {
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
        }
        if let Some(p) = &self.path
            && p.exists()
        {
            return Some(p.clone());
        }
        let dir = crate::config::cache_dir().join("drag");
        let _ = std::fs::create_dir_all(&dir);
        let name = chrono::Local::now().format("blinker %Y-%m-%d %H-%M-%S.png").to_string();
        let path = dir.join(name);
        crate::output::write(&self.image, &path, crate::config::ImageFormat::Png, 90).ok()?;
        Some(path)
    }

    /// Only `parts` of the window are there: the rest shows and clicks through.
    fn shape(&mut self, parts: &[Rect]) {
        let Some(h) = self.hwnd else { return };
        let s = win::window_scale(h);
        let px: Vec<IRect> = parts
            .iter()
            .map(|r| {
                let (l, t) = ((r.left() * s).floor() as i32, (r.top() * s).floor() as i32);
                IRect::from_ltrb(l, t, (r.right() * s).ceil() as i32, (r.bottom() * s).ceil() as i32)
            })
            .collect();
        if px != self.shaped {
            win::set_shape(h, &px);
            self.shaped = px;
        }
    }

    /// What to say now, in a couple of words.
    fn status(&self, now: f64) -> Status {
        let say = |mark, text: &str, detail: String, progress| Status { mark, text: text.to_string(), detail, progress };
        if let Some(job) = &self.upload {
            return match job.result() {
                None => {
                    let f = job.fraction().clamp(0.0, 1.0);
                    say(Mark::None, crate::i18n::t("загрузка"), format!("{:.0}%", f * 100.0), Some(f))
                }
                Some(Ok(_)) => say(Mark::Tick, crate::i18n::t("ссылка в буфере"), String::new(), None),
                Some(Err(_)) => say(Mark::Dot, crate::i18n::t("не загрузилось"), String::new(), None),
            };
        }
        if self.copied_at.is_some_and(|t| now - t < 1.5) {
            return say(Mark::Tick, crate::i18n::t("скопировано"), String::new(), None);
        }
        if let Some(text) = self.badge {
            return say(Mark::Star, text, String::new(), None);
        }
        // "video · 0:17", "copied · 1280 × 720": of a picture the size of its
        // file says more here than its own
        let (text, detail) = self.title.split_once(" · ").unwrap_or((&self.title, ""));
        let detail = if self.video { detail.to_string() } else if self.cfg.toast_caption { self.size_text.clone() } else { String::new() };
        say(if self.gif && self.is_saving() { Mark::Spin } else { Mark::None }, text, detail, None)
    }

    fn actions(&self) -> Vec<(Icon, &'static str)> {
        let mut actions = if self.gif {
            vec![(Icon::Copy, crate::i18n::t("копировать файл"))]
        } else if self.video {
            vec![(Icon::Edit, crate::i18n::t("обрезать и править")), (Icon::Copy, crate::i18n::t("копировать файл"))]
        } else {
            vec![(Icon::Edit, crate::i18n::t("править")), (Icon::Copy, crate::i18n::t("копировать"))]
        };
        if self.path.is_some() {
            actions.push((Icon::Folder, crate::i18n::t("показать в папке")));
        }
        if !self.video {
            actions.push((Icon::Pin, crate::i18n::t("закрепить поверх окон")));
        }
        // (a failed upload can be tried again)
        if crate::upload::configured(&self.cfg) && self.upload.as_ref().is_none_or(|j| matches!(j.result(), Some(Err(_)))) {
            actions.push((Icon::Upload, crate::i18n::t("загрузить и скопировать ссылку")));
        }
        actions
    }

    fn act(&mut self, ctx: &egui::Context, icon: Icon, now: f64) {
        match icon {
            Icon::Edit => self.close(ctx, ToastResult::Edit),
            Icon::Close => self.close(ctx, ToastResult::Closed),
            Icon::Copy => {
                let ok = match (&self.path, self.video) {
                    (Some(p), true) => crate::output::copy_file(p),
                    _ => crate::output::copy_image(&self.image),
                };
                if ok {
                    self.copied_at = Some(now);
                }
                let msg = if ok { crate::i18n::t("скопировано") } else { crate::i18n::l("не скопировалось", "couldn't copy") };
                self.flash = Some((msg.to_string(), now));
            }
            Icon::Folder => {
                if let Some(p) = self.path.clone() {
                    win::reveal_in_explorer(&p);
                    self.close(ctx, ToastResult::Closed);
                }
            }
            Icon::Upload => {
                if let Some(p) = self.file_for_drag() {
                    self.upload = Some(crate::upload::start(&self.cfg, p, None));
                    self.remaining = self.remaining.max(3.0);
                    self.flash = Some((crate::i18n::l("загружаю…", "uploading…").to_string(), now));
                }
            }
            Icon::Pin => {
                let (cx, cy) = win::cursor_pos();
                crate::pin::spawn(&self.image, IRect::new(cx - 60, cy - 60, 0, 0));
                self.close(ctx, ToastResult::Closed);
            }
            _ => {}
        }
    }

    /// The answer to a click: a chip over the picture saying what happened.
    fn paint_feedback(&mut self, painter: &egui::Painter, img: Rect, now: f64, alpha: f32) {
        let Some((text, at)) = &self.flash else { return };
        let t = (now - at) as f32;
        if t as f64 >= FLASH {
            self.flash = None;
            return;
        }
        let a = alpha * (t / 0.12).min(1.0) * ((FLASH as f32 - t) / 0.25).min(1.0);
        let rise = (1.0 - ui::ease_out_cubic((t / 0.25).min(1.0))) * 6.0;
        paint_chip(painter, img.translate(vec2(0.0, rise)), text, a);
    }

    /// Direction the card slides in from (towards its screen edge).
    fn slide_dir(&self) -> Vec2 {
        match self.cfg.toast_corner {
            Corner::TopLeft | Corner::BottomLeft => vec2(-1.0, 0.0),
            Corner::TopRight | Corner::BottomRight => vec2(1.0, 0.0),
        }
    }
}

fn buttons_width(n: usize) -> f32 {
    n as f32 * BTN + n.saturating_sub(1) as f32 * BTN_GAP
}

/// An action: lit on hover, pressed in while held, a tick in place of the
/// icon while `done`. `tip` is only its id here: what it does shows over the
/// picture, a tooltip would be cut off at the edge of so small a window.
fn action_button(ui: &mut egui::Ui, rect: Rect, icon: Icon, tip: &str, alpha: f32, radius: u8, done: bool) -> egui::Response {
    let resp = ui.interact(rect, ui.scope_id().with(tip), Sense::click());
    let (h, down) = (resp.hovered(), resp.is_pointer_button_down_on());
    let p = ui.painter();
    let r = if down { rect.shrink(1.5) } else { rect };
    let fill = if down {
        ACCENT().gamma_multiply(0.75)
    } else if h || done {
        ACCENT()
    } else {
        Color32::TRANSPARENT
    };
    p.rect_filled(r, radius, fill.gamma_multiply(alpha));
    let fg = if h || down || done { ON_ACCENT() } else { TEXT() };
    if done {
        paint_tick(p, r.center(), 5.5, fg.gamma_multiply(alpha));
    } else {
        icons::paint(p, r, icon, if down { 13.5 } else { 15.0 }, fg.gamma_multiply(alpha));
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Words on a dark chip at the bottom of the picture, wrapped to its width.
fn paint_chip(p: &egui::Painter, img: Rect, text: &str, a: f32) {
    let g = p.layout(text.to_string(), font_medium(12.0), Color32::PLACEHOLDER, (img.width() - 36.0).max(60.0));
    let size = g.size() + vec2(20.0, 10.0);
    let chip = Rect::from_center_size(pos2(img.center().x, img.bottom() - 8.0 - size.y / 2.0), size);
    p.rect_filled(chip, 8, Color32::from_rgba_unmultiplied(18, 18, 17, (235.0 * a) as u8));
    p.galley(chip.min + vec2(10.0, 5.0), g, TEXT().gamma_multiply(a));
}

fn mark_width(m: Mark) -> f32 {
    match m {
        Mark::None => 0.0,
        Mark::Dot => 8.0,
        _ => 12.0,
    }
}

fn paint_mark(p: &egui::Painter, m: Mark, c: egui::Pos2, now: f64, fg: Color32) {
    match m {
        Mark::None => {}
        Mark::Dot => {
            p.circle_filled(c, 4.0, DANGER().gamma_multiply(fg.a() as f32 / 255.0));
        }
        Mark::Tick => paint_tick(p, c, 5.0, fg),
        Mark::Star => {
            // the logo's four-point star: concave, so two diamonds make it
            let (s, w) = (6.5, 1.6);
            for d in [vec2(0.0, s), vec2(s, 0.0)] {
                let side = vec2(d.y, d.x) / s * w;
                p.add(egui::Shape::convex_polygon(vec![c - d, c + side, c + d, c - side], fg, Stroke::NONE));
            }
            p.circle_filled(c, w * 1.25, fg);
        }
        Mark::Spin => {
            p.circle_stroke(c, 5.0, Stroke::new(1.8, fg.gamma_multiply(0.25)));
            let from = now as f32 * 5.0;
            let arc = (0..=10).map(|i| c + 5.0 * Vec2::angled(from + i as f32 * 0.16)).collect();
            p.add(egui::Shape::line(arc, Stroke::new(1.8, fg)));
        }
    }
}

/// A check mark `s` points to each side of `c`.
fn paint_tick(p: &egui::Painter, c: egui::Pos2, s: f32, col: Color32) {
    let pts = vec![c + vec2(-0.9, 0.1) * s, c + vec2(-0.27, 0.72) * s, c + vec2(1.0, -0.64) * s];
    p.add(egui::Shape::line(pts, Stroke::new(s * 0.35, col)));
}

impl eframe::App for ToastApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0; 4]
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let now = ctx.input(|i| i.time);
        self.frame_no += 1;
        if let Some(h) = self.hwnd {
            // Revealed once real frames exist (no blank window flash).
            if self.frame_no == 3 {
                win::cloak(h, false);
            } else if self.frame_no < 3 {
                ctx.request_repaint();
            }
        }
        if self.t0 < 0.0 {
            self.t0 = now;
            self.last_t = now;
            self.remaining = self.cfg.toast_seconds.max(1.0);
        }
        // Any new command (another capture, open window...) dismisses the card.
        if self.shared.peek().is_some() {
            self.close_now(&ctx, ToastResult::Closed);
            return;
        }
        let fade_out = self.closing.map(|c| ((now - c) / 0.18).clamp(0.0, 1.0) as f32).unwrap_or(0.0);
        if fade_out >= 1.0 {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }

        let saving = self.is_saving();
        if !saving && self.size_text.is_empty() {
            if let Some(p) = &self.path
                && let Ok(meta) = std::fs::metadata(p)
            {
                let kb = meta.len() as f64 / 1024.0;
                self.size_text = if kb < 1000.0 {
                    lf!("{kb:.0} кб", "{kb:.0} kb")
                } else {
                    lf!("{:.1} мб", "{:.1} mb", kb / 1024.0).replace('.', ",")
                };
            }
        }

        // geometry with slide-in / slide-out
        let appear = ui::ease_out_cubic(((now - self.t0) / 0.3) as f32);
        let alpha = appear * (1.0 - fade_out);
        let shift = self.slide_dir() * ((1.0 - appear) * 22.0 + fade_out * 12.0);
        self.place(shift);
        let origin = ctx.content_rect().min.to_vec2();
        let img_rect = self.lay.picture.translate(origin);
        let row = self.lay.bar.translate(origin);
        let pill = self.cfg.toast_style == ToastStyle::Pill;

        let painter = ui.painter().clone();
        let look = theme::look("", 0);
        let status = self.status(now);
        let actions = self.actions();
        let buttons = buttons_width(actions.len());
        // the panel shows both the text and the buttons if they fit
        let (pad, both) = if pill {
            (15.0, false)
        } else {
            let room = row.width() - 13.0 - 6.0 - SPACE - buttons;
            (13.0, Laid::new(&painter, &status, room).width() <= room)
        };
        let room = if both { row.width() - 13.0 - 6.0 - SPACE - buttons } else { row.width() - 2.0 * pad };
        let words = Laid::new(&painter, &status, room);
        let (said, offered) = (words.width() + 2.0 * pad, buttons + 10.0);
        // what the pointer keeps open: the capsule at its widest and the gap over it
        let base = if pill {
            let w = said.max(offered).min(row.width());
            let x = if self.lay.left { row.left() } else { row.right() - w };
            Rect::from_min_max(pos2(x, img_rect.bottom()), pos2(x + w, row.bottom()))
        } else {
            row
        };
        self.shape(&[img_rect.translate(-origin), base.translate(-origin)]);

        let hovered = ctx.input(|i| i.pointer.hover_pos()).is_some_and(|p| img_rect.contains(p) || base.contains(p));
        let dt = (now - self.last_t).clamp(0.0, 0.1) as f32;
        self.last_t = now;
        if !hovered && !saving && !self.is_uploading() && self.closing.is_none() {
            self.remaining -= dt;
        }
        if self.remaining <= 0.0 {
            self.close(&ctx, ToastResult::Closed);
        }
        let hover_t = ctx.animate_bool_with_time(egui::Id::unique("toast-hover"), hovered, 0.14);

        // the picture (drag = file, click = edit)
        let img_resp = ui.interact(img_rect, ui.scope_id().with("img"), Sense::click_and_drag());
        let radius = look.radius.map_or(if pill { 14 } else { 10 }, |r| r.round() as u8);
        let img_radius = if pill { CornerRadius::same(radius) } else { CornerRadius { nw: radius, ne: radius, sw: 0, se: 0 } };
        // the whole capture, fitted in (not a cropped part of it)
        let k = (img_rect.width() / self.thumb_size.x).min(img_rect.height() / self.thumb_size.y);
        let fit = Rect::from_center_size(img_rect.center(), self.thumb_size * k);
        let bars = fit.width() < img_rect.width() - 1.5 || fit.height() < img_rect.height() - 1.5;
        let (fit, fit_radius) = if bars { (fit, CornerRadius::ZERO) } else { (img_rect, img_radius) };
        if bars {
            painter.rect_filled(img_rect, img_radius, Color32::from_rgba_unmultiplied(12, 12, 11, (255.0 * alpha) as u8));
        }
        let full = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        painter.add(egui::epaint::RectShape::filled(fit, fit_radius, Color32::WHITE.gamma_multiply(alpha)).with_texture(self.tex.id(), full));
        // a hairline, so a white picture doesn't melt into a white window
        painter.rect_stroke(img_rect, img_radius, Stroke::new(1.0, Color32::from_black_alpha((52.0 * alpha) as u8)), StrokeKind::Inside);
        if self.video {
            ui::play_badge(&painter, img_rect.center(), 21.0f32.min(img_rect.height() * 0.3), alpha);
        }
        if img_resp.drag_started() {
            if let Some(path) = self.file_for_drag() {
                let png = self.drag_png.clone();
                if !crate::output::drag_out(frame, path, png) {
                    return;
                }
            }
            self.close_now(&ctx, ToastResult::Closed);
            return;
        }

        // the plate under the words and the buttons
        let accent = pill && status.mark == Mark::Star;
        let panel = look.bg_or(PANEL());
        let t = ui::ease_out_cubic(hover_t);
        let plate = if pill {
            let w = egui::lerp(said..=offered, t).min(row.width());
            let x = if self.lay.left { row.left() } else { row.right() - w };
            Rect::from_min_size(pos2(x, row.top()), vec2(w, row.height()))
        } else {
            row
        };
        let plate_radius = if pill { CornerRadius::same((PILL_H / 2.0) as u8) } else { CornerRadius { nw: 0, ne: 0, sw: radius, se: radius } };
        let fill = if accent { theme::lerp_color(ACCENT(), panel, t) } else { panel };
        painter.rect_filled(plate, plate_radius, fill.gamma_multiply(alpha));
        if let Some(f) = status.progress {
            ui::paint_progress(&painter, plate, plate_radius, !pill, panel, f, alpha);
        }
        let edge = look.border_or(Stroke::NONE);
        if edge.width > 0.0 {
            painter.rect_stroke(plate, plate_radius, Stroke::new(edge.width, edge.color.gamma_multiply(alpha)), StrokeKind::Inside);
        }

        // the words give way to the buttons, or stand next to them
        let words_a = if both { alpha } else { alpha * (1.0 - t) };
        if words_a > 0.01 {
            let (fg, dim) = if accent { (ON_ACCENT(), ON_ACCENT()) } else { (TEXT(), DIM()) };
            words.paint(&painter.with_clip_rect(plate), plate.left() + pad, plate.center().y, now, fg.gamma_multiply(words_a), dim.gamma_multiply(words_a));
        }
        let mut clicked = None;
        let mut tip = None;
        let buttons_a = if both { alpha } else { alpha * t };
        if buttons_a > 0.01 {
            let mut x = if pill { plate.center().x - buttons / 2.0 } else { plate.right() - 6.0 - buttons };
            for (icon, what) in actions {
                let r = Rect::from_min_size(pos2(x, plate.center().y - BTN / 2.0), Vec2::splat(BTN));
                let done = icon == Icon::Copy && self.copied_at.is_some_and(|t| now - t < FLASH);
                let resp = action_button(ui, r, icon, what, buttons_a, if pill { 16 } else { 8 }, done);
                if resp.hovered() {
                    tip = Some(what.to_string());
                }
                if resp.clicked() {
                    clicked = Some(icon);
                }
                x += BTN + BTN_GAP;
            }
        }
        // closing it: on the picture, out of the way until it's needed
        let mut over_close = false;
        if hover_t > 0.01 {
            let r = Rect::from_min_size(img_rect.right_top() + vec2(-34.0, 8.0), Vec2::splat(26.0));
            painter.rect_filled(r, 8, Color32::from_rgba_unmultiplied(18, 18, 17, (215.0 * hover_t * alpha) as u8));
            let resp = action_button(ui, r, Icon::Close, crate::i18n::t("закрыть"), hover_t * alpha, 8, false);
            over_close = resp.hovered();
            if resp.clicked() {
                clicked = Some(Icon::Close);
            }
        }

        // the picture opens the editor on a click: a hand, as on any link
        // (not the four-way "move" arrows)
        let img_resp = if over_close { img_resp } else { img_resp.on_hover_cursor(CursorIcon::PointingHand) };
        if img_resp.is_pointer_button_down_on() && !over_close {
            painter.rect_filled(img_rect, img_radius, Color32::from_black_alpha((50.0 * alpha) as u8));
        }
        if let Some(icon) = clicked {
            self.act(&ctx, icon, now);
        } else if img_resp.clicked() && !over_close {
            self.close(&ctx, ToastResult::Edit);
        }
        // a right click anywhere on the card dismisses it
        if ctx.input(|i| i.pointer.secondary_clicked()) && hovered {
            self.close(&ctx, ToastResult::Closed);
        }

        // over the picture: the answer to a click, what the button under the
        // pointer does, why an upload failed, or (the first upload to
        // post.blinker.cool) what the server keeps
        if self.flash.is_some() {
            self.paint_feedback(&painter, img_rect, now, alpha);
        } else if let Some(tip) = tip {
            paint_chip(&painter, img_rect, &tip, alpha);
        } else if let Some(job) = &self.upload {
            match job.result() {
                Some(Err(e)) if hovered => paint_chip(&painter, img_rect, &e.to_string(), alpha),
                Some(Ok(_)) => {
                    if let Some(note) = &job.note {
                        paint_chip(&painter, img_rect, note, alpha);
                        if !self.note_shown {
                            self.note_shown = true;
                            self.remaining = self.remaining.max(7.0);
                        }
                    }
                }
                _ => {}
            }
        }

        ctx.request_repaint_after(std::time::Duration::from_millis(16));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ToastSize;

    /// Whatever the picture's shape, the picture and its row stay inside the
    /// window, don't overlap, and the buttons fit.
    #[test]
    fn card_fits_any_picture() {
        for style in [ToastStyle::Pill, ToastStyle::Panel] {
            for size in [ToastSize::Small, ToastSize::Medium, ToastSize::Large] {
                for corner in [Corner::TopLeft, Corner::BottomRight] {
                    for (w, h) in [(1920, 1080), (1, 1), (4000, 8), (8, 4000), (300, 300)] {
                        let cfg = Config { toast_style: style, toast_size: size, toast_corner: corner, ..Config::default() };
                        let l = layout(&cfg, &RgbaImage::new(w, h));
                        let window = Rect::from_min_size(pos2(0.0, 0.0), l.window);
                        assert!(window.contains_rect(l.picture) && window.contains_rect(l.bar), "{style:?} {size:?} {w}x{h}");
                        assert!(l.picture.bottom() <= l.bar.top());
                        assert!(buttons_width(5) + 12.0 <= l.bar.width());
                        assert!(l.window.y <= l.window.x + PILL_GAP + PANEL_H);
                    }
                }
            }
        }
    }
}
