//! Encoding to disk and clipboard.

use crate::config::{Config, ImageFormat, log};
use image::{ExtendedColorType, ImageEncoder, RgbaImage};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

static PENDING: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

pub fn new_path(cfg: &Config) -> PathBuf {
    let stamp = chrono::Local::now().format("%Y-%m-%d %H-%M-%S");
    let ext = cfg.format.extension();
    let dir = cfg.pics_dir();
    let mut path = dir.join(format!("blinker {stamp}.{ext}"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("blinker {stamp} ({n}).{ext}"));
        n += 1;
    }
    path
}

/// Encodes on a background thread. The path is final immediately; the flag
/// flips to true once the file is on disk.
pub fn save_async(img: Arc<RgbaImage>, cfg: &Config) -> (PathBuf, Arc<AtomicBool>) {
    let path = new_path(cfg);
    let (format, quality) = (cfg.format, cfg.jpeg_quality);
    let p = path.clone();
    let done = Arc::new(AtomicBool::new(false));
    let done2 = done.clone();
    let handle = std::thread::spawn(move || {
        if let Err(e) = write(&img, &p, format, quality) {
            log::error(format!("save failed: {e}"));
        }
        done2.store(true, Ordering::Release);
    });
    let mut pending = PENDING.lock().unwrap();
    pending.retain(|h| !h.is_finished());
    pending.push(handle);
    (path, done)
}

/// Blocks until background saves are done (called before exit).
pub fn wait_pending() {
    let handles: Vec<_> = std::mem::take(&mut *PENDING.lock().unwrap());
    for h in handles {
        let _ = h.join();
    }
}

pub fn write(img: &RgbaImage, path: &Path, format: ImageFormat, jpeg_quality: u8) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("partial");
    let file = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
    let mut w = BufWriter::new(file);
    let (width, height) = img.dimensions();
    // Screenshots are opaque: dropping alpha saves ~10-25% after compression.
    let opaque = img.pixels().all(|p| p.0[3] == 255);
    let rgb = || -> Vec<u8> { img.pixels().flat_map(|p| [p.0[0], p.0[1], p.0[2]]).collect() };
    let res = match format {
        ImageFormat::Png => {
            let enc = image::codecs::png::PngEncoder::new_with_quality(
                &mut w,
                image::codecs::png::CompressionType::Best,
                image::codecs::png::FilterType::Adaptive,
            );
            if opaque {
                enc.write_image(&rgb(), width, height, ExtendedColorType::Rgb8)
            } else {
                enc.write_image(img.as_raw(), width, height, ExtendedColorType::Rgba8)
            }
        }
        ImageFormat::Webp => {
            let enc = image::codecs::webp::WebPEncoder::new_lossless(&mut w);
            if opaque {
                enc.write_image(&rgb(), width, height, ExtendedColorType::Rgb8)
            } else {
                enc.write_image(img.as_raw(), width, height, ExtendedColorType::Rgba8)
            }
        }
        ImageFormat::Jpeg => {
            let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut w, jpeg_quality.clamp(30, 100));
            enc.write_image(&rgb(), width, height, ExtendedColorType::Rgb8)
        }
    };
    res.map_err(|e| e.to_string())?;
    drop(w);
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    crate::strip::file(path);
    Ok(())
}

/// The clipboard, for one thing to put there.
#[cfg(not(target_os = "linux"))]
fn clipboard<R>(f: impl FnOnce(&mut arboard::Clipboard) -> Result<R, arboard::Error>) -> Result<R, arboard::Error> {
    arboard::Clipboard::new().and_then(|mut c| f(&mut c))
}
#[cfg(target_os = "linux")]
use crate::win::clipboard;

/// Starts dragging the file out of `frame`'s window, `png` under the
/// pointer; false where that isn't there (Linux).
#[cfg(not(target_os = "linux"))]
pub fn drag_out(frame: &eframe::Frame, path: PathBuf, png: Vec<u8>) -> bool {
    drag::start_drag(frame, drag::DragItem::Files(vec![path]), drag::Image::Raw(png), |_, _| {}, drag::Options::default()).is_ok()
}
#[cfg(target_os = "linux")]
pub fn drag_out(_frame: &eframe::Frame, _path: PathBuf, _png: Vec<u8>) -> bool {
    false
}

/// Puts a file on the clipboard (paste into Explorer, Telegram, Discord...).
pub fn copy_file(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    if crate::win::copy_in_tray("file", |to| {
        use std::os::unix::ffi::OsStrExt;
        std::fs::write(to, path.as_os_str().as_bytes()).is_ok()
    }) {
        return true;
    }
    match clipboard(|c| c.set().file_list(&[path])) {
        Ok(()) => true,
        Err(e) => {
            log::error(format!("clipboard: {e}"));
            false
        }
    }
}

pub fn copy_image(img: &RgbaImage) -> bool {
    #[cfg(target_os = "linux")]
    if crate::win::copy_in_tray("image", |to| img.save_with_format(to, image::ImageFormat::Png).is_ok()) {
        return true;
    }
    let data = arboard::ImageData {
        width: img.width() as usize,
        height: img.height() as usize,
        bytes: std::borrow::Cow::Borrowed(img.as_raw()),
    };
    match clipboard(|c| c.set_image(data)) {
        Ok(()) => true,
        Err(e) => {
            log::error(format!("clipboard: {e}"));
            false
        }
    }
}

pub fn copy_text(text: &str) {
    #[cfg(target_os = "linux")]
    if crate::win::copy_in_tray("text", |to| std::fs::write(to, text).is_ok()) {
        return;
    }
    let _ = clipboard(|c| c.set_text(text.to_owned()));
}

pub fn load(path: &Path) -> Option<RgbaImage> {
    image::open(path).ok().map(|i| i.to_rgba8())
}
