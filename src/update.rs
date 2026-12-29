//! Updates. Is there a newer blinker? The latest release as blinker.cool
//! tells it (`/version.json`, written there by the release workflow; the
//! GitHub API when the site doesn't answer) against this build: asked when
//! the settings open (at most every 10 minutes) or on "check for updates",
//! the answer cached on disk. And installing it in one click: download,
//! check, swap the app, start again.

use eframe::egui;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const REPO_URL: &str = "https://github.com/justkiddingxd/blinker";
/// Where an update is downloaded (with the Mac guide).
pub const SITE_URL: &str = "https://blinker.cool";
const LATEST_API: &str = "https://api.github.com/repos/justkiddingxd/blinker/releases/latest";
/// The latest release with its files: {"version", "tag", "assets": {name: {"url", "size"}}}.
const SITE_VERSION: &str = "https://blinker.cool/version.json";
/// The settings ask again after this.
const SETTINGS_EVERY: Duration = Duration::from_secs(10 * 60);
/// GitHub allows 60 unauthenticated requests an hour: plenty, but no need to ask often.
const EVERY: Duration = Duration::from_secs(6 * 60 * 60);

/// This build's version.
pub fn current() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// "v1.2.10" -> [1, 2, 10] (anything after a number's digits is ignored).
fn parse(v: &str) -> Vec<u64> {
    v.trim()
        .trim_start_matches(['v', 'V'])
        .split('.')
        .map(|part| part.chars().take_while(char::is_ascii_digit).collect::<String>().parse().unwrap_or(0))
        .collect()
}

/// `tag` is a later version than this build.
fn is_newer(tag: &str) -> bool {
    let (a, b) = (parse(tag), parse(current()));
    let n = a.len().max(b.len());
    let pad = |mut v: Vec<u64>| {
        v.resize(n, 0);
        v
    };
    pad(a) > pad(b)
}

fn cache_path() -> std::path::PathBuf {
    crate::config::cache_dir().join("update-check")
}

/// (when it was asked, the latest release's tag)
fn cached() -> Option<(SystemTime, String)> {
    let text = std::fs::read_to_string(cache_path()).ok()?;
    let mut lines = text.lines();
    let secs: u64 = lines.next()?.trim().parse().ok()?;
    let tag = lines.next()?.trim().to_string();
    Some((UNIX_EPOCH + Duration::from_secs(secs), tag))
}

fn remember(tag: &str) {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let _ = std::fs::create_dir_all(crate::config::cache_dir());
    let _ = std::fs::write(cache_path(), format!("{secs}\n{tag}\n"));
}

/// The release file for this system.
#[cfg(target_os = "macos")]
const ASSET: &str = "Blinker-macos.zip";
#[cfg(windows)]
const ASSET: &str = "blinker.exe";
#[cfg(target_os = "linux")]
const ASSET: &str = "blinker-linux-x86_64.tar.gz";

struct Release {
    tag: String,
    /// (download address, size in bytes) of `ASSET`, when the release has it.
    asset: Option<(String, u64)>,
}

/// The latest release: from our site, or from GitHub when it doesn't answer.
fn fetch_release() -> Result<Release, String> {
    match fetch_site() {
        Ok(r) => Ok(r),
        Err(e) => {
            crate::config::log::error(format!("update check on the site: {e}, asking github"));
            fetch_github()
        }
    }
}

fn fetch_site() -> Result<Release, String> {
    let (status, body) = crate::upload::get(SITE_VERSION, &[("Cache-Control", "no-cache".to_string())])?;
    if status != 200 {
        return Err(format!("the site answered {status}"));
    }
    site_release(&body).ok_or_else(|| "no version in version.json".to_string())
}

/// version.json into a release (this system's file, when it has one).
fn site_release(body: &str) -> Option<Release> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let version = v.get("version").and_then(|x| x.as_str())?;
    let tag = v.get("tag").and_then(|x| x.as_str()).map(String::from).unwrap_or_else(|| format!("v{version}"));
    let asset = v.pointer(&format!("/assets/{ASSET}")).and_then(|a| {
        Some((a.get("url")?.as_str()?.to_string(), a.get("size")?.as_u64()?))
    });
    Some(Release { tag, asset })
}

