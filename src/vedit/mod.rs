//! Video editor for recordings: preview, trimming on a filmstrip timeline,
//! per-track mute / volume (desktop sound and microphone are separate),
//! markers with notes (they go along with an upload), cuts (pieces taken out
//! of the middle), a vertical 9:16 frame and styled subtitles for Shorts, and
//! saving as MP4, GIF or, with the video track off, the sound alone
//! (MP3 / M4A / WAV).

mod engine;
pub mod shorts;
pub mod speech;
mod studio;
pub mod export;

use crate::chrome;
use crate::config;
use crate::icons::{self, Icon};
use crate::media::{self, MediaInfo};
use crate::record::encoder::HNS;
use crate::runtime::{self, Shared};
use crate::theme::{self, *};
use crate::ui::{self, Notice};
use crate::win;
use eframe::egui::{self, Align2, Color32, CursorIcon, Key, Rect, Sense, Stroke, StrokeKind, TextureHandle, Vec2, pos2, vec2};
use engine::{Engine, Gain, Thumbs};
use export::{AudioFormat, Job, Kind as ExportKind};
use shorts::{Aspect, Caption, CaptionStyle, Music, Sticker, Title, Transform};
use studio::{Lane, Sel, Tab};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;

const THUMBS: usize = 18;
const WAVE_BUCKETS: usize = 1600;
const LABEL_W: f32 = 248.0;
const STRIP_H: f32 = 54.0;
const TRACK_H: f32 = 46.0;
/// The lane of markers above the filmstrip.
const MARK_H: f32 = 20.0;
/// The lane of subtitles under it.
const CAP_H: f32 = 24.0;
/// A new subtitle's length.
const CAP_LEN: i64 = 2 * HNS;
/// Trim grips: their width, and how far outside the range they still grab.
const GRIP_W: f32 = 12.0;
const GRIP_REACH: f32 = 14.0;

thread_local! {
    /// The window's width, for the glass title bar (macOS 26).
    static GLASS_W: std::cell::Cell<f32> = const { std::cell::Cell::new(0.0) };
}

pub fn run(path: PathBuf) {
    let info = match media::probe(&path) {
        Ok(i) if i.video_stream.is_some() && i.duration > 0 => i,
        _ => {
            win::message_box("blinker", crate::i18n::t("не удалось открыть видео."));
            return;
        }
    };
    let shared = Shared::new(config::load());
    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let viewport = egui::ViewportBuilder::default()
        .with_title(format!("{name} — blinker"))
        .with_icon(theme::icon_data(64))
        .with_inner_size(window_size())
        .with_transparent(theme::glass());
    GLASS_W.with(|w| w.set(window_size()[0]));
    let viewport = chrome::style(viewport);
    let shared2 = shared.clone();
    runtime::run_window(&shared, "video", viewport, true, move |cc| {
        let hwnd = win::hwnd_of(cc);
        if let Some(h) = hwnd {
            win::style_borderless(h);
            chrome::place_window_buttons(h, chrome::TITLE_H + 4.0);
            chrome::glass_bar(h, GLASS_W.with(|w| w.get()), chrome::TITLE_H + 4.0);
            win::cloak(h, true);
            win::force_foreground(h);
        }
        VideoApp::new(&cc.egui_ctx, shared2, path, info, hwnd)
    });
}

/// 1320 × 860, or less on a small screen (the window can't be resized).
fn window_size() -> [f32; 2] {
    let (x, y) = win::cursor_pos();
    let mon = win::monitor_at(&win::monitors(), x, y);
    let (work, scale) = mon.map(|m| (m.work, m.scale)).unwrap_or((win::IRect::new(0, 0, 1920, 1040), 1.0));
    let avail = (work.w as f32 / scale * 0.94, work.h as f32 / scale * 0.92);
    [1320f32.min(avail.0).max(900.0), 860f32.min(avail.1).max(600.0)]
}

