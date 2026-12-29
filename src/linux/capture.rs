//! Screen grabbing and window discovery on Linux: straight from the X server,
//! or in a Wayland session from the desktop (its portal, or `grim`).

use crate::win::{self, IRect, Monitor};
use image::RgbaImage;

#[derive(Clone, Debug)]
pub struct WindowInfo {
    /// In snapshot image coordinates.
    pub rect: IRect,
    pub hwnd: isize,
    #[allow(dead_code)]
    pub title: String,
    /// Parts of the window worth taking alone (none on Linux).
    pub parts: Vec<IRect>,
}

/// A frozen copy of the whole virtual desktop plus the geometry the overlay
/// needs for snapping. All rects are relative to the image (0,0 = `origin`).
pub struct Snapshot {
    pub image: RgbaImage,
    pub origin: (i32, i32),
    pub windows: Vec<WindowInfo>,
    pub monitors: Vec<Monitor>,
}

impl Snapshot {
    pub fn monitor_at(&self, x: i32, y: i32) -> Monitor {
        win::monitor_at(&self.monitors, x, y).unwrap_or(Monitor {
            rect: IRect::new(0, 0, self.image.width() as i32, self.image.height() as i32),
            work: IRect::new(0, 0, self.image.width() as i32, self.image.height() as i32),
            scale: 1.0,
        })
    }
}

pub fn grab_desktop() -> Option<Snapshot> {
    let vs = win::virtual_screen();
    // before the picture: the order of the windows matches what we freeze.
    // On Wayland only XWayland's windows are known, and not what covers
    // them: none are offered
    let windows = if win::wayland() { Vec::new() } else { win::x::visible_windows() };
    let windows = windows
        .into_iter()
        .filter_map(|(w, r, title)| {
            let r = r.intersect(&vs);
            (!r.is_empty()).then(|| WindowInfo { rect: r.offset(-vs.x, -vs.y), hwnd: w as isize, title, parts: Vec::new() })
        })
        .collect();
    let monitors = win::monitors()
        .into_iter()
        .map(|m| Monitor { rect: m.rect.offset(-vs.x, -vs.y), work: m.work.offset(-vs.x, -vs.y), scale: m.scale })
        .collect();
    let image = grab_rect(vs)?;
    Some(Snapshot { image, origin: (vs.x, vs.y), windows, monitors })
}

/// Grabs an absolute screen rectangle (physical pixels).
pub fn grab_rect(r: IRect) -> Option<RgbaImage> {
    let r = r.intersect(&win::virtual_screen());
    if r.is_empty() {
        return None;
    }
    let got = if win::wayland() { grab_wayland(r) } else { win::x::grab_screen(r) };
    match got {
        Ok(img) => Some(img),
        Err(e) => {
            // empty: the user said no to the desktop's question
            if e.is_empty() {
                return None;
            }
            crate::config::log::error(format!("screenshot: {e}"));
            win::message_box(crate::i18n::l("снимок не получился", "the screenshot failed"), &e);
            None
        }
    }
}

/// The whole desktop from the compositor, cut to `r`.
fn grab_wayland(r: IRect) -> Result<RgbaImage, String> {
    let vs = win::virtual_screen();
    let img = whole_desktop()?;
    // the compositor may count in its own pixels
    let img = if (img.width() as i32, img.height() as i32) == (vs.w, vs.h) {
        img
    } else {
        image::imageops::resize(&img, vs.w as u32, vs.h as u32, image::imageops::FilterType::CatmullRom)
    };
    Ok(image::imageops::crop_imm(&img, (r.x - vs.x) as u32, (r.y - vs.y) as u32, r.w as u32, r.h as u32).to_image())
}

fn whole_desktop() -> Result<RgbaImage, String> {
    // wlroots' desktops (sway, hyprland…): grim answers at once, no questions
    let d = win::desktop();
    let gnome_or_kde = d.contains("gnome") || d.contains("kde");
    if !gnome_or_kde
        && let Some(grim) = win::tool("grim")
        && let Ok(o) = std::process::Command::new(grim).args(["-t", "png", "-l", "0", "-"]).output()
        && o.status.success()
        && let Ok(img) = image::load_from_memory(&o.stdout)
    {
        return Ok(img.to_rgba8());
    }
    let path = win::portal::screenshot()?;
    let img = image::open(&path).map_err(|e| e.to_string())?.to_rgba8();
    // the portal leaves its file among the user's pictures
    let _ = std::fs::remove_file(&path);
    Ok(img)
}

/// Bounds of the window in front.
pub fn foreground_window_rect() -> Option<IRect> {
    if win::wayland() {
        win::message_box(
            crate::i18n::l("снимок окна", "capturing a window"),
            crate::i18n::l("в сессии wayland программам не видно, какое окно в фокусе. выдели его как область.", "in a wayland session programs can't tell which window is in front. select it as an area."),
        );
        return None;
    }
    let rect = win::window_bounds(win::x::active()?)?.intersect(&win::virtual_screen());
    (!rect.is_empty()).then_some(rect)
}