/// The latest release, straight from GitHub.
fn fetch_github() -> Result<Release, String> {
    let headers = [("Accept", "application/vnd.github+json".to_string())];
    let (status, body) = crate::upload::get(LATEST_API, &headers)?;
    if status != 200 {
        return Err(format!("GitHub answered {status}"));
    }
    let tag = crate::upload::json_string(&body, "tag_name").ok_or_else(|| "no tag_name in the answer".to_string())?;
    Ok(Release { tag, asset: find_asset(&body, ASSET) })
}

/// (download address, size) of the asset `name` in a release's JSON:
/// {"name": "...", ... "size": N, ... "browser_download_url": "..."}.
fn find_asset(body: &str, name: &str) -> Option<(String, u64)> {
    let at = body.find(&format!("\"name\":\"{name}\"")).or_else(|| body.find(&format!("\"name\": \"{name}\"")))?;
    let rest = &body[at..];
    let url = crate::upload::json_string(rest, "browser_download_url")?;
    let i = rest.find("\"size\"")?;
    let digits: String = rest[i + 6..].chars().skip_while(|c| !c.is_ascii_digit()).take_while(char::is_ascii_digit).collect();
    Some((url, digits.parse().ok()?))
}

fn fetch() -> Result<String, String> {
    fetch_release().map(|r| r.tag)
}

fn newer(tag: &str) -> Option<String> {
    is_newer(tag).then(|| tag.trim_start_matches(['v', 'V']).to_string())
}

/// A newer version, when there is one. Filled from the cache right away and
/// refreshed in the background when the cache is older than 10 minutes
/// (call it again each time the settings are shown); `ctx` repaints then.
pub fn watch(ctx: &egui::Context, slot: &Arc<Mutex<Option<String>>>) {
    let cache = cached();
    if let Some((_, tag)) = &cache {
        *slot.lock().unwrap() = newer(tag);
    }
    let fresh = cache.is_some_and(|(at, _)| at.elapsed().is_ok_and(|age| age < SETTINGS_EVERY));
    if !fresh {
        let (slot, ctx) = (slot.clone(), ctx.clone());
        std::thread::spawn(move || match fetch() {
            Ok(tag) => {
                remember(&tag);
                *slot.lock().unwrap() = newer(&tag);
                ctx.request_repaint();
            }
            Err(e) => crate::config::log::error(format!("update check: {e}")),
        });
    }
}

/// "Check for updates": asks right away, whatever the cache says.
#[derive(Clone, Debug, PartialEq)]
pub enum Check {
    Asking,
    /// This is the latest version.
    Latest,
    Newer(String),
    Failed(String),
}

pub fn check_now(ctx: &egui::Context, slot: &Arc<Mutex<Option<String>>>) -> Arc<Mutex<Check>> {
    let state = Arc::new(Mutex::new(Check::Asking));
    let (st, slot, ctx) = (state.clone(), slot.clone(), ctx.clone());
    std::thread::spawn(move || {
        let r = match fetch() {
            Ok(tag) => {
                remember(&tag);
                let n = newer(&tag);
                *slot.lock().unwrap() = n.clone();
                n.map(Check::Newer).unwrap_or(Check::Latest)
            }
            Err(e) => Check::Failed(e),
        };
        *st.lock().unwrap() = r;
        ctx.request_repaint();
    });
    state
}

// ---------------------------------------------------------------------------
// Installing

#[derive(Clone, Debug, PartialEq)]
pub enum Stage {
    /// Bytes so far / in all.
    Downloading(u64, u64),
    Installing,
    /// Installed: the app starts again.
    Restarting,
    Failed(String),
}

/// One update being installed (the settings show its stage).
pub struct Install {
    pub stage: Mutex<Stage>,
}

impl Install {
    pub fn stage(&self) -> Stage {
        self.stage.lock().unwrap().clone()
    }
}