struct Track {
    stream: u32,
    label: &'static str,
    icon: Icon,
    muted_icon: Icon,
    gain: Gain,
    wave: Arc<Mutex<Option<Vec<f32>>>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Drag {
    None,
    Playhead,
    In,
    Out,
    /// The kept range as a whole; `grab`: how far from its start it was taken.
    Move { grab: i64 },
}

/// The edit as it was, for undo: the trim, the cuts and the texts.
#[derive(Clone)]
struct Snap {
    trim: (i64, i64),
    splits: Vec<i64>,
    dropped: Vec<(i64, i64)>,
    captions: Vec<Caption>,
    titles: Vec<Title>,
    stickers: Vec<Sticker>,
    speeds: Vec<(i64, i64, f32)>,
    music: Option<Music>,
}

/// What a press on a subtitle grabbed.
#[derive(Clone, Copy, PartialEq)]
enum CapDrag {
    Move,
    Start,
    End,
}

struct Done {
    path: PathBuf,
    text: String,
    /// The markers inside the saved clip, retimed to it (for an upload).
    markers: Vec<crate::upload::Marker>,
}

/// A point on the timeline with a note.
#[derive(Clone)]
struct Marker {
    /// Source time.
    t: i64,
    text: String,
}

struct VideoApp {
    shared: Arc<Shared>,
    hwnd: Option<win::HWND>,
    frame_no: u32,
    path: PathBuf,
    info: MediaInfo,
    file_size: u64,
    engine: Engine,
    tex: Option<TextureHandle>,
    tex_seq: u64,
    thumbs: Thumbs,
    thumb_tex: Vec<Option<TextureHandle>>,
    thumb_ver: u64,
    tracks: Vec<Track>,
    playing: bool,
    play_t0: Instant,
    play_from: i64,
    pos: i64,
    trim: (i64, i64),
    drag: Drag,
    /// The drag under way has its undo step already.
    drag_saved: bool,
    /// It was playing when the timeline was pressed: it goes on from there.
    resume: bool,
    /// The time being typed in place of the playhead's.
    time_edit: Option<String>,
    /// Its field takes the keyboard on its next frame.
    time_focus: bool,
    mix_down: bool,
    gif_width: u32,
    gif_fps: u32,
    job: Option<Job>,
    done: Option<Done>,
    notice: Option<Notice>,
    preview_rect: Rect,
    upload: Option<Arc<crate::upload::Job>>,
    /// The video track is kept; off = the sound alone is saved.
    video_on: bool,
    audio_format: AudioFormat,
    markers: Vec<Marker>,
    /// The marker whose note is being edited.
    marker_edit: Option<usize>,
    /// A marker being dragged along the timeline.
    marker_drag: Option<usize>,
    /// The note field takes the keyboard on its next frame.
    marker_focus: bool,
    /// "Upload" on an edited clip: it is saved first, then the saved file goes up.
    upload_after_save: bool,
    /// The saved frame: as recorded or 9:16; where the 9:16 slice sits.
    aspect: Aspect,
    crop_x: f32,
    captions: Vec<Caption>,
    /// Texts over the video (the "text" lane).
    titles: Vec<Title>,
    /// The block picked on a lane (the inspector edits it).
    sel: Sel,
    /// The inspector's page.
    tab: Tab,
    /// The picked text's field takes the keyboard on its next frame.
    text_focus: bool,
    /// A block being dragged: its lane, which, what part, and the grab
    /// point's offset from its start.
    block_drag: Option<(Lane, usize, CapDrag, i64)>,
    /// The picture zoomed in / pushed in.
    transform: Transform,
    /// The visible part of the timeline (source time).
    view: (i64, i64),
    /// "From speech" in the tool strip: the inspector scrolls to it.
    speech_hint: bool,
    /// Imported pictures over the video (the "pictures" lane).
    stickers: Vec<Sticker>,
    /// Pieces played faster or slower: (from, to, speed), source time.
    speeds: Vec<(i64, i64, f32)>,
    /// Imported music under the clip.
    music: Option<Music>,
    /// The speed of the piece playing.
    play_rate: f32,
    /// The pictures' textures on the preview, by file.
    sticker_tex: std::collections::HashMap<PathBuf, TextureHandle>,
    /// Speech being turned into subtitles (the model downloading first).
    speech: Option<Arc<speech::Job>>,
    /// How subtitles look (kept in the settings).
    style: CaptionStyle,
    /// The subtitle on the preview is being dragged up or down.
    cap_drag: bool,
    /// Cut points, sorted; pieces between them (and the trim) can be taken out.
    splits: Vec<i64>,
    /// Pieces taken out (source time).
    dropped: Vec<(i64, i64)>,
    undo: Vec<Snap>,
    redo: Vec<Snap>,
    /// Playing: where the piece being played ends.
    play_to: i64,
}

impl VideoApp {
    fn new(ctx: &egui::Context, shared: Arc<Shared>, path: PathBuf, info: MediaInfo, hwnd: Option<win::HWND>) -> Self {
        let streams = info.audio_streams.clone();
        let engine = Engine::new(ctx, &path, (1280, 720), streams.clone());
        engine.show(0);
        let two = streams.len() >= 2;
        let tracks = streams
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let (label, icon, muted_icon) = match (two, i) {
                    (true, 0) => (crate::i18n::t("звук системы"), Icon::Sound, Icon::Mute),
                    (true, 1) => (crate::i18n::t("микрофон"), Icon::Mic, Icon::MicOff),
                    (true, _) => (crate::i18n::t("дорожка"), Icon::Sound, Icon::Mute),
                    (false, _) => (crate::i18n::t("звук"), Icon::Sound, Icon::Mute),
                };
                Track {
                    stream: *s,
                    label,
                    icon,
                    muted_icon,
                    gain: Gain { muted: false, volume: 1.0 },
                    wave: engine::waveform(ctx, &path, *s, info.duration, WAVE_BUCKETS),
                }
            })
            .collect();
        let thumbs = engine::thumbnails(ctx, &path, info.duration, THUMBS, (192, 108));
        let file_size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let gif_width = if info.width > 800 { 800 } else { info.width };
        let shared_style = shared.config().caption_style;
        Self {
            shared,
            hwnd,
            frame_no: 0,
            trim: (0, info.duration),
            path,
            file_size,
            engine,
            tex: None,
            tex_seq: 0,
            thumbs,
            thumb_tex: vec![None; THUMBS],
            thumb_ver: 0,
            tracks,
            playing: false,
            play_t0: Instant::now(),
            play_from: 0,
            pos: 0,
            drag: Drag::None,
            drag_saved: false,
            resume: false,
            time_edit: None,
            time_focus: false,
            mix_down: true,
            gif_width,
            gif_fps: 15,
            job: None,
            done: None,
            notice: None,
            preview_rect: Rect::NOTHING,
            upload: None,
            video_on: true,
            audio_format: AudioFormat::Mp3,
            markers: Vec::new(),
            marker_edit: None,
            marker_drag: None,
            marker_focus: false,
            upload_after_save: false,
            aspect: Aspect::Original,
            crop_x: 0.5,
            captions: Vec::new(),
            titles: Vec::new(),
            sel: Sel::None,
            tab: Tab::Video,
            text_focus: false,
            block_drag: None,
            transform: Transform::default(),
            view: (0, info.duration.max(1)),
            speech_hint: false,
            stickers: Vec::new(),
            speeds: Vec::new(),
            music: None,
            play_rate: 1.0,
            sticker_tex: Default::default(),
            speech: None,
            style: shared_style,
            cap_drag: false,
            splits: Vec::new(),
            dropped: Vec::new(),
            undo: Vec::new(),
            redo: Vec::new(),
            play_to: 0,
            info,
        }
    }

    fn dur(&self) -> i64 {
        self.info.duration.max(1)
    }

    fn trimmed(&self) -> bool {
        self.trim.0 > HNS / 50 || self.trim.1 < self.dur() - HNS / 50
    }

    // ------------------------------------------------------------ playback

    fn play(&mut self) {
        let near = HNS / 20;
        if self.pos >= self.dur() - near || (self.pos - self.trim.1).abs() <= near {
            self.pos = self.trim.0;
        }
        // outside the kept range: the source as it is, up to the range or
        // to the end, to see what is there
        let outside = if self.pos < self.trim.0 {
            Some((self.pos, self.trim.0, 1.0))
        } else if self.pos > self.trim.1 {
            Some((self.pos, self.dur(), 1.0))
        } else {
            None
        };
        // from the piece the playhead is in, or the next one kept (a piece
        // of one speed: they change at their bounds)
        let Some((a, b, rate)) = outside.or_else(|| self.kept_speed().into_iter().find(|(_, b, _)| self.pos < *b - HNS / 50)) else {
            self.pos = self.kept().first().map_or(self.trim.0, |r| r.0);
            return;
        };
        self.pos = self.pos.max(a);
        self.play_to = b;
        self.play_rate = rate;
        self.sync_gains();
        // the music from where the saved clip has it at this moment
        let music = self.music.as_ref().filter(|_| outside.is_none()).map(|m| (m.path.clone(), m.from + self.out_time(self.pos) - self.out_time(m.start), m.gain));
        self.engine.play(self.pos, b, rate, music);
        self.playing = true;
        self.play_t0 = Instant::now() + std::time::Duration::from_millis(60);
        self.play_from = self.pos;
    }

    fn pause(&mut self) {
        if self.playing {
            self.playing = false;
            self.engine.pause();
            self.engine.show(self.pos);
        }
    }

    fn seek(&mut self, t: i64) {
        if self.playing {
            self.playing = false;
            self.engine.pause();
        }
        self.pos = t.clamp(0, self.dur());
        self.engine.show(self.pos);
    }

    /// To `t`, still playing if it was, with the timeline scrolled there.
    fn jump(&mut self, t: i64) {
        let playing = self.playing;
        self.seek(t);
        self.follow();
        if playing {
            self.play();
        }
    }

    fn sync_gains(&self) {
        let mut g = self.engine.gains.lock().unwrap();
        for (i, t) in self.tracks.iter().enumerate() {
            if let Some(slot) = g.get_mut(i) {
                *slot = t.gain;
            }
        }
    }

    fn tick(&mut self, ctx: &egui::Context) {
        if self.playing {
            let el = Instant::now().saturating_duration_since(self.play_t0);
            self.pos = (self.play_from + ((el.as_nanos() / 100) as f64 * self.play_rate as f64) as i64).min(self.play_to);
            if self.engine.ended.load(Ordering::SeqCst) || self.pos >= self.play_to {
                // the next kept piece goes on, past the cut
                let next = self.kept_speed().into_iter().find(|(a, _, _)| *a >= self.play_to).map(|(a, b, _)| (a, b));
                self.playing = false;
                self.engine.pause();
                self.pos = self.play_to;
                if let Some((a, _)) = next {
                    self.pos = a;
                    self.play();
                }
            }
            ctx.request_repaint();
        }
        // newest decoded frame → texture
        let fresh = {
            let g = self.engine.frame.lock().unwrap();
            g.as_ref().filter(|f| f.seq != self.tex_seq).map(|f| (f.seq, theme::color_image(&f.img)))
        };
        if let Some((seq, img)) = fresh {
            self.tex_seq = seq;
            match &mut self.tex {
                Some(t) => t.set(img, egui::TextureOptions::LINEAR),
                None => self.tex = Some(ctx.load_texture("video-frame", img, egui::TextureOptions::LINEAR)),
            }
        }
        let ver = self.thumbs.version.load(Ordering::SeqCst);
        if ver != self.thumb_ver {
            self.thumb_ver = ver;
            let items = self.thumbs.items.lock().unwrap();
            for (i, it) in items.iter().enumerate() {
                if self.thumb_tex[i].is_none()
                    && let Some(img) = it
                {
                    self.thumb_tex[i] = Some(ctx.load_texture(format!("thumb{i}"), theme::color_image(img), egui::TextureOptions::LINEAR));
                }
            }
        }
    }

    // ------------------------------------------------------------ export

    fn export(&mut self, ctx: &egui::Context, kind: ExportKind) {
        if self.job.is_some() {
            return;
        }
        self.pause();
        let cfg = self.shared.config();
        let opt = export::Options {
            kind,
            from: self.trim.0,
            to: self.trim.1,
            tracks: self
                .tracks
                .iter()
                .filter(|t| !t.gain.muted && t.gain.volume > 0.0)
                .map(|t| (t.stream, t.gain.volume))
                .collect(),
            mix_down: self.mix_down,
            bitrate_quality: cfg.rec_quality,
            gif_width: self.gif_width,
            gif_fps: self.gif_fps,
            quality: None,
            codec: crate::record::encoder::Codec::H264,
            aspect: self.aspect,
            crop_x: self.crop_x,
            captions: self.captions.iter().filter(|c| !c.text.trim().is_empty()).cloned().collect(),
            style: self.style,
            titles: self.titles.iter().filter(|t| !t.text.trim().is_empty()).cloned().collect(),
            transform: self.transform,
            keep: if self.dropped.is_empty() && self.speeds.is_empty() { Vec::new() } else { self.kept_speed() },
            stickers: self.stickers.clone(),
            music: self.music.clone().map(|m| {
                let at = self.out_time(m.start);
                (m, at)
            }),
        };
        let dst = export::target_path(&self.path, kind, self.trimmed() || !self.dropped.is_empty(), kind == ExportKind::Mp4 && self.aspect.vertical());
        self.done = None;
        self.job = Some(export::start(ctx, self.path.clone(), dst, self.info.clone(), opt));
    }

    /// Anything changed: what is uploaded has to be saved first.
    fn edited(&self) -> bool {
        self.trimmed()
            || !self.dropped.is_empty()
            || !self.video_on
            || self.aspect.vertical()
            || self.captions.iter().any(|c| !c.text.trim().is_empty())
            || self.titles.iter().any(|t| !t.text.trim().is_empty())
            || !self.transform.is_identity()
            || !self.speeds.is_empty()
            || !self.stickers.is_empty()
            || self.music.is_some()
            || self.tracks.iter().any(|t| t.gain.muted || (t.gain.volume - 1.0).abs() > 0.01)
    }

    /// "Upload": the source as it is, or the edited clip once it's saved.
    fn upload(&mut self, ctx: &egui::Context) {
        if self.upload.is_some() || self.job.is_some() {
            return;
        }
        if self.edited() {
            self.upload_after_save = true;
            self.export(ctx, self.save_kind());
        } else {
            let markers = self.source_markers();
            self.upload = Some(crate::upload::start_with(&self.shared.config(), self.path.clone(), None, markers));
        }
    }

    /// The primary "save": MP4, or the sound alone with the video track off.
    fn save_kind(&self) -> ExportKind {
        if self.video_on { ExportKind::Mp4 } else { ExportKind::Audio(self.audio_format) }
    }

    /// Markers inside the kept pieces, in seconds of the saved clip.
    fn clip_markers(&self) -> Vec<crate::upload::Marker> {
        let kept = self.kept();
        let at = |t: i64| kept.iter().any(|(a, b)| t >= *a && t <= *b).then(|| self.out_time(t));
        let mut out: Vec<_> = self
            .markers
            .iter()
            .filter_map(|m| at(m.t).map(|t| crate::upload::Marker { t: t as f64 / HNS as f64, text: m.text.trim().to_string() }))
            .collect();
        out.sort_by(|a, b| a.t.total_cmp(&b.t));
        out
    }

    /// Markers of the whole source file, in seconds.
    fn source_markers(&self) -> Vec<crate::upload::Marker> {
        let mut out: Vec<_> = self
            .markers
            .iter()
            .map(|m| crate::upload::Marker { t: m.t as f64 / HNS as f64, text: m.text.trim().to_string() })
            .collect();
        out.sort_by(|a, b| a.t.total_cmp(&b.t));
        out
    }

    fn add_marker(&mut self) {
        // one marker per moment: a second one nearby is the same marker
        self.marker_focus = true;
        if let Some(i) = self.markers.iter().position(|m| (m.t - self.pos).abs() < HNS / 10) {
            self.marker_edit = Some(i);
            return;
        }
        self.markers.push(Marker { t: self.pos, text: String::new() });
        self.marker_edit = Some(self.markers.len() - 1);
    }

    fn poll_job(&mut self, ctx: &egui::Context) {
        let Some(job) = &self.job else { return };
        let res = job.result.lock().unwrap().take();
        match res {
            None => ctx.request_repaint_after(std::time::Duration::from_millis(100)),
            Some(Ok(path)) => {
                let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                let what = match job.kind {
                    ExportKind::Gif => crate::i18n::t("gif сохранён"),
                    ExportKind::Audio(_) => crate::i18n::l("звук сохранён", "sound saved"),
                    ExportKind::Mp4 => crate::i18n::t("видео сохранено"),
                };
                let markers = if job.kind == ExportKind::Mp4 { self.clip_markers() } else { Vec::new() };
                if std::mem::take(&mut self.upload_after_save) {
                    self.upload = Some(crate::upload::start_with(&self.shared.config(), path.clone(), None, markers.clone()));
                }
                self.done = Some(Done { text: format!("{what} · {}", human_size(size)), path, markers });
                self.job = None;
            }
            Some(Err(e)) => {
                self.notice = Some(Notice::new(ctx, if e == crate::i18n::t("отменено") { e } else { lf!("не удалось сохранить: {e}", "could not save: {e}") }));
                self.job = None;
                self.upload_after_save = false;
            }
        }
    }

    // ------------------------------------------------------------ UI

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        egui::Panel::top("topbar")
            .exact_size(chrome::TITLE_H + 4.0)
            .show_separator_line(false)
            .frame(egui::Frame::new().fill(chrome::bar_fill()).inner_margin(egui::Margin { left: 14, right: 0, top: 0, bottom: 0 }))
            .show(ui, |ui| {
                let r = ui.max_rect();
                chrome::drag_region(ui, r.expand2(vec2(14.0, 0.0)));
                if !theme::glass() {
                    ui.painter().hline(r.x_range().expand(14.0), r.bottom() + 0.5, Stroke::new(1.0, LINE()));
                }
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    chrome::leading_space(ui);
                    chrome::mark(ui);
                    let name = self.path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    ui.label(egui::RichText::new(name).font(font_medium(13.0)).color(TEXT()));
                    ui.add_space(4.0);
                    let meta = lf!(
                        "{} · {} × {} · {:.0} fps · {}", "{} · {} × {} · {:.0} fps · {}",
                        fmt_time(self.dur(), false),
                        self.info.width,
                        self.info.height,
                        self.info.fps,
                        human_size(self.file_size)
                    );
                    ui.label(egui::RichText::new(meta).font(mono(11.0)).color(FAINT()));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        chrome::window_buttons(ui);
                        ui.spacing_mut().item_spacing.x = 4.0;
                        sep(ui);
                        let busy = self.job.is_some();
                        ui.add_enabled_ui(!busy, |ui| {
                            if !self.video_on {
                                let label = lf!("сохранить {}", "save {}", self.audio_format.ext());
                                if ui::button(ui, &label, ui::Kind::Accent).on_hover_text(crate::i18n::kb("ctrl+s")).clicked() {
                                    self.export(&ctx, self.save_kind());
                                }
                                self.upload_button(ui, &ctx);
                                let fmt = ui::button(ui, crate::i18n::l("формат", "format"), ui::Kind::Ghost);
                                egui::Popup::menu(&fmt).show(|ui| {
                                    ui.set_min_width(260.0);
                                    ui.spacing_mut().item_spacing.y = 6.0;
                                    caption(ui, crate::i18n::l("только звук", "sound only"));
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 2.0;
                                        for f in AudioFormat::ALL {
                                            if ui::filter(ui, f.ext(), self.audio_format == f).clicked() {
                                                self.audio_format = f;
                                            }
                                        }
                                    });
                                    ui.label(egui::RichText::new(self.audio_format.desc()).font(font(12.0)).color(DIM()));
                                    ui.label(
                                        egui::RichText::new(crate::i18n::l(
                                            "включённые дорожки сводятся в одну, с их громкостью",
                                            "the tracks that are on are mixed into one, at their volume",
                                        ))
                                        .font(font(12.0))
                                        .color(DIM()),
                                    );
                                });
                                return;
                            }
                            if ui::button(ui, crate::i18n::t("сохранить mp4"), ui::Kind::Accent).on_hover_text(crate::i18n::kb("ctrl+s")).clicked() {
                                self.export(&ctx, ExportKind::Mp4);
                            }
                            self.upload_button(ui, &ctx);
                            sep(ui);
                            let gif = ui::button(ui, "gif", ui::Kind::Ghost);
                            egui::Popup::menu(&gif).show(|ui| {
                                ui.set_min_width(250.0);
                                ui.spacing_mut().item_spacing.y = 6.0;
                                caption(ui, crate::i18n::t("ширина"));
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 2.0;
                                    for w in [480u32, 640, 800] {
                                        let w = w.min(self.info.width);
                                        if ui::filter(ui, &w.to_string(), self.gif_width == w).clicked() {
                                            self.gif_width = w;
                                        }
                                    }
                                    if ui::filter(ui, crate::i18n::t("оригинал"), self.gif_width == self.info.width).clicked() {
                                        self.gif_width = self.info.width;
                                    }
                                });
                                caption(ui, crate::i18n::t("кадров в секунду"));
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 2.0;
                                    for f in [10u32, 15, 24] {
                                        if ui::filter(ui, &f.to_string(), self.gif_fps == f).clicked() {
                                            self.gif_fps = f;
                                        }
                                    }
                                });
                                let secs = (self.trim.1 - self.trim.0) as f64 / HNS as f64;
                                let est = gif_estimate(self.gif_width, &self.info, self.gif_fps, secs);
                                ui.label(
                                    egui::RichText::new(lf!("без звука, около {}", "no sound, about {}", human_size(est)))
                                        .font(font(12.0))
                                        .color(DIM()),
                                );
                                if ui::button(ui, crate::i18n::t("сохранить gif"), ui::Kind::Accent).clicked() {
                                    self.export(&ctx, ExportKind::Gif);
                                    ui.close();
                                }
                            });
                        });
                        let more = ui::icon_button(ui, Icon::Settings, crate::i18n::t("ещё"), 30.0, false, ui::Kind::Ghost);
                        egui::Popup::menu(&more).show(|ui| {
                            ui.set_min_width(250.0);
                            if self.tracks.len() > 1 {
                                caption(ui, crate::i18n::t("звук в сохранённом mp4"));
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 2.0;
                                    if ui::filter(ui, crate::i18n::t("одна дорожка"), self.mix_down).clicked() {
                                        self.mix_down = true;
                                    }
                                    if ui::filter(ui, crate::i18n::t("раздельно"), !self.mix_down).clicked() {
                                        self.mix_down = false;
                                    }
                                });
                                let hint = if self.mix_down {
                                    crate::i18n::t("играет везде")
                                } else {
                                    crate::i18n::t("дорожки отдельно, для монтажа")
                                };
                                ui.label(egui::RichText::new(hint).font(font(12.0)).color(DIM()));
                                ui.add_space(6.0);
                            }
                            if menu_item(ui, Icon::Copy, crate::i18n::t("копировать исходный файл")) {
                                if crate::output::copy_file(&self.path) {
                                    self.notice = Some(Notice::new(&ctx, crate::i18n::t("файл скопирован")));
                                }
                                ui.close();
                            }
                            if crate::upload::configured(&self.shared.config())
                                && menu_item(ui, Icon::Upload, crate::i18n::t("загрузить исходный и скопировать ссылку"))
                            {
                                let markers = self.source_markers();
                                self.upload = Some(crate::upload::start_with(&self.shared.config(), self.path.clone(), None, markers));
                                ui.close();
                            }
                            if menu_item(ui, Icon::Folder, crate::i18n::t("показать в папке")) {
                                win::reveal_in_explorer(&self.path);
                                ui.close();
                            }
                        });
                    });
                });
            });
    }

    /// Speech in the kept range to subtitles (they replace the ones there).
    fn recognize(&mut self, ctx: &egui::Context, model: speech::Model) {
        self.pause();
        let tracks: Vec<(u32, f32)> = self.tracks.iter().filter(|t| !t.gain.muted && t.gain.volume > 0.0).map(|t| (t.stream, t.gain.volume)).collect();
        if tracks.is_empty() {
            self.notice = Some(Notice::new(ctx, crate::i18n::l("все дорожки звука выключены", "every sound track is off")));
            return;
        }
        self.sel = Sel::None;
        self.speech = Some(speech::start(ctx, model, self.path.clone(), tracks, self.trim.0, self.trim.1));
    }

    fn poll_speech(&mut self, ctx: &egui::Context) {
        let Some(job) = &self.speech else { return };
        let res = job.result.lock().unwrap().take();
        let Some(res) = res else {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
            return;
        };
        self.speech = None;
        match res {
            Ok(caps) if caps.is_empty() => self.notice = Some(Notice::new(ctx, crate::i18n::l("речи не нашлось", "no speech found"))),
            Ok(caps) => {
                self.snapshot();
                let (a, b) = self.trim;
                self.captions.retain(|c| c.to <= a || c.from >= b);
                let n = caps.len();
                self.captions.extend(caps);
                self.captions.sort_by_key(|c| c.from);
                self.notice = Some(Notice::new(ctx, lf!("{n} субтитров · проверь и поправь, клик по блоку", "{n} subtitles · check them, click a block to fix")));
            }
            Err(e) => self.notice = Some(Notice::new(ctx, if e == crate::i18n::t("отменено") { e } else { lf!("не распознал: {e}", "recognition failed: {e}") })),
        }
    }

    /// The card over the preview while speech is recognized.
    fn speech_overlay(&mut self, ui: &mut egui::Ui, rect: Rect) {
        let Some(job) = &self.speech else { return };
        let (stage, f, job) = (*job.stage.lock().unwrap(), job.fraction(), job.clone());
        let what = match stage {
            speech::Stage::Download => crate::i18n::l("скачиваю модель распознавания", "downloading the speech model"),
            speech::Stage::Listen => crate::i18n::l("распознаю речь", "recognizing speech"),
        };
        if progress_card(ui, rect, what, f) {
            job.cancel.store(true, Ordering::SeqCst);
        }
    }

    /// "Upload" next to "save" (when uploads are on).
    fn upload_button(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if !crate::upload::configured(&self.shared.config()) {
            return;
        }
        let tip = if self.edited() {
            crate::i18n::l("сохранить правку, загрузить и скопировать ссылку · метки тоже", "save the edit, upload it and copy the link · markers too")
        } else {
            crate::i18n::l("загрузить и скопировать ссылку · метки тоже", "upload and copy the link · markers too")
        };
        ui.add_enabled_ui(self.upload.is_none(), |ui| {
            if ui::button(ui, crate::i18n::l("загрузить", "upload"), ui::Kind::Ghost).on_hover_text(tip).clicked() {
                self.upload(ctx);
            }
        });
    }

    fn timeline(&mut self, ui: &mut egui::Ui) {
        const RULER_H: f32 = 18.0;
        let h = 16.0 + 40.0 + 6.0 + RULER_H + 2.0 + MARK_H + 4.0 + STRIP_H + 6.0 + (CAP_H + 6.0) * 4.0 + 4.0 + self.tracks.len() as f32 * (TRACK_H + 4.0) + 12.0;
        egui::Panel::bottom("timeline")
            .exact_size(h)
            .frame(egui::Frame::new().fill(ui::pane_fill()).inner_margin(egui::Margin { left: 14, right: 16, top: 10, bottom: 12 }))
            .show(ui, |ui| {
                let r = ui.max_rect();
                ui.painter().hline(egui::Rangef::new(r.left() - 14.0, r.right() + 16.0), r.top() - 10.5, Stroke::new(1.0, ui::hairline()));
                self.transport(ui);
                ui.add_space(6.0);
                let top0 = ui.cursor().top();
                let x0 = r.left() + LABEL_W;
                let x1 = r.right();
                let row = |top: f32, h: f32| Rect::from_min_max(pos2(x0, top), pos2(x1, top + h));
                let ruler = row(top0, RULER_H);
                let lane = row(ruler.bottom() + 2.0, MARK_H);
                let strip = row(lane.bottom() + 4.0, STRIP_H);
                let title_lane = row(strip.bottom() + 6.0, CAP_H);
                let image_lane = row(title_lane.bottom() + 6.0, CAP_H);
                let cap_lane = row(image_lane.bottom() + 6.0, CAP_H);
                let music_lane = row(cap_lane.bottom() + 6.0, CAP_H);
                let tracks_top = music_lane.bottom() + 10.0;
                let area = Rect::from_min_max(pos2(x0, strip.top()), pos2(x1, tracks_top + self.tracks.len() as f32 * (TRACK_H + 4.0)));
                // (the wheel over the labels is for the volumes)
                let whole = Rect::from_min_max(pos2(x0, top0), area.max);
                self.view_input(ui, whole, area);
                if self.playing {
                    self.follow();
                }
                let label = |rr: Rect| Rect::from_min_max(pos2(r.left(), rr.top()), pos2(x0 - 12.0, rr.bottom()));
                self.ruler(ui, ruler, area);
                // left labels
                let p = ui.painter().clone();
                self.video_label(ui, Rect::from_min_max(pos2(r.left(), strip.top()), pos2(x0, strip.bottom())));
                self.filmstrip(&p, strip);
                if !self.video_on {
                    p.rect_filled(strip, 3, Color32::from_black_alpha(170));
                    p.text(strip.center(), Align2::CENTER_CENTER, crate::i18n::l("видео выключено: сохранится только звук", "video off: only the sound is saved"), font(12.0), DIM());
                }
                for i in 0..self.tracks.len() {
                    let y = tracks_top + i as f32 * (TRACK_H + 4.0);
                    let row = Rect::from_min_max(pos2(r.left(), y), pos2(x1, y + TRACK_H));
                    self.track_row(ui, i, row, x0);
                }
                self.timeline_input(ui, area, strip, ruler.top());
                let clipped = p.with_clip_rect(area.expand2(vec2(GRIP_REACH, 12.0)));
                self.paint_speeds(&clipped, strip, area);
                self.paint_cuts(&clipped, strip, area);
                self.paint_trim_and_playhead(&clipped, strip, area);
                self.markers_lane(ui, lane, label(lane), area);
                self.blocks_lane(ui, title_lane, label(title_lane), area, Lane::Title);
                self.blocks_lane(ui, image_lane, label(image_lane), area, Lane::Image);
                self.blocks_lane(ui, cap_lane, label(cap_lane), area, Lane::Caption);
                self.music_lane(ui, music_lane, label(music_lane), area);
            });
    }

    /// "video" with its size, and the switch that leaves it out of the save.
    fn video_label(&mut self, ui: &mut egui::Ui, row: Rect) {
        let p = ui.painter().clone();
        let btn = Rect::from_min_size(pos2(row.left(), row.center().y - 15.0), vec2(30.0, 30.0));
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(btn));
        let (icon, tip) = if self.video_on {
            (Icon::Video, crate::i18n::l("убрать видео: сохранить только звук", "drop the video: save the sound alone"))
        } else {
            (Icon::VideoOff, crate::i18n::l("вернуть видео", "bring the video back"))
        };
        if ui::icon_button(&mut child, icon, tip, 30.0, false, ui::Kind::Ghost).clicked() {
            self.video_on = !self.video_on;
        }
        let col = if self.video_on { TEXT2() } else { FAINT() };
        p.text(pos2(row.left() + 38.0, row.center().y - 8.0), Align2::LEFT_CENTER, crate::i18n::t("видео"), font_medium(12.5), col);
        let sub = if self.video_on { format!("{} × {}", self.info.width, self.info.height) } else { crate::i18n::l("выключено", "off").to_string() };
        p.text(pos2(row.left() + 38.0, row.center().y + 9.0), Align2::LEFT_CENTER, sub, mono(11.0), FAINT());
    }

    /// Markers: flags above the filmstrip with a line through the tracks.
    /// Click = go there and edit the note, drag = move, M adds one.
    fn markers_lane(&mut self, ui: &mut egui::Ui, lane: Rect, label: Rect, area: Rect) {
        let p = ui.painter().clone();
        // the left label is the "add" button
        let add = ui.interact(label, ui.scope_id().with("marker-add"), Sense::click());
        let h = add.hovered();
        icons::paint(&p, Rect::from_center_size(pos2(label.left() + 15.0, label.center().y), Vec2::splat(14.0)), Icon::Flag, 13.0, if h { ACCENT() } else { FAINT() });
        let text = if self.markers.is_empty() { crate::i18n::l("метка · m", "marker · m") } else { crate::i18n::l("+ метка · m", "+ marker · m") };
        p.text(pos2(label.left() + 38.0, label.center().y), Align2::LEFT_CENTER, text, font(12.0), if h { TEXT() } else { FAINT() });
        if add.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(crate::i18n::l("метка на месте курсора", "a marker at the playhead")).clicked() {
            self.add_marker();
        }
        p.rect_filled(lane, 3, CANVAS());
        let mut order: Vec<usize> = (0..self.markers.len()).collect();
        order.sort_by_key(|&i| self.markers[i].t);
        let mut clicked = None;
        for i in order {
            let x = self.x_of(self.markers[i].t, area).round() + 0.5;
            let selected = self.marker_edit == Some(i);
            let flag = Rect::from_min_size(pos2(x - 1.0, lane.top() + 3.0), vec2(12.0, lane.height() - 6.0));
            let resp = ui.interact(flag.expand2(vec2(4.0, 2.0)), ui.scope_id().with(("marker", i)), Sense::click_and_drag());
            let hot = selected || resp.hovered() || self.marker_drag == Some(i);
            let col = if hot { ACCENT() } else { theme::lerp_color(DIM(), ACCENT(), 0.4) };
            p.vline(x, lane.top()..=area.bottom(), Stroke::new(1.0, col.gamma_multiply(if hot { 0.8 } else { 0.35 })));
            let pts = vec![flag.left_top(), flag.right_top(), pos2(flag.right() - 3.0, flag.center().y), flag.right_bottom(), flag.left_bottom()];
            p.add(egui::Shape::convex_polygon(pts, col, Stroke::NONE));
            if resp.drag_started() {
                self.marker_drag = Some(i);
            }
            if self.marker_drag == Some(i)
                && let Some(pt) = resp.interact_pointer_pos()
            {
                self.markers[i].t = self.t_of(pt.x, area);
            }
            if resp.drag_stopped() {
                self.marker_drag = None;
                clicked = Some(i);
            }
            let tip = if self.markers[i].text.trim().is_empty() { crate::i18n::l("метка без текста", "a marker without a note") } else { self.markers[i].text.as_str() };
            let tip = format!("{} · {}", fmt_time(self.markers[i].t, false), tip);
            if resp.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(tip).clicked() {
                clicked = Some(i);
            }
        }
        if let Some(i) = clicked {
            self.marker_edit = Some(i);
            self.marker_focus = true;
            let t = self.markers[i].t;
            self.seek(t);
        }
        self.marker_editor(ui, lane, area);
    }

    /// The note of the selected marker, in a card under its flag.
    fn marker_editor(&mut self, ui: &mut egui::Ui, lane: Rect, area: Rect) {
        let Some(i) = self.marker_edit else { return };
        if i >= self.markers.len() {
            self.marker_edit = None;
            return;
        }
        let x = self.x_of(self.markers[i].t, area);
        let w = 300.0;
        let left = (x - 14.0).clamp(area.left(), area.right() - w);
        let pos = pos2(left, lane.top() - 8.0 - 84.0);
        let mut remove = false;
        let mut close = false;
        let id = egui::Id::unique("marker-editor");
        egui::Area::new(id).order(egui::Order::Foreground).fixed_pos(pos).show(ui.ctx(), |ui| {
            ui::float_frame(5)
                .inner_margin(egui::Margin::same(10))
                .show(ui, |ui| {
                    ui.set_width(w - 20.0);
                    ui.horizontal(|ui| {
                        icons::paint(ui.painter(), Rect::from_min_size(ui.cursor().min + vec2(0.0, 1.0), Vec2::splat(16.0)), Icon::Flag, 13.0, ACCENT());
                        ui.add_space(20.0);
                        ui.label(egui::RichText::new(lf!("метка · {}", "marker · {}", fmt_time(self.markers[i].t, true))).font(font_medium(12.5)).color(TEXT()));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 2.0;
                            if ui::icon_button(ui, Icon::Close, crate::i18n::l("готово", "done"), 24.0, false, ui::Kind::Ghost).clicked() {
                                close = true;
                            }
                            if ui::icon_button(ui, Icon::Trash, crate::i18n::l("удалить метку", "delete the marker"), 24.0, false, ui::Kind::Ghost).clicked() {
                                remove = true;
                            }
                        });
                    });
                    ui.add_space(4.0);
                    let edit = egui::TextEdit::singleline(&mut self.markers[i].text)
                        .hint_text(crate::i18n::l("что здесь происходит", "what happens here"))
                        .char_limit(200)
                        .desired_width(f32::INFINITY)
                        .font(font(12.5));
                    let resp = ui.add(edit);
                    if std::mem::take(&mut self.marker_focus) {
                        resp.request_focus();
                    }
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter) || i.key_pressed(Key::Escape)) {
                        close = true;
                    }
                });
        });
        if remove {
            self.markers.remove(i);
            self.marker_edit = None;
        } else if close {
            self.marker_edit = None;
            ui.ctx().memory_mut(|m| {
                if let Some(f) = m.focused() {
                    m.surrender_focus(f);
                }
            });
        }
    }

    // ------------------------------------------------------------ cuts

    /// The pieces that stay: the trimmed range less the ones taken out.
    fn kept(&self) -> Vec<(i64, i64)> {
        let mut out = vec![self.trim];
        let mut gone = self.dropped.clone();
        gone.sort();
        for (a, b) in gone {
            out = out
                .into_iter()
                .flat_map(|(x, y)| {
                    if b <= x || a >= y {
                        vec![(x, y)]
                    } else {
                        [(x, a.max(x)), (b.min(y), y)].into_iter().filter(|(p, q)| q - p > HNS / 50).collect()
                    }
                })
                .collect();
        }
        out
    }

    /// The piece between cut points (and the trim) that holds `t`.
    fn piece_at(&self, t: i64) -> (i64, i64) {
        let a = self.splits.iter().copied().filter(|s| *s <= t).max().unwrap_or(self.trim.0).max(self.trim.0);
        let b = self.splits.iter().copied().filter(|s| *s > t).min().unwrap_or(self.trim.1).min(self.trim.1);
        (a, b)
    }

    fn snapshot(&mut self) {
        self.undo.push(self.snap());
        if self.undo.len() > 100 {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    fn snap(&self) -> Snap {
        Snap {
            trim: self.trim,
            splits: self.splits.clone(),
            dropped: self.dropped.clone(),
            captions: self.captions.clone(),
            titles: self.titles.clone(),
            stickers: self.stickers.clone(),
            speeds: self.speeds.clone(),
            music: self.music.clone(),
        }
    }

    fn restore(&mut self, s: Snap) {
        self.trim = s.trim;
        self.splits = s.splits;
        self.dropped = s.dropped;
        self.captions = s.captions;
        self.titles = s.titles;
        self.stickers = s.stickers;
        self.speeds = s.speeds;
        self.music = s.music;
        self.sel = Sel::None;
    }

    fn undo(&mut self) {
        if let Some(s) = self.undo.pop() {
            self.redo.push(self.snap());
            self.restore(s);
        }
    }

    fn redo(&mut self) {
        if let Some(s) = self.redo.pop() {
            self.undo.push(self.snap());
            self.restore(s);
        }
    }

    /// A cut at the playhead.
    fn split(&mut self) {
        let t = self.pos;
        let min = HNS / 10;
        if t <= self.trim.0 + min || t >= self.trim.1 - min || self.splits.iter().any(|s| (s - t).abs() < min) {
            return;
        }
        self.snapshot();
        self.splits.push(t);
        self.splits.sort();
    }

    /// The piece under the playhead out, or back in.
    fn toggle_piece(&mut self, ctx: &egui::Context) {
        let (a, b) = self.piece_at(self.pos);
        if let Some(i) = self.dropped.iter().position(|(x, y)| *x <= self.pos && self.pos < *y) {
            self.snapshot();
            self.dropped.remove(i);
            return;
        }
        if self.splits.is_empty() {
            self.notice = Some(Notice::new(ctx, crate::i18n::l("сначала разрежь: s ставит разрез на месте курсора", "cut first: s puts a cut at the playhead")));
            return;
        }
        let left: i64 = self.kept().iter().map(|(x, y)| (y.min(&b) - x.max(&a)).max(0)).sum();
        let total: i64 = self.kept().iter().map(|(x, y)| y - x).sum();
        if total - left < HNS / 5 {
            self.notice = Some(Notice::new(ctx, crate::i18n::l("это последний кусок", "that's the last piece left")));
            return;
        }
        self.snapshot();
        self.dropped.push((a, b));
    }

    /// Cuts and the pieces taken out, over the filmstrip and the tracks.
    fn paint_cuts(&self, p: &egui::Painter, strip: Rect, area: Rect) {
        for (a, b) in &self.dropped {
            let r = Rect::from_min_max(pos2(self.x_of(*a, area), area.top()), pos2(self.x_of(*b, area), area.bottom()));
            p.rect_filled(r, 0, Color32::from_rgba_unmultiplied(20, 6, 6, 190));
            // diagonal hatching
            let clip = p.with_clip_rect(r);
            let mut x = r.left() - r.height();
            while x < r.right() {
                clip.line_segment([pos2(x, r.bottom()), pos2(x + r.height(), r.top())], Stroke::new(1.0, Color32::from_rgba_unmultiplied(229, 72, 77, 70)));
                x += 9.0;
            }
            if r.width() > 70.0 {
                p.text(pos2(r.center().x, strip.center().y), Align2::CENTER_CENTER, crate::i18n::l("вырезано", "cut out"), font_medium(12.0), Color32::from_rgb(240, 140, 140));
            }
        }
        for s in &self.splits {
            let x = self.x_of(*s, area).round() + 0.5;
            p.vline(x, area.y_range(), Stroke::new(1.5, TEXT().gamma_multiply(0.85)));
            let tab = Rect::from_center_size(pos2(x, strip.top() + 6.0), vec2(8.0, 8.0));
            p.rect_filled(tab, 2, TEXT());
        }
        // the piece under the playhead
        if !self.splits.is_empty() {
            let (a, b) = self.piece_at(self.pos);
            let r = Rect::from_min_max(pos2(self.x_of(a, area), strip.top()), pos2(self.x_of(b, area), strip.bottom()));
            p.rect_stroke(r.shrink(1.0), 3, Stroke::new(1.5, TEXT().gamma_multiply(0.6)), StrokeKind::Inside);
        }
    }

    /// A subtitle at the playhead, as long as there's room before the next.
    fn add_caption(&mut self) {
        let from = self.pos.clamp(0, (self.dur() - HNS / 5).max(0));
        if let Some(i) = self.captions.iter().position(|c| from >= c.from && from < c.to) {
            self.select(Sel::Caption(i));
            return;
        }
        let next = self.captions.iter().map(|c| c.from).filter(|t| *t > from).min().unwrap_or(i64::MAX);
        let to = (from + CAP_LEN).min(next).min(self.dur()).max(from + HNS / 5);
        self.snapshot();
        self.captions.push(Caption { from, to, text: String::new() });
        self.select(Sel::Caption(self.captions.len() - 1));
    }

    /// Where time `t` is on the timeline (the zoomed view).
    fn x_of(&self, t: i64, area: Rect) -> f32 {
        area.left() + area.width() * ((t - self.view.0) as f64 / self.view_span() as f64) as f32
    }

    fn t_of(&self, x: f32, area: Rect) -> i64 {
        (self.view.0 + (((x - area.left()) / area.width()).clamp(0.0, 1.0) as f64 * self.view_span() as f64) as i64).clamp(0, self.dur())
    }

    fn transport(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.set_height(40.0);
            ui.spacing_mut().item_spacing.x = 8.0;
            let (icon, tip) = if self.playing { (Icon::Pause, crate::i18n::t("пауза  пробел")) } else { (Icon::Play, crate::i18n::t("играть  пробел")) };
            if ui::icon_button(ui, icon, tip, 36.0, false, ui::Kind::Accent).clicked() {
                if self.playing { self.pause() } else { self.play() }
            }
            ui.add_space(4.0);
            self.time_field(ui);
            ui.label(egui::RichText::new(format!("/ {}", fmt_time(self.dur(), true))).font(mono(12.0)).color(FAINT()));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                self.zoom_controls(ui);
                if self.trimmed() {
                    if ui::button(ui, crate::i18n::t("сбросить"), ui::Kind::Ghost).on_hover_text(crate::i18n::t("вернуть всю длину")).clicked() {
                        self.snapshot();
                        self.trim = (0, self.dur());
                    }
                    let len = fmt_time(self.trim.1 - self.trim.0, true);
                    let range = format!("{} – {}", fmt_time(self.trim.0, true), fmt_time(self.trim.1, true));
                    ui.label(egui::RichText::new(lf!("останется {range} · {len}", "keeps {range} · {len}")).font(mono(12.0)).color(ACCENT()));
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new(crate::i18n::l("тяни за кадры, чтобы сдвинуть", "drag the frames to move it")).font(font(12.0)).color(FAINT()));
                } else {
                    ui.label(
                        egui::RichText::new(crate::i18n::l("края рамки обрезают · i и o начало и конец · ctrl+колесо приближает", "the frame's edges trim · i and o: start and end · ctrl+wheel zooms"))
                            .font(font(12.0))
                            .color(FAINT()),
                    );
                }
            });
        });
    }

    /// The playhead's time; a click types another one to go to.
    fn time_field(&mut self, ui: &mut egui::Ui) {
        let Some(buf) = &mut self.time_edit else {
            let now = egui::RichText::new(fmt_time(self.pos, true)).font(mono(14.0)).color(TEXT());
            let resp = ui.add(egui::Label::new(now).sense(Sense::click()));
            if resp.on_hover_cursor(CursorIcon::Text).on_hover_text(crate::i18n::l("клик: перейти к времени, например 1:23.4", "click to go to a time, say 1:23.4")).clicked() {
                self.time_edit = Some(fmt_time(self.pos, true));
                self.time_focus = true;
            }
            return;
        };
        let out = egui::TextEdit::singleline(buf).font(mono(14.0)).char_limit(12).desired_width(72.0).show(ui);
        if std::mem::take(&mut self.time_focus) {
            // all of it picked: typing replaces it
            let mut state = out.state;
            let all = egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(buf.chars().count()));
            state.cursor.set_char_range(Some(all));
            state.store(ui.ctx(), out.response.id);
            out.response.request_focus();
        } else if !out.response.has_focus() {
            let go = ui.input(|i| i.key_pressed(Key::Enter)).then(|| parse_time(buf)).flatten();
            self.time_edit = None;
            if let Some(t) = go {
                self.jump(t);
            }
        }
    }

    fn filmstrip(&self, p: &egui::Painter, strip: Rect) {
        p.rect_filled(strip, 3, CANVAS());
        let p = p.with_clip_rect(strip);
        let n = self.thumb_tex.len().max(1) as i64;
        let dur = self.dur();
        for (i, t) in self.thumb_tex.iter().enumerate() {
            let (a, b) = (dur * i as i64 / n, dur * (i as i64 + 1) / n);
            let cell = Rect::from_min_max(pos2(self.x_of(a, strip), strip.top()), pos2(self.x_of(b, strip), strip.bottom()));
            if cell.right() < strip.left() || cell.left() > strip.right() {
                continue;
            }
            if let Some(tex) = t {
                let uv = ui::cover_uv(cell.size(), tex.size_vec2());
                p.image(tex.id(), cell, uv, Color32::WHITE);
            }
        }
    }

    fn track_row(&mut self, ui: &mut egui::Ui, i: usize, row: Rect, x0: f32) {
        let p = ui.painter().clone();
        let wave_rect = Rect::from_min_max(pos2(x0, row.top()), row.max);
        p.rect_filled(wave_rect, 3, CANVAS());
        // controls on the left
        let t = &self.tracks[i];
        let (label, icon, muted_icon, muted) = (t.label, t.icon, t.muted_icon, t.gain.muted);
        let btn = Rect::from_min_size(pos2(row.left(), row.center().y - 15.0), vec2(30.0, 30.0));
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(btn));
        let tip = if muted { crate::i18n::t("включить звук дорожки") } else { crate::i18n::t("убрать звук дорожки") };
        if ui::icon_button(&mut child, if muted { muted_icon } else { icon }, tip, 30.0, false, ui::Kind::Ghost).clicked() {
            self.tracks[i].gain.muted = !muted;
            self.sync_gains();
        }
        let col = if muted { FAINT() } else { TEXT2() };
        p.text(pos2(row.left() + 38.0, row.top() + 12.0), Align2::LEFT_CENTER, label, font_medium(12.5), col);
        let slider = Rect::from_min_max(pos2(row.left() + 36.0, row.top() + 22.0), pos2(x0 - 12.0, row.bottom() - 2.0));
        let mut sc = ui.new_child(egui::UiBuilder::new().max_rect(slider).layout(egui::Layout::left_to_right(egui::Align::Center)));
        sc.spacing_mut().slider_width = slider.width() - 52.0;
        sc.spacing_mut().item_spacing.x = 6.0;
        sc.add_enabled_ui(!muted, |ui| {
            let mut v = self.tracks[i].gain.volume;
            let resp = ui::slider(ui, &mut v, 0.0..=2.0, 0.01);
            let mut changed = resp.changed();
            changed |= ui::percent_wheel(ui, &resp, &mut v, 0.0..=2.0);
            changed |= ui::percent_value(ui, &mut v, 0.0..=2.0);
            if changed {
                self.tracks[i].gain.volume = v;
                self.sync_gains();
            }
        });
        // waveform
        let wave = self.tracks[i].wave.lock().unwrap().clone();
        match wave {
            Some(peaks) => {
                let color = if muted { LINE() } else { theme::lerp_color(TEXT2(), ACCENT(), 0.3) };
                let vol = if muted { 1.0 } else { self.tracks[i].gain.volume.min(1.6) };
                let mid = wave_rect.center().y;
                let half = wave_rect.height() / 2.0 - 3.0;
                let cols = wave_rect.width().max(1.0) as usize;
                let mut mesh = egui::Mesh::default();
                // the peaks of the part in view
                let (v0, span, dur) = (self.view.0 as f64, self.view_span() as f64, self.dur() as f64);
                let at = |c: usize| ((v0 + span * c as f64 / cols as f64) / dur * peaks.len() as f64) as usize;
                for c in 0..cols {
                    let a = at(c).min(peaks.len().saturating_sub(1));
                    let b = at(c + 1).max(a + 1).min(peaks.len());
                    let pk = peaks[a..b].iter().cloned().fold(0.0f32, f32::max);
                    let hgt = (pk.sqrt() * vol).min(1.0) * half;
                    let x = wave_rect.left() + c as f32;
                    mesh.add_colored_rect(Rect::from_min_max(pos2(x, mid - hgt - 0.5), pos2(x + 1.0, mid + hgt + 0.5)), color);
                }
                p.add(egui::Shape::mesh(mesh));
            }
            None => {
                p.text(wave_rect.center(), Align2::CENTER_CENTER, crate::i18n::t("читаю звук…"), font(11.5), FAINT());
            }
        }
    }

    /// The trim edge `pt` is on: within the grip (it sits inside the range)
    /// or a little outside it, on the filmstrip or the tracks.
    fn edge_at(&self, pt: egui::Pos2, area: Rect) -> Option<Drag> {
        if !area.expand2(vec2(GRIP_REACH, 0.0)).contains(pt) {
            return None;
        }
        let (xi, xo) = (self.x_of(self.trim.0, area), self.x_of(self.trim.1, area));
        let di = if pt.x >= xi - GRIP_REACH && pt.x <= xi + GRIP_W + 4.0 { Some((pt.x - xi).abs()) } else { None };
        let do_ = if pt.x <= xo + GRIP_REACH && pt.x >= xo - GRIP_W - 4.0 { Some((pt.x - xo).abs()) } else { None };
        match (di, do_) {
            (Some(a), Some(b)) => Some(if a <= b { Drag::In } else { Drag::Out }),
            (Some(_), None) => Some(Drag::In),
            (None, Some(_)) => Some(Drag::Out),
            (None, None) => None,
        }
    }

    /// What a press at `pt` takes: an edge of the kept range, the range
    /// itself (by its frames; the playhead over them stays in reach), or the
    /// playhead.
    fn grab_at(&self, pt: egui::Pos2, area: Rect, strip: Rect) -> Drag {
        if let Some(edge) = self.edge_at(pt, area) {
            return edge;
        }
        let t = self.t_of(pt.x, area);
        let inside = strip.contains(pt) && t > self.trim.0 && t < self.trim.1;
        if self.trimmed() && inside && (pt.x - self.x_of(self.pos, area)).abs() > 6.0 {
            return Drag::Move { grab: t - self.trim.0 };
        }
        Drag::Playhead
    }

    /// The trim changed by a drag: one undo step for all of it.
    fn drag_trim(&mut self, trim: (i64, i64)) {
        if !std::mem::replace(&mut self.drag_saved, true) {
            self.snapshot();
        }
        self.trim = trim;
    }

    /// Presses on the timeline, from the ruler (`top`) down to the tracks.
    fn timeline_input(&mut self, ui: &mut egui::Ui, area: Rect, strip: Rect, top: f32) {
        let zone = Rect::from_min_max(pos2(area.left(), top), area.max).expand2(vec2(GRIP_REACH, 0.0));
        let resp = ui.interact(zone, ui.scope_id().with("timeline"), Sense::click_and_drag());
        // what a press grabs is decided where it went down, not where the
        // pointer is once the move counts as a drag
        if resp.is_pointer_button_down_on() && self.drag == Drag::None {
            if let Some(origin) = ui.input(|i| i.pointer.press_origin()) {
                self.drag = self.grab_at(origin, area, strip);
                self.drag_saved = false;
                self.resume = self.playing;
            }
        }
        if let Some(pt) = resp.hover_pos() {
            let over = if self.drag == Drag::None { self.grab_at(pt, area, strip) } else { self.drag };
            ui.ctx().set_cursor_icon(match over {
                Drag::In | Drag::Out => CursorIcon::ResizeHorizontal,
                Drag::Move { .. } if resp.dragged() => CursorIcon::Grabbing,
                Drag::Move { .. } => CursorIcon::Grab,
                _ => CursorIcon::PointingHand,
            });
        }
        if let Some(pt) = resp.interact_pointer_pos()
            && (resp.dragged() || resp.clicked() || resp.drag_started() || resp.is_pointer_button_down_on())
        {
            // zoomed in, a drag past the end of the view scrolls it
            let past = if pt.x > area.right() { pt.x - area.right() } else { (pt.x - area.left()).min(0.0) };
            let span = self.view_span();
            if resp.dragged() && past != 0.0 && span < self.dur() {
                let dt = ui.input(|i| i.stable_dt).min(0.05);
                let a = self.view.0 + ((past / 30.0).clamp(-1.0, 1.0) * dt * span as f32) as i64;
                let a = a.clamp(0, self.dur() - span);
                self.view = (a, a + span);
                ui.ctx().request_repaint();
            }
            let t = self.t_of(pt.x, area);
            let min_len = HNS / 5;
            // held still: nothing to do (a seek decodes a frame)
            match self.drag {
                Drag::In => {
                    let v = t.min(self.trim.1 - min_len).max(0);
                    if v != self.trim.0 || self.pos != v {
                        self.drag_trim((v, self.trim.1));
                        self.seek(v);
                    }
                }
                Drag::Out => {
                    let v = t.max(self.trim.0 + min_len).min(self.dur());
                    if v != self.trim.1 || self.pos != v {
                        self.drag_trim((self.trim.0, v));
                        self.seek(v);
                    }
                }
                // a click on the frames goes there, like anywhere else
                Drag::Move { .. } if resp.clicked() => self.seek(t),
                Drag::Move { grab } if resp.dragged() => {
                    let len = self.trim.1 - self.trim.0;
                    let a = (t - grab).clamp(0, self.dur() - len);
                    if a != self.trim.0 {
                        self.drag_trim((a, a + len));
                        self.seek(a);
                    }
                }
                Drag::Playhead if t != self.pos || self.playing => self.seek(t),
                _ => {}
            }
        }
        if !ui.input(|i| i.pointer.primary_down()) {
            if std::mem::take(&mut self.resume) && !self.playing && matches!(self.drag, Drag::Playhead | Drag::Move { .. }) {
                self.play();
            }
            self.drag = Drag::None;
        }
    }

    fn paint_trim_and_playhead(&self, p: &egui::Painter, strip: Rect, area: Rect) {
        let (xi, xo) = (self.x_of(self.trim.0, area), self.x_of(self.trim.1, area));
        let shade = Color32::from_black_alpha(165);
        if xi > area.left() {
            p.rect_filled(Rect::from_min_max(area.min, pos2(xi, area.bottom())), 0, shade);
        }
        if xo < area.right() {
            p.rect_filled(Rect::from_min_max(pos2(xo, area.top()), area.max), 0, shade);
        }
        // the kept range: an accent frame over the filmstrip and a thin one
        // round the tracks, grips on both ends
        let sel = Rect::from_min_max(pos2(xi, strip.top()), pos2(xo, strip.bottom()));
        p.rect_stroke(Rect::from_min_max(pos2(xi, strip.top()), pos2(xo, area.bottom())), 4, Stroke::new(1.0, ACCENT().gamma_multiply(0.35)), StrokeKind::Inside);
        p.rect_stroke(sel, 4, Stroke::new(2.0, ACCENT()), StrokeKind::Inside);
        for (x, left, which) in [(xi, true, Drag::In), (xo, false, Drag::Out)] {
            let g = if left {
                Rect::from_min_max(pos2(x, strip.top()), pos2(x + GRIP_W, strip.bottom()))
            } else {
                Rect::from_min_max(pos2(x - GRIP_W, strip.top()), pos2(x, strip.bottom()))
            };
            let hot = self.drag == which;
            p.rect_filled(g, 4, if hot { ACCENT_HI() } else { ACCENT() });
            let cx = g.center().x;
            for dx in [-1.5, 1.5] {
                p.vline(cx + dx, (g.center().y - 7.0)..=(g.center().y + 7.0), Stroke::new(1.2, ON_ACCENT()));
            }
            // the time of the edge, above it while it's dragged (over the
            // markers' lane, which is painted later)
            let moving = matches!(self.drag, Drag::Move { .. }) && self.drag_saved;
            if hot || moving {
                let p = p.ctx().layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("trim-times")));
                let aside = if !moving { 0.0 } else if left { -26.0 } else { 26.0 };
                let t = if left { self.trim.0 } else { self.trim.1 };
                let text = fmt_time(t, true);
                let g2 = p.layout_no_wrap(text, mono(11.0), ON_ACCENT());
                let bubble = Rect::from_center_size(pos2(x + aside, strip.top() - 13.0), g2.size() + vec2(12.0, 6.0));
                p.rect_filled(bubble, 5, ACCENT());
                p.galley(bubble.center() - g2.size() / 2.0, g2, ON_ACCENT());
            }
        }
        // the handle in the middle: the range moves as a whole
        if self.trimmed() && xo - xi > 90.0 {
            let tab = Rect::from_center_size(pos2((xi + xo) / 2.0, strip.top() + 5.0), vec2(38.0, 10.0));
            p.rect_filled(tab, 4, if matches!(self.drag, Drag::Move { .. }) { ACCENT_HI() } else { ACCENT() });
            for dx in [-6.0, 0.0, 6.0] {
                p.circle_filled(tab.center() + vec2(dx, 0.0), 1.3, ON_ACCENT());
            }
        }
        // playhead
        let x = self.x_of(self.pos, area).round() + 0.5;
        p.vline(x, (area.top() - 4.0)..=area.bottom(), Stroke::new(2.0, TEXT()));
        let knob = Rect::from_center_size(pos2(x, area.top() - 5.0), vec2(10.0, 8.0));
        p.rect_filled(knob, 2, TEXT());
    }

    fn preview(&mut self, ui: &mut egui::Ui) {
        if self.aspect == Aspect::Fit {
            return self.preview_fit(ui);
        }
        let r = ui.max_rect();
        self.preview_rect = r;
        let p = ui.painter().clone();
        p.rect_filled(r, 0, ui::canvas_fill());
        let area = r.shrink(18.0);
        let aspect = self.info.width.max(1) as f32 / self.info.height.max(1) as f32;
        let mut size = vec2(area.width(), area.width() / aspect);
        if size.y > area.height() {
            size = vec2(area.height() * aspect, area.height());
        }
        let ppp = ui.ctx().pixels_per_point();
        // Never upscale beyond 1:1 physical pixels.
        let max = vec2(self.info.width as f32, self.info.height as f32) / ppp;
        if size.x > max.x {
            size = max;
        }
        let rect = Rect::from_center_size(area.center(), size);
        let resp = ui.interact(rect, ui.scope_id().with("preview"), Sense::click_and_drag());
        if let Some(tex) = &self.tex {
            p.image(tex.id(), rect, self.view_uv(), Color32::WHITE);
        }
        p.rect_stroke(rect, 0, Stroke::new(1.0, LINE()), StrokeKind::Outside);
        // 9:16 slice: what's kept is lit, a frame to drag sideways
        let shown = if self.aspect == Aspect::Crop {
            let (x, cw) = shorts::slice(self.info.width, self.info.height, self.crop_x);
            let k = rect.width() / self.info.width.max(1) as f32;
            let frame = Rect::from_min_size(pos2(rect.left() + x as f32 * k, rect.top()), vec2(cw as f32 * k, rect.height()));
            let shade = Color32::from_black_alpha(170);
            p.rect_filled(Rect::from_min_max(rect.min, pos2(frame.left(), rect.bottom())), 0, shade);
            p.rect_filled(Rect::from_min_max(pos2(frame.right(), rect.top()), rect.max), 0, shade);
            p.rect_stroke(frame, 0, Stroke::new(2.0, ACCENT()), StrokeKind::Inside);
            let room = rect.width() - frame.width();
            if resp.dragged() && room > 1.0 {
                self.crop_x = (self.crop_x + resp.drag_delta().x / room).clamp(0.0, 1.0);
            }
            if resp.hovered() || resp.dragged() {
                ui.ctx().set_cursor_icon(if resp.dragged() { CursorIcon::Grabbing } else { CursorIcon::Grab });
            }
            frame
        } else {
            rect
        };
        self.texts_overlay(ui, shown);
        if resp.clicked() && self.job.is_none() {
            if self.playing { self.pause() } else { self.play() }
        }
        if !self.playing && self.job.is_none() {
            let h = resp.hovered();
            let c = rect.center();
            let a = if h { 1.0 } else { 0.75 };
            p.circle_filled(c, 28.0, Color32::from_rgba_unmultiplied(18, 18, 17, (215.0 * a) as u8));
            icons::paint(&p, Rect::from_center_size(c + vec2(2.0, 0.0), Vec2::splat(26.0)), Icon::Play, 22.0, TEXT().gamma_multiply(a));
            if h {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
        }
        self.job_overlay(ui, rect);
        self.speech_overlay(ui, rect);
        self.done_card(ui, r);
    }

    /// "9:16 whole": the picture across the middle, the blurred copy (here
    /// just dimmed) above and below, as it will be saved.
    fn preview_fit(&mut self, ui: &mut egui::Ui) {
        let r = ui.max_rect();
        self.preview_rect = r;
        let p = ui.painter().clone();
        p.rect_filled(r, 0, ui::canvas_fill());
        let area = r.shrink(18.0);
        let mut size = vec2(area.height() * 9.0 / 16.0, area.height());
        if size.x > area.width() {
            size = vec2(area.width(), area.width() * 16.0 / 9.0);
        }
        let rect = Rect::from_center_size(area.center(), size);
        let resp = ui.interact(rect, ui.scope_id().with("preview"), Sense::click());
        if let Some(tex) = &self.tex {
            let (x, cw) = shorts::slice(self.info.width, self.info.height, 0.5);
            let w = self.info.width.max(1) as f32;
            let view = self.view_uv();
            let sub = |u0: f32, u1: f32| Rect::from_min_max(pos2(view.left() + view.width() * u0, view.top()), pos2(view.left() + view.width() * u1, view.bottom()));
            p.image(tex.id(), rect, sub(x as f32 / w, (x + cw) as f32 / w), Color32::from_gray(110));
            let band_h = rect.width() * self.info.height as f32 / w;
            let band = Rect::from_center_size(rect.center(), vec2(rect.width(), band_h));
            p.image(tex.id(), band, view, Color32::WHITE);
        }
        p.rect_stroke(rect, 0, Stroke::new(1.0, LINE()), StrokeKind::Outside);
        self.texts_overlay(ui, rect);
        self.speech_overlay(ui, rect);
        if resp.clicked() && self.job.is_none() {
            if self.playing { self.pause() } else { self.play() }
        }
        if !self.playing && self.job.is_none() {
            let c = rect.center();
            let a = if resp.hovered() { 1.0 } else { 0.75 };
            p.circle_filled(c, 28.0, Color32::from_rgba_unmultiplied(18, 18, 17, (215.0 * a) as u8));
            icons::paint(&p, Rect::from_center_size(c + vec2(2.0, 0.0), Vec2::splat(26.0)), Icon::Play, 22.0, TEXT().gamma_multiply(a));
        }
        self.job_overlay(ui, rect);
        self.done_card(ui, r);
    }

    /// The part of the picture in view now (zoom, the slow push in), as uv.
    fn view_uv(&self) -> Rect {
        let total = self.kept_speed().iter().map(|(a, b, s)| ((b - a) as f64 / *s as f64) as i64).sum::<i64>().max(1);
        let (x, y, w, h) = self.transform.view(self.out_time(self.pos) as f32 / total as f32);
        Rect::from_min_size(pos2(x, y), vec2(w, h))
    }

    fn job_overlay(&mut self, ui: &mut egui::Ui, rect: Rect) {
        let Some(job) = &self.job else { return };
        let what = match job.kind {
            ExportKind::Gif => crate::i18n::t("сохраняю gif"),
            ExportKind::Audio(_) => crate::i18n::l("сохраняю звук", "saving the sound"),
            ExportKind::Mp4 => crate::i18n::t("сохраняю видео"),
        };
        if progress_card(ui, rect, what, job.fraction()) {
            job.cancel.store(true, Ordering::SeqCst);
        }
    }

    fn done_card(&mut self, ui: &mut egui::Ui, r: Rect) {
        let Some(done) = &self.done else { return };
        let p = ui.painter().clone();
        let upload = crate::upload::configured(&self.shared.config());
        // "video saved · 12 mb"
        let (what, size) = done.text.split_once(" · ").unwrap_or((&done.text, ""));
        let what = p.layout_no_wrap(what.to_string(), font_medium(13.0), Color32::PLACEHOLDER);
        let size = p.layout_no_wrap(size.to_string(), mono(11.5), Color32::PLACEHOLDER);
        let buttons = if upload { 4.0 } else { 3.0 } * 32.0 - 2.0;
        let (h, side) = if ui::panels() { (46.0, 14.0) } else { (40.0, 17.0) };
        let w = side + what.size().x + 8.0 + size.size().x + 14.0 + buttons + 6.0;
        let w = if ui::panels() { w.max(320.0) } else { w };
        let card = Rect::from_min_size(r.right_bottom() - vec2(16.0 + w, 16.0 + h), vec2(w, h));
        ui::paint_plate(&p, card, None, 1.0);
        let x = card.left() + side;
        let size_x = x + what.size().x + 8.0;
        p.galley(pos2(x, card.center().y - what.size().y / 2.0), what, TEXT());
        p.galley(pos2(size_x, card.center().y - size.size().y / 2.0 + 0.5), size, DIM());
        let path = done.path.clone();
        let mut close = false;
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(card.shrink2(vec2(6.0, 0.0)))
                .layout(egui::Layout::right_to_left(egui::Align::Center)),
        );
        child.spacing_mut().item_spacing.x = 2.0;
        if ui::icon_button(&mut child, Icon::Close, crate::i18n::t("скрыть"), 30.0, false, ui::Kind::Ghost).clicked() {
            close = true;
        }
        if ui::icon_button(&mut child, Icon::Folder, crate::i18n::t("показать в папке"), 30.0, false, ui::Kind::Ghost).clicked() {
            win::reveal_in_explorer(&path);
        }
        if upload
            && ui::icon_button(&mut child, Icon::Upload, crate::i18n::t("загрузить и скопировать ссылку"), 30.0, false, ui::Kind::Ghost).clicked()
        {
            let markers = done.markers.clone();
            self.upload = Some(crate::upload::start_with(&self.shared.config(), path.clone(), None, markers));
        }
        if ui::icon_button(&mut child, Icon::Copy, crate::i18n::t("копировать файл"), 30.0, false, ui::Kind::Ghost).clicked()
            && crate::output::copy_file(&path)
        {
            self.notice = Some(Notice::new(ui.ctx(), crate::i18n::t("файл скопирован")));
        }
        if close {
            self.done = None;
        }
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        // typing a marker's note: letters are text, not shortcuts
        if self.job.is_some() || ctx.memory(|m| m.focused().is_some()) {
            return;
        }
        let (cmd, shift) = ctx.input(|i| (i.modifiers.command, i.modifiers.shift));
        let pressed = |k: Key| ctx.input(|i| i.key_pressed(k));
        if pressed(Key::Space) {
            if self.playing { self.pause() } else { self.play() }
        }
        if cmd && pressed(Key::S) {
            self.export(ctx, self.save_kind());
        }
        if !cmd && pressed(Key::M) {
            self.add_marker();
        }
        if !cmd && pressed(Key::T) {
            self.add_caption();
        }
        if !cmd && pressed(Key::S) {
            self.split();
        }
        if (pressed(Key::Delete) || pressed(Key::Backspace)) && !self.delete_selected() {
            self.toggle_piece(ctx);
        }
        if pressed(Key::Escape) {
            self.sel = Sel::None;
        }
        if cmd && (pressed(Key::Y) || (shift && pressed(Key::Z))) {
            self.redo();
        } else if cmd && pressed(Key::Z) {
            self.undo();
        }
        let step = if shift { 5 * HNS } else { HNS };
        if pressed(Key::ArrowLeft) {
            self.jump(self.pos - step);
        }
        if pressed(Key::ArrowRight) {
            self.jump(self.pos + step);
        }
        if pressed(Key::Home) {
            self.jump(self.trim.0);
        }
        if pressed(Key::End) {
            self.seek(self.trim.1);
        }
        if pressed(Key::I) && self.pos < self.trim.1 - HNS / 5 {
            self.snapshot();
            self.trim.0 = self.pos;
        }
        if pressed(Key::O) && self.pos > self.trim.0 + HNS / 5 {
            self.snapshot();
            self.trim.1 = self.pos;
        }
    }
}

