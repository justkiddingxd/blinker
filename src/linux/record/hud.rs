//! On-screen recording chrome on Linux: a dashed viewfinder around the
//! recorded area and a small pill with a pulsing dot, the elapsed time, pause
//! and stop. Two X11 windows on a thread of their own; the pictures are the
//! same tiny-skia drawings as on Windows.
//!
//! X11 has no way to leave a window out of a recording: the pill shows only
//! where it isn't recorded. With the whole monitor recorded it goes to
//! another one, or stays away (stop by the hotkey or in the tray menu).

pub(crate) use super::pill::*;
use super::Clock;
use super::encoder::HNS;
use crate::win::{self, IRect, Monitor, x};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tiny_skia as sk;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event;
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{self, ConnectionExt as _, EventMask};

pub struct Hud {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

/// Where the pill goes for `area`; None: nowhere it wouldn't be recorded.
fn free_place(area: IRect, monitor: &Monitor, size: (i32, i32), s: f32) -> Option<(i32, i32)> {
    let clear = |p: (i32, i32)| IRect::new(p.0, p.1, size.0, size.1).intersect(&area).is_empty();
    let at = pill_position(area, monitor, size, s);
    if clear(at) {
        return Some(at);
    }
    // the settings' place is inside the area: beside it, then another monitor
    let g = (12.0 * s).round() as i32;
    let work = monitor.work;
    let mid = |lo: i32, len: i32, own: i32| lo + (len - own) / 2;
    let around = [
        (mid(area.x, area.w, size.0), area.bottom() + g),
        (mid(area.x, area.w, size.0), area.y - g - size.1),
        (area.x - g - size.0, mid(area.y, area.h, size.1)),
        (area.right() + g, mid(area.y, area.h, size.1)),
    ];
    let inside = |p: &(i32, i32)| p.0 >= work.x && p.1 >= work.y && p.0 + size.0 <= work.right() && p.1 + size.1 <= work.bottom();
    around.into_iter().find(inside).or_else(|| {
        let other = win::monitors().into_iter().find(|m| m.rect != monitor.rect)?;
        Some(pill_position(other.rect, &other, size, s)).filter(|p| clear(*p))
    })
}

/// A window with an alpha channel, on top of everything and never focused.
struct Panel {
    w: u32,
    gc: u32,
}

impl Panel {
    fn new(x: &x::X, r: IRect) -> Option<Self> {
        let screen = x.c.setup().roots.iter().find(|s| s.root == x.root)?;
        let visual = screen.allowed_depths.iter().find(|d| d.depth == 32)?.visuals.iter().find(|v| v.class == xproto::VisualClass::TRUE_COLOR)?.visual_id;
        let (map, w, gc) = (x.c.generate_id().ok()?, x.c.generate_id().ok()?, x.c.generate_id().ok()?);
        x.c.create_colormap(xproto::ColormapAlloc::NONE, map, x.root, visual).ok()?;
        let events = EventMask::EXPOSURE | EventMask::BUTTON_PRESS | EventMask::POINTER_MOTION | EventMask::LEAVE_WINDOW;
        let aux = xproto::CreateWindowAux::new().background_pixel(0).border_pixel(0).colormap(map).override_redirect(1).event_mask(events);
        x.c.create_window(32, w, x.root, r.x as i16, r.y as i16, r.w as u16, r.h as u16, 0, xproto::WindowClass::INPUT_OUTPUT, visual, &aux).ok()?;
        x.c.create_gc(gc, w, &xproto::CreateGCAux::new()).ok()?;
        Some(Panel { w, gc })
    }

    /// Premultiplied RGBA rows into the window, in pieces a request can hold.
    fn paint(&self, x: &x::X, pm: &sk::Pixmap) {
        let (w, h) = (pm.width() as usize, pm.height() as usize);
        let bgra: Vec<u8> = pm.data().chunks_exact(4).flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
        let rows = ((x.c.maximum_request_bytes().min(4 << 20) - 64) / (w * 4)).max(1);
        for (i, part) in bgra.chunks(rows * w * 4).enumerate() {
            let n = part.len() / (w * 4);
            let _ = x.c.put_image(xproto::ImageFormat::Z_PIXMAP, self.w, self.gc, w as u16, n as u16, 0, (i * rows).min(h) as i16, 0, 32, part);
        }
    }

    fn shape(&self, x: &x::X, kind: shape::SK, parts: &[xproto::Rectangle]) {
        let _ = x.c.shape_rectangles(shape::SO::SET, kind, xproto::ClipOrdering::UNSORTED, self.w, 0, 0, parts);
    }

    fn show(&self, x: &x::X) {
        let _ = x.c.map_window(self.w);
        let _ = x.c.configure_window(self.w, &xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE));
    }
}

impl Hud {
    /// `frame`: draw the viewfinder around `area` (not for window recording,
    /// where the window may move).
    pub fn show(
        area: IRect,
        monitor: &Monitor,
        frame: bool,
        follow: Option<isize>,
        clock: Arc<Clock>,
        on_stop: impl Fn() + Send + 'static,
        on_pause: impl Fn() + Send + 'static,
    ) -> Hud {
        let stop = Arc::new(AtomicBool::new(false));
        let (st, monitor) = (stop.clone(), *monitor);
        let thread = std::thread::spawn(move || {
            if run(area, monitor, frame, follow.map(|h| h as u32), &clock, &on_stop, &on_pause, &st).is_none() {
                crate::config::log::error("recording: no pill on the screen (the X server refused its window)");
            }
        });
        Hud { stop, thread: Some(thread) }
    }