/// Downloads the latest release and puts it in place of this app, then
/// restarts blinker. Runs in the background; `ctx` repaints on progress.
pub fn install(ctx: &egui::Context) -> Arc<Install> {
    let job = Arc::new(Install { stage: Mutex::new(Stage::Downloading(0, 0)) });
    let (j, ctx) = (job.clone(), ctx.clone());
    std::thread::spawn(move || {
        let result = run_install(&j, &ctx);
        let stage = match result {
            Ok(()) => Stage::Restarting,
            Err(e) => {
                crate::config::log::error(format!("update: {e}"));
                Stage::Failed(e)
            }
        };
        let restart = stage == Stage::Restarting;
        *j.stage.lock().unwrap() = stage;
        ctx.request_repaint();
        if restart {
            restart_app();
        }
    });
    job
}

fn set(job: &Install, ctx: &egui::Context, stage: Stage) {
    *job.stage.lock().unwrap() = stage;
    ctx.request_repaint();
}

fn run_install(job: &Install, ctx: &egui::Context) -> Result<(), String> {
    install_files(fetch_release()?, |stage| set(job, ctx, stage))
}

/// What a needless install says: not a failure, nothing to do.
pub const LATEST: &str = "latest";

/// Downloads `release` and puts it in place of this app (not restarted yet).
fn install_files(release: Release, stage: impl Fn(Stage)) -> Result<(), String> {
    if !is_newer(&release.tag) {
        return Err(LATEST.into());
    }
    let (url, size) = release.asset.ok_or_else(|| lf!("в релизе нет файла {ASSET}", "the release has no {ASSET}"))?;
    let file = download_path()?;
    let _ = std::fs::remove_file(&file);
    download(&url, &file, size, |done| stage(Stage::Downloading(done, size)))?;
    stage(Stage::Installing);
    let r = put_in_place(&file);
    if r.is_err() {
        let _ = std::fs::remove_file(&file);
    }
    r
}

/// In the tray process, with `auto_update` on: a look for a new version a
/// minute after the start and every 6 hours; one that is found is put in
/// place in the background and blinker restarts (never during a recording).
pub fn auto(shared: std::sync::Arc<crate::runtime::Shared>) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(60));
        loop {
            if shared.config().auto_update {
                match fetch_release() {
                    Ok(release) => {
                        remember(&release.tag);
                        if is_newer(&release.tag) {
                            while shared.recording.load(std::sync::atomic::Ordering::SeqCst) {
                                std::thread::sleep(Duration::from_secs(30));
                            }
                            let tag = release.tag.clone();
                            match install_files(release, |_| {}) {
                                Ok(()) => {
                                    crate::config::log::error(format!("auto update: {tag} installed, restarting"));
                                    shared.quiet_restart.store(true, std::sync::atomic::Ordering::SeqCst);
                                    shared.push(crate::runtime::Command::Restart);
                                    return;
                                }
                                Err(e) => crate::config::log::error(format!("auto update: {e}")),
                            }
                        }
                    }
                    Err(e) => crate::config::log::error(format!("update check: {e}")),
                }
            }
            std::thread::sleep(EVERY);
        }
    });
}

/// `curl` ships with macOS and Windows 10+: follows GitHub's redirects, uses
/// the system's TLS and proxy. Progress comes from the file's size.
pub(crate) fn download(url: &str, dst: &Path, size: u64, progress: impl Fn(u64)) -> Result<(), String> {
    let mut cmd = std::process::Command::new(if cfg!(windows) { "curl.exe" } else if cfg!(target_os = "macos") { "/usr/bin/curl" } else { "curl" });
    cmd.args(["-fsSL", "--retry", "2", "--connect-timeout", "20", "-o"]).arg(dst).arg(url);
    cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd.spawn().map_err(|e| format!("curl: {e}"))?;
    let status = loop {
        if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
            break st;
        }
        progress(std::fs::metadata(dst).map(|m| m.len()).unwrap_or(0));
        std::thread::sleep(Duration::from_millis(100));
    };
    if !status.success() {
        let mut err = String::new();
        if let Some(mut e) = child.stderr.take() {
            let _ = std::io::Read::read_to_string(&mut e, &mut err);
        }
        return Err(lf!("не скачалось: {}", "the download failed: {}", err.trim()));
    }
    let got = std::fs::metadata(dst).map(|m| m.len()).unwrap_or(0);
    if size > 0 && got != size {
        return Err(lf!("скачалось не целиком ({got} из {size} байт)", "the download is incomplete ({got} of {size} bytes)"));
    }
    progress(got);
    Ok(())
}