impl eframe::App for VideoApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        if theme::glass() { [0.0; 4] } else { CANVAS().to_normalized_gamma_f32() }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.frame_no = self.frame_no.saturating_add(1);
        if let Some(h) = self.hwnd {
            if self.frame_no == 3 {
                win::cloak(h, false);
                win::force_foreground(h);
            } else if self.frame_no < 3 {
                ctx.request_repaint();
            }
        }
        if ctx.input(|i| i.viewport().close_requested()) && (self.job.is_some()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.notice = Some(Notice::new(&ctx, crate::i18n::t("ещё сохраняется")));
        }
        self.tick(&ctx);
        self.poll_job(&ctx);
        self.poll_speech(&ctx);
        if let Some(job) = &self.upload {
            match job.result() {
                None => {
                    let pct = job.fraction() * 100.0;
                    self.notice = Some(Notice::new(&ctx, lf!("загрузка {pct:.0}%", "uploading {pct:.0}%")));
                    ctx.request_repaint_after(std::time::Duration::from_millis(200));
                }
                Some(Ok(_)) => {
                    let text = match &job.note {
                        Some(n) => format!("{} · {n}", crate::i18n::t("ссылка скопирована")),
                        None => crate::i18n::t("ссылка скопирована").to_string(),
                    };
                    self.notice = Some(Notice::new(&ctx, text));
                    self.upload = None;
                }
                Some(Err(e)) => {
                    self.notice = Some(Notice::new(&ctx, lf!("не загрузилось: {e}", "upload failed: {e}")));
                    self.upload = None;
                }
            }
        }
        self.top_bar(ui);
        self.tool_strip(ui);
        self.timeline(ui);
        self.inspector(ui);
        self.shortcuts(&ctx);
        egui::CentralPanel::no_frame().show(ui, |ui| self.preview(ui));
        chrome::frame_border(&ctx);
        if let Some(n) = &self.notice
            && !n.show(&ctx, self.preview_rect)
        {
            self.notice = None;
        }
    }
}