    pub fn close(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run(area: IRect, monitor: Monitor, frame: bool, follow: Option<u32>, clock: &Clock, on_stop: &dyn Fn(), on_pause: &dyn Fn(), stop: &AtomicBool) -> Option<()> {
    let x = x::connect()?;
    let s = monitor.scale.max(1.0);
    if frame {
        // room for the frame's corner brackets (see `draw_frame`), a ring:
        // nothing over the area itself
        let m = (7.0 * s).round() as i32;
        let r = IRect::new(area.x - m, area.y - m, area.w + 2 * m, area.h + 2 * m);
        let mut pm = sk::Pixmap::new(r.w as u32, r.h as u32)?;
        draw_frame(&mut pm, (m as f32, m as f32), (area.w as f32, area.h as f32), s);
        let p = Panel::new(&x, r)?;
        let rect = |x: i32, y: i32, w: i32, h: i32| xproto::Rectangle { x: x as i16, y: y as i16, width: w as u16, height: h as u16 };
        p.shape(&x, shape::SK::BOUNDING, &[rect(0, 0, r.w, m), rect(0, r.h - m, r.w, m), rect(0, m, m, area.h), rect(r.w - m, m, m, area.h)]);
        p.shape(&x, shape::SK::INPUT, &[]);
        p.show(&x);
        p.paint(&x, &pm);
        let _ = x.c.flush();
    }
    let (size, pause_x, stop_x) = pill_layout(s);
    // a window is recorded by itself, whatever lies over it
    let place = |a: IRect, m: &Monitor| if follow.is_some() { Some(pill_position(a, m, size, s)) } else { free_place(a, m, size, s) };
    let Some(mut at) = place(area, &monitor) else {
        crate::config::log::info("recording: the pill has no place outside the picture, stop by the hotkey or in the tray menu");
        while !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(50));
        }
        return Some(());
    };
    let pill = Panel::new(&x, IRect::new(at.0, at.1, size.0, size.1))?;
    pill.show(&x);
    let hand = hand_cursor(&x);
    let button_at = |px: i32| {
        if px >= stop_x.0 {
            Some(Btn::Stop)
        } else if px >= pause_x.0 {
            Some(Btn::Pause)
        } else {
            None
        }
    };
    let shown = Instant::now();
    let mut hover: Option<Btn> = None;
    let mut painted: Option<Instant> = None;
    while !stop.load(Ordering::SeqCst) {
        let before = hover;
        while let Ok(Some(e)) = x.c.poll_for_event() {
            match e {
                Event::MotionNotify(e) => hover = button_at(e.event_x as i32),
                Event::LeaveNotify(_) => hover = None,
                Event::ButtonPress(e) if e.detail == 1 => match button_at(e.event_x as i32) {
                    Some(Btn::Stop) => on_stop(),
                    Some(Btn::Pause) => on_pause(),
                    None => {}
                },
                Event::Expose(_) => painted = None,
                _ => {}
            }
        }
        if let Some(b) = follow.and_then(win::window_bounds)
            && let Some(m) = win::monitor_at(&win::monitors(), b.x + b.w / 2, b.y + b.h / 2)
            && let Some(to) = place(b, &m)
            && to != at
        {
            at = to;
            let _ = x.c.configure_window(pill.w, &xproto::ConfigureWindowAux::new().x(at.0).y(at.1));
        }
        if before != hover {
            painted = None;
            if let Some(h) = hand {
                let _ = x.c.change_window_attributes(pill.w, &xproto::ChangeWindowAttributesAux::new().cursor(if hover.is_some() { h } else { 0 }));
            }
        }
        if painted.is_none_or(|t| t.elapsed() >= Duration::from_millis(33)) {
            let look = PillLook { secs: (clock.now().max(0) / HNS) as u64, paused: clock.is_paused(), clock: shown.elapsed().as_secs_f32(), hover, glass: false };
            if let Some(pm) = draw_pill(&look, s) {
                pill.paint(&x, &pm);
            }
            painted = Some(Instant::now());
        }
        if x.c.flush().is_err() {
            return None;
        }
        std::thread::sleep(Duration::from_millis(if follow.is_some() { 8 } else { 16 }));
    }
    // the windows go with the connection
    Some(())
}

/// The pointing hand of X's own cursor font.
fn hand_cursor(x: &x::X) -> Option<u32> {
    let (font, cursor) = (x.c.generate_id().ok()?, x.c.generate_id().ok()?);
    x.c.open_font(font, b"cursor").ok()?.check().ok()?;
    x.c.create_glyph_cursor(cursor, font, font, 60, 61, 0, 0, 0, u16::MAX, u16::MAX, u16::MAX).ok()?.check().ok()?;
    Some(cursor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pill_keeps_out_of_the_picture() {
        let m = Monitor { rect: IRect::new(0, 0, 1920, 1080), work: IRect::new(0, 0, 1920, 1080), scale: 1.0 };
        let size = (150, 34);
        // full height, room on the sides only
        let a = IRect::new(400, 0, 800, 1080);
        let p = free_place(a, &m, size, 1.0).unwrap();
        assert!(IRect::new(p.0, p.1, size.0, size.1).intersect(&a).is_empty(), "{p:?}");
    }
}