/// The app bundle this process runs from (…/Blinker.app).
#[cfg(target_os = "macos")]
fn bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let app = exe.parent()?.parent()?.parent()?.to_path_buf();
    (app.extension().is_some_and(|e| e == "app")).then_some(app)
}

#[cfg(not(windows))]
fn download_path() -> Result<PathBuf, String> {
    let dir = crate::config::cache_dir().join("update");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir.join(ASSET))
}

/// Windows: next to the running exe (the swap is a rename on one volume).
#[cfg(windows)]
fn download_path() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    Ok(exe.with_extension("exe.new"))
}

#[cfg(not(windows))]
fn sh(cmd: &str, args: &[&std::ffi::OsStr]) -> Result<String, String> {
    let out = std::process::Command::new(cmd).args(args).output().map_err(|e| format!("{cmd}: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    if out.status.success() { Ok(text) } else { Err(format!("{cmd}: {}", text.trim())) }
}

/// The code signing requirement of an app ("identifier … and certificate leaf = …").
#[cfg(target_os = "macos")]
fn requirement(app: &Path) -> Option<String> {
    let text = sh("/usr/bin/codesign", &["-d".as_ref(), "-r-".as_ref(), app.as_os_str()]).ok()?;
    text.lines().find_map(|l| l.strip_prefix("designated => ").map(str::to_string))
}

/// Unpacks the new app next to the running one, checks it is signed by the
/// same certificate, then swaps the two (rolled back if the swap fails).
#[cfg(target_os = "macos")]
fn put_in_place(zip: &Path) -> Result<(), String> {
    let app = bundle().ok_or_else(|| crate::i18n::l("blinker запущен не из Blinker.app", "blinker doesn't run from Blinker.app").to_string())?;
    replace_app(&app, zip)
}

#[cfg(target_os = "macos")]
fn replace_app(app: &Path, zip: &Path) -> Result<(), String> {
    let app = app.to_path_buf();
    if app.to_string_lossy().contains("/AppTranslocation/") {
        return Err(crate::i18n::l(
            "перенеси Blinker в «Программы» и запусти оттуда: из «Загрузок» macOS не даёт его заменить",
            "move Blinker to Applications and open it from there: macOS doesn't let it be replaced in Downloads",
        )
        .into());
    }
    let parent = app.parent().ok_or("no parent folder")?;
    let work = parent.join(format!(".blinker-update-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).map_err(|e| lf!("нет прав на папку {}: {e}", "no access to {}: {e}", parent.display()))?;
    let r = swap_in(&app, zip, &work);
    if r.is_err() {
        let _ = std::fs::remove_dir_all(&work);
    }
    r
}

/// The new app from `zip` into `work`, checked, then in place of `app`.
#[cfg(target_os = "macos")]
fn swap_in(app: &Path, zip: &Path, work: &Path) -> Result<(), String> {
    let unpacked = work.join("new");
    sh("/usr/bin/ditto", &["-x".as_ref(), "-k".as_ref(), zip.as_os_str(), unpacked.as_os_str()])?;
    let new_app = unpacked.join("Blinker.app");
    if !new_app.is_dir() {
        return Err(crate::i18n::l("в архиве нет Blinker.app", "Blinker.app is not in the archive").into());
    }
    sh("/usr/bin/codesign", &["--verify".as_ref(), "--strict".as_ref(), new_app.as_os_str()])?;
    // signed with a certificate: the update must carry the same one
    if let Some(mine) = requirement(app).filter(|r| r.contains("certificate"))
        && requirement(&new_app).as_deref() != Some(mine.as_str())
    {
        return Err(crate::i18n::l("у обновления другая подпись: не ставлю", "the update is signed differently: not installing").into());
    }
    let old = work.join("old.app");
    std::fs::rename(app, &old).map_err(|e| lf!("не заменить {}: {e}", "can't replace {}: {e}", app.display()))?;
    if let Err(e) = std::fs::rename(&new_app, app) {
        let _ = std::fs::rename(&old, app);
        return Err(lf!("не заменить {}: {e}", "can't replace {}: {e}", app.display()));
    }
    // the running processes still use the old copy: it is deleted next start
    let _ = std::fs::remove_file(zip);
    Ok(())
}

/// Renames the running exe away (Windows allows that) and puts the new one
/// in its place.
#[cfg(windows)]
fn put_in_place(new: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let old = exe.with_extension("exe.old");
    let _ = std::fs::remove_file(&old);
    std::fs::rename(&exe, &old).map_err(|e| lf!("не заменить {}: {e}", "can't replace {}: {e}", exe.display()))?;
    if let Err(e) = std::fs::rename(new, &exe) {
        let _ = std::fs::rename(&old, &exe);
        return Err(lf!("не заменить {}: {e}", "can't replace {}: {e}", exe.display()));
    }
    Ok(())
}

/// The program out of the archive, checked to run, then in place of the one
/// running (which goes on from its old file).
#[cfg(target_os = "linux")]
fn put_in_place(archive: &Path) -> Result<(), String> {
    let exe = crate::win::exe();
    let dir = archive.parent().ok_or("no folder")?.join("new");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    sh("tar", &["-xzf".as_ref(), archive.as_os_str(), "-C".as_ref(), dir.as_os_str(), "--strip-components=1".as_ref()])?;
    let new = dir.join("blinker");
    if !new.is_file() {
        return Err(crate::i18n::l("в архиве нет blinker", "blinker is not in the archive").into());
    }
    // next to the old one first: the swap itself is a rename, all or nothing
    let beside = exe.with_extension("new");
    let e = |e: std::io::Error| lf!("не заменить {}: {e}", "can't replace {}: {e}", exe.display());
    std::fs::copy(&new, &beside).map_err(e)?;
    std::fs::rename(&beside, &exe).map_err(|x| {
        let _ = std::fs::remove_file(&beside);
        e(x)
    })?;
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_file(archive);
    Ok(())
}

/// Leftovers of an update: the old copy of the app.
pub fn clean_up() {
    #[cfg(target_os = "macos")]
    if let Some(parent) = bundle().as_deref().and_then(Path::parent) {
        for e in std::fs::read_dir(parent).into_iter().flatten().flatten() {
            if e.file_name().to_string_lossy().starts_with(".blinker-update-") {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
    #[cfg(windows)]
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::fs::remove_file(exe.with_extension("exe.old"));
        let _ = std::fs::remove_file(exe.with_extension("exe.new"));
    }
}

/// Asks the tray to quit and start again (or starts the new app itself when
/// there is no tray), then leaves: this process runs the old copy.
fn restart_app() {
    if crate::win::window_class_exists("BlinkerShell") {
        crate::win::post_to_window_class("BlinkerShell", crate::runtime::WM_RESTART);
    } else {
        relaunch(false);
    }
    std::thread::sleep(Duration::from_millis(300));
    std::process::exit(0);
}

/// Starts blinker again from its (new) files; it waits for this instance to
/// end. `quiet`: just the tray, no window and nothing brought forward.
pub fn relaunch(quiet: bool) {
    let args: &[&str] = if quiet { &["--relaunch", "--background"] } else { &["--relaunch"] };
    #[cfg(target_os = "macos")]
    if let Some(app) = bundle() {
        // -g: the app isn't activated (that would pull a full-screen app off its space)
        let _ = std::process::Command::new("/usr/bin/open").arg("-n").args(quiet.then_some("-g")).arg(&app).arg("--args").args(args).spawn();
        return;
    }
    #[cfg(target_os = "linux")]
    let exe = Ok::<_, std::io::Error>(crate::win::exe());
    #[cfg(not(target_os = "linux"))]
    let exe = std::env::current_exe();
    if let Ok(exe) = exe {
        let _ = std::process::Command::new(exe).args(args).spawn();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn site_file() {
        let body = r#"{"version":"9.1.0","tag":"v9.1.0","assets":{"Blinker-macos.zip":{"url":"https://x/m.zip","size":12},"blinker.exe":{"url":"https://x/b.exe","size":34},"blinker-linux-x86_64.tar.gz":{"url":"https://x/l.gz","size":56}}}"#;
        let r = super::site_release(body).unwrap();
        assert_eq!(r.tag, "v9.1.0");
        let (url, size) = r.asset.unwrap();
        assert!(url.starts_with("https://x/") && size > 0);
        assert!(super::site_release("{}").is_none());
    }

    #[test]
    fn versions() {
        use super::parse;
        assert_eq!(parse("v1.2.10"), vec![1, 2, 10]);
        assert_eq!(parse("0.3.0-beta"), vec![0, 3, 0]);
        let newer = |a: &str, b: &str| {
            let (x, y) = (parse(a), parse(b));
            let n = x.len().max(y.len());
            let (mut x, mut y) = (x, y);
            x.resize(n, 0);
            y.resize(n, 0);
            x > y
        };
        assert!(newer("v0.2.0", "0.1.9"));
        assert!(newer("v0.1.10", "0.1.9"));
        assert!(!newer("v0.1.0", "0.1.0"));
        assert!(!newer("v0.1", "0.1.0"));
        assert!(newer("1.0", "0.9.9"));
    }

    /// Asks GitHub for real: `BLINKER_TEST_UPDATE=1`.
    #[test]
    fn live() {
        if std::env::var("BLINKER_TEST_UPDATE").is_err() {
            return;
        }
        let tag = super::fetch().expect("fetch");
        eprintln!("latest release: {tag}, this build {}, newer: {}", super::current(), super::is_newer(&tag));
    }

    /// The real v0.1.0 release: finds blinker.exe and downloads it.
    /// `BLINKER_TEST_DOWNLOAD` = a folder.
    #[test]
    fn release_asset_and_download() {
        let Ok(dir) = std::env::var("BLINKER_TEST_DOWNLOAD") else { return };
        let (status, body) = crate::upload::get(super::LATEST_API, &[]).unwrap();
        assert_eq!(status, 200);
        let (url, size) = super::find_asset(&body, "blinker.exe").expect("asset");
        eprintln!("{url} {size} bytes");
        let dst = std::path::Path::new(&dir).join("blinker.exe");
        let seen = std::sync::atomic::AtomicU64::new(0);
        super::download(&url, &dst, size, |n| seen.store(n, std::sync::atomic::Ordering::Relaxed)).unwrap();
        assert_eq!(std::fs::metadata(&dst).unwrap().len(), size);
        assert!(super::find_asset(&body, "nothing.zip").is_none());
    }

    /// Swaps a copy of Blinker.app for a zipped build: `BLINKER_TEST_SWAP` =
    /// a folder with current/Blinker.app, new.zip (same signature) and adhoc.zip.
    #[cfg(target_os = "macos")]
    #[test]
    fn swap_app() {
        let Ok(dir) = std::env::var("BLINKER_TEST_SWAP") else { return };
        let dir = std::path::PathBuf::from(dir);
        let app = dir.join("current/Blinker.app");
        let before = std::fs::metadata(app.join("Contents/MacOS/blinker")).unwrap().modified().unwrap();
        // signed by another hand: refused, the app stays
        let e = super::replace_app(&app, &dir.join("adhoc.zip")).unwrap_err();
        eprintln!("ad hoc update: {e}");
        assert!(app.join("Contents/Info.plist").is_file());
        super::replace_app(&app, &dir.join("new.zip")).expect("swap");
        let after = std::fs::metadata(app.join("Contents/MacOS/blinker")).unwrap().modified().unwrap();
        assert_ne!(before, after, "the app was not replaced");
        assert_eq!(super::requirement(&app).unwrap_or_default().contains("certificate"), true);
    }
}