// ---------------------------------------------------------------------------

/// Something long being done over the preview: what, how far, and a way to
/// stop it. Returns true when that is clicked.
fn progress_card(ui: &mut egui::Ui, rect: Rect, what: &str, f: f32) -> bool {
    let p = ui.painter().clone();
    p.rect_filled(rect, 0, Color32::from_black_alpha(150));
    let what = p.layout_no_wrap(what.to_string(), font_medium(13.0), Color32::PLACEHOLDER);
    // as wide as "100%", so nothing jumps on the way there
    let pct_w = p.layout_no_wrap("100%".to_string(), mono(12.0), Color32::PLACEHOLDER).size().x;
    let (side, h) = if ui::panels() { (14.0, 46.0) } else { (17.0, 40.0) };
    let w = side + what.size().x + 8.0 + pct_w + 8.0 + 30.0 + 6.0;
    let card = Rect::from_center_size(rect.center(), vec2(if ui::panels() { w.max(300.0) } else { w }, h));
    ui::paint_plate(&p, card, Some(f), 1.0);
    let y = card.center().y;
    let x = card.left() + side;
    let pct_x = x + what.size().x + 8.0;
    p.galley(pos2(x, y - what.size().y / 2.0), what, TEXT());
    p.text(pos2(pct_x, y + 0.5), Align2::LEFT_CENTER, format!("{:.0}%", f * 100.0), mono(12.0), TEXT2());
    let mut child = ui.new_child(
        egui::UiBuilder::new().max_rect(card.shrink2(vec2(6.0, 0.0))).layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    let cancel = crate::i18n::t("отмена");
    if ui::panels() {
        ui::button(&mut child, cancel, ui::Kind::Ghost).clicked()
    } else {
        ui::icon_button_sized(&mut child, Icon::Close, cancel, 30.0, 13.0, false, ui::Kind::Ghost).clicked()
    }
}

fn fmt_time(t: i64, fraction: bool) -> String {
    let t = t.max(0);
    let secs = t / HNS;
    let (m, s) = (secs / 60, secs % 60);
    if fraction {
        format!("{m}:{s:02}.{}", (t % HNS) / (HNS / 10))
    } else {
        format!("{m}:{s:02}")
    }
}

/// "1:23.4", "83,4", "1:02:03" → a time.
fn parse_time(s: &str) -> Option<i64> {
    let mut secs = 0f64;
    for part in s.trim().replace(',', ".").split(':') {
        let v = part.trim().parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0)?;
        secs = secs * 60.0 + v;
    }
    Some((secs * HNS as f64).round() as i64)
}

fn human_size(b: u64) -> String {
    let kb = b as f64 / 1024.0;
    if kb < 1000.0 {
        lf!("{kb:.0} кб", "{kb:.0} kb")
    } else if kb < 1024.0 * 1000.0 {
        lf!("{:.1} мб", "{:.1} mb", kb / 1024.0).replace('.', ",")
    } else {
        lf!("{:.2} гб", "{:.2} gb", kb / 1024.0 / 1024.0).replace('.', ",")
    }
}

/// Very rough GIF size guess, so 4K-at-24-fps surprises show up front.
fn gif_estimate(width: u32, info: &MediaInfo, fps: u32, secs: f64) -> u64 {
    let h = width as f64 * info.height as f64 / info.width.max(1) as f64;
    (width as f64 * h * 0.12 * fps as f64 * secs) as u64
}

fn sep(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(9.0, 30.0), Sense::hover());
    ui.painter().vline(rect.center().x, rect.shrink2(vec2(0.0, 6.0)).y_range(), Stroke::new(1.0, ui::hairline()));
}

fn caption(ui: &mut egui::Ui, text: &str) {
    ui.label(egui::RichText::new(text).font(font_medium(12.0)).color(TEXT2()));
}

fn menu_item(ui: &mut egui::Ui, icon: Icon, label: &str) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width().max(230.0), 28.0), Sense::click());
    let h = resp.hovered();
    if h {
        ui.painter().rect_filled(rect, ui::soft_radius(3), ui::hover_fill());
    }
    let ir = Rect::from_center_size(pos2(rect.left() + 16.0, rect.center().y), vec2(16.0, 16.0));
    icons::paint(ui.painter(), ir, icon, 14.0, if h { ACCENT() } else { DIM() });
    ui.painter().text(pos2(rect.left() + 32.0, rect.center().y), Align2::LEFT_CENTER, label, font(13.0), TEXT());
    resp.clicked()
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, PointerButton, Pos2};

    /// The editor on a clip that isn't there, driven by a made-up mouse.
    struct Rig {
        ctx: egui::Context,
        app: VideoApp,
        time: f64,
    }

    impl Rig {
        fn new(secs: i64) -> Self {
            let ctx = egui::Context::default();
            theme::apply(&ctx);
            let info = MediaInfo { width: 1920, height: 1080, fps: 60.0, duration: secs * HNS, video_stream: Some(0), audio_streams: vec![1, 2], audio_tracks: 2 };
            let app = VideoApp::new(&ctx, Shared::new(config::Config::default()), PathBuf::from("no-such-clip.mp4"), info, None);
            let mut rig = Self { ctx, app, time: 0.0 };
            rig.frame(vec![]);
            rig.frame(vec![]);
            rig
        }

        fn frame(&mut self, events: Vec<Event>) {
            self.time += 1.0 / 60.0;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1320.0, 860.0))),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let app = &mut self.app;
            let mut out = self.ctx.run_ui(input, |ui| {
                app.tool_strip(ui);
                app.timeline(ui);
                app.inspector(ui);
            });
            out.textures_delta.clear();
        }

        fn button(&mut self, pos: Pos2, pressed: bool) {
            self.frame(vec![Event::PointerMoved(pos), Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Default::default() }]);
        }

        fn drag(&mut self, from: Pos2, to: Pos2) {
            self.frame(vec![Event::PointerMoved(from)]);
            self.button(from, true);
            for i in 1..=10 {
                self.frame(vec![Event::PointerMoved(from + (to - from) * (i as f32 / 10.0))]);
            }
            self.button(to, false);
            self.frame(vec![]);
        }

        fn click(&mut self, at: Pos2) {
            self.frame(vec![Event::PointerMoved(at)]);
            self.button(at, true);
            self.button(at, false);
            self.frame(vec![]);
        }
    }

    const LEFT: f32 = 14.0 + LABEL_W;
    const RIGHT: f32 = 1320.0 - 16.0;

    /// Where time `secs` of a minute-long clip is across the timeline.
    fn x(secs: f32) -> f32 {
        LEFT + (RIGHT - LEFT) * secs / 60.0
    }

    fn secs(t: i64) -> f64 {
        t as f64 / HNS as f64
    }

    /// The rows' middles, counted up from the window's bottom as laid out.
    fn rows() -> (f32, f32, f32) {
        let tracks = 860.0 - 12.0 - 2.0 * (TRACK_H + 4.0) + 4.0;
        let strip = tracks - 10.0 - 4.0 * (CAP_H + 6.0) - STRIP_H / 2.0;
        let ruler = strip - STRIP_H / 2.0 - 4.0 - MARK_H - 2.0 - 9.0;
        (ruler, strip, tracks + 33.0)
    }

    #[test]
    fn edges_trim_and_the_frames_move_the_range() {
        let mut r = Rig::new(60);
        let (_, strip, _) = rows();
        r.drag(pos2(x(0.0) + 4.0, strip), pos2(x(10.0), strip));
        r.drag(pos2(x(60.0) - 4.0, strip), pos2(x(30.0), strip));
        let (a, b) = r.app.trim;
        assert!((secs(a) - 10.0).abs() < 0.3 && (secs(b) - 30.0).abs() < 0.3, "{} {}", secs(a), secs(b));
        // taken by the frames, it slides whole
        r.drag(pos2(x(20.0), strip), pos2(x(35.0), strip));
        assert_eq!(r.app.trim.1 - r.app.trim.0, b - a);
        assert!((secs(r.app.trim.0 - a) - 15.0).abs() < 0.1, "{}", secs(r.app.trim.0));
        assert_eq!(r.app.pos, r.app.trim.0);
        // and stops at the clip's end
        r.drag(pos2(x(30.0), strip), pos2(x(60.0), strip));
        assert_eq!(r.app.trim, (60 * HNS - (b - a), 60 * HNS));
        // one undo step a drag
        r.app.undo();
        r.app.undo();
        assert_eq!(r.app.trim, (a, b));
    }

    #[test]
    fn a_click_anywhere_goes_there() {
        let mut r = Rig::new(60);
        let (ruler, strip, tracks) = rows();
        for trim in [(0, 60 * HNS), (10 * HNS, 30 * HNS)] {
            for y in [ruler, strip, tracks] {
                for at in [20.0, 45.0] {
                    r.app.trim = trim;
                    r.app.pos = 0;
                    r.click(pos2(x(at), y));
                    assert!((secs(r.app.pos) - at as f64).abs() < 0.1, "y {y}: {} for {at}", secs(r.app.pos));
                    assert_eq!(r.app.trim, trim);
                }
            }
        }
        // the ruler scrubs over a trimmed range instead of moving it
        r.drag(pos2(x(15.0), ruler), pos2(x(25.0), ruler));
        assert!((secs(r.app.pos) - 25.0).abs() < 0.1);
        assert_eq!(r.app.trim, (10 * HNS, 30 * HNS));
    }

    #[test]
    fn a_seek_keeps_playing() {
        let mut r = Rig::new(60);
        let (ruler, ..) = rows();
        r.app.trim = (10 * HNS, 30 * HNS);
        r.app.playing = true;
        r.click(pos2(x(45.0), ruler));
        assert!(r.app.playing);
        // past the kept range: on to the end of the clip
        assert_eq!(r.app.play_to, 60 * HNS);
        r.app.pause();
        r.app.pos = 2 * HNS;
        r.app.play();
        assert_eq!((r.app.pos, r.app.play_to), (2 * HNS, 10 * HNS));
        // at the range's end it starts over
        r.app.pause();
        r.app.pos = 30 * HNS;
        r.app.play();
        assert_eq!((r.app.pos, r.app.play_to), (10 * HNS, 30 * HNS));
    }

    #[test]
    fn volume_by_one_percent() {
        let mut r = Rig::new(60);
        let (.., tracks) = rows();
        let at = pos2(14.0 + 100.0, tracks);
        r.frame(vec![Event::PointerMoved(at)]);
        r.frame(vec![]);
        for (dy, want) in [(-1.0, 0.99), (-1.0, 0.98), (1.0, 0.99)] {
            r.frame(vec![Event::MouseWheel { unit: egui::MouseWheelUnit::Line, delta: vec2(0.0, dy), phase: egui::TouchPhase::Move, modifiers: Default::default(), source: egui::MouseWheelSource::Wheel }]);
            assert!((r.app.tracks[0].gain.volume - want).abs() < 0.001, "{}", r.app.tracks[0].gain.volume);
        }
        // typed in
        let field = pos2(14.0 + LABEL_W - 12.0 - 24.0, tracks);
        r.click(field);
        r.frame(vec![Event::Text("37".into())]);
        r.frame(vec![Event::Key { key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() }]);
        r.frame(vec![]);
        assert!((r.app.tracks[0].gain.volume - 0.37).abs() < 0.001, "{}", r.app.tracks[0].gain.volume);
        assert_eq!(r.app.tracks[1].gain.volume, 1.0);
    }

    #[test]
    fn typed_times() {
        assert_eq!(parse_time("1:23.4"), Some(834 * HNS / 10));
        assert_eq!(parse_time(" 83,4 "), Some(834 * HNS / 10));
        assert_eq!(parse_time("1:02:03"), Some(3723 * HNS));
        assert_eq!(parse_time("abc"), None);
        assert_eq!(parse_time("-5"), None);
        assert_eq!(parse_time(""), None);
    }
}
