//! The desktop portal (org.freedesktop.portal.*): what a Wayland session
//! lets a program do only through the desktop: pictures of the screen, the
//! screen's video stream, global shortcuts. Each asks the user the first time.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::Duration;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

const DEST: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";

type Options<'a> = HashMap<&'a str, Value<'a>>;
type Results = HashMap<String, OwnedValue>;

fn token() -> String {
    static N: AtomicU32 = AtomicU32::new(0);
    format!("blinker{}_{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed))
}

fn say(e: zbus::Error) -> String {
    format!("{}: {e}", crate::i18n::l("портал рабочего стола", "the desktop portal"))
}

/// One portal request: `call` makes it with the token given, the answer
/// comes as a signal once the user has decided. An empty error: refused.
fn request(c: &Connection, call: impl FnOnce(&str) -> zbus::Result<OwnedObjectPath>) -> Result<Results, String> {
    let token = token();
    let me = c.unique_name().map(|n| n.as_str().trim_start_matches(':').replace('.', "_")).unwrap_or_default();
    let path = format!("{PATH}/request/{me}/{token}");
    // listening before asking: the answer may come first
    let p = Proxy::new(c, DEST, path, "org.freedesktop.portal.Request").map_err(say)?;
    let mut answers = p.receive_signal("Response").map_err(say)?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(answers.next().map(|m| m.body().deserialize::<(u32, Results)>()));
    });
    call(&token).map_err(say)?;
    match rx.recv_timeout(Duration::from_secs(120)) {
        Ok(Some(Ok((0, r)))) => Ok(r),
        Ok(Some(Ok((1, _)))) => Err(String::new()),
        Ok(Some(Err(e))) => Err(say(e)),
        _ => Err(crate::i18n::l("рабочий стол не ответил", "the desktop didn't answer").into()),
    }
}

fn string(r: &Results, key: &str) -> Option<String> {
    r.get(key).and_then(|v| <&str>::try_from(v).ok()).map(str::to_string)
}

/// A picture of the whole desktop: the file the portal wrote.
pub fn screenshot() -> Result<PathBuf, String> {
    let c = Connection::session().map_err(say)?;
    let p = Proxy::new(&c, DEST, PATH, "org.freedesktop.portal.Screenshot").map_err(say)?;
    let r = request(&c, |t| {
        let o = Options::from([("handle_token", Value::from(t)), ("interactive", Value::from(false))]);
        p.call("Screenshot", &("", o))
    })?;
    let uri = string(&r, "uri").ok_or("no picture")?;
    Ok(from_uri(&uri))
}

/// The path of a file:// address.
fn from_uri(uri: &str) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    let b = uri.strip_prefix("file://").unwrap_or(uri).as_bytes();
    let hex = |i: usize| b.get(i).and_then(|c| (*c as char).to_digit(16));
    let (mut out, mut i) = (Vec::with_capacity(b.len()), 0);
    while i < b.len() {
        match (b[i], hex(i + 1), hex(i + 2)) {
            (b'%', Some(h), Some(l)) => {
                out.push((h * 16 + l) as u8);
                i += 3;
            }
            (c, ..) => {
                out.push(c);
                i += 1;
            }
        }
    }
    PathBuf::from(std::ffi::OsString::from_vec(out))
}

/// The file manager's window with the file selected.
pub fn show_in_folder(uri: &str) -> Result<(), String> {
    let c = Connection::session().map_err(|e| e.to_string())?;
    let p = Proxy::new(&c, "org.freedesktop.FileManager1", "/org/freedesktop/FileManager1", "org.freedesktop.FileManager1").map_err(|e| e.to_string())?;
    p.call::<_, _, ()>("ShowItems", &(vec![uri], "")).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Screen video

/// A monitor's video stream, while this lives.
pub struct Cast {
    /// Closing the connection ends the session.
    _conn: Connection,
    pub fd: OwnedFd,
    /// The stream in PipeWire.
    pub node: u32,
}

fn restore_file() -> PathBuf {
    crate::config::cache_dir().join("screencast-token")
}

fn session(c: &Connection, p: &Proxy<'_>) -> Result<OwnedObjectPath, String> {
    let r = request(c, |t| {
        let o = Options::from([("handle_token", Value::from(t)), ("session_handle_token", Value::from(t))]);
        p.call("CreateSession", &(o,))
    })?;
    let s = string(&r, "session_handle").ok_or("no session")?;
    ObjectPath::try_from(s).map(Into::into).map_err(|e| e.to_string())
}

/// Asks for a monitor's stream (the desktop asks which one, and remembers
/// the answer for the next time).
pub fn cast(cursor: bool) -> Result<Cast, String> {
    let c = Connection::session().map_err(say)?;
    let p = Proxy::new(&c, DEST, PATH, "org.freedesktop.portal.ScreenCast").map_err(say)?;
    let s = session(&c, &p)?;
    let before = std::fs::read_to_string(restore_file()).unwrap_or_default();
    request(&c, |t| {
        let mut o = Options::from([
            ("handle_token", Value::from(t)),
            // monitors only, one of them
            ("types", Value::from(1u32)),
            ("multiple", Value::from(false)),
            // drawn into the picture, or not there
            ("cursor_mode", Value::from(if cursor { 2u32 } else { 1 })),
            ("persist_mode", Value::from(2u32)),
        ]);
        if !before.trim().is_empty() {
            o.insert("restore_token", Value::from(before.trim()));
        }
        p.call("SelectSources", &(&s, o))
    })?;
    let r = request(&c, |t| p.call("Start", &(&s, "", Options::from([("handle_token", Value::from(t))]))))?;
    if let Some(t) = string(&r, "restore_token") {
        let _ = std::fs::create_dir_all(crate::config::cache_dir());
        let _ = std::fs::write(restore_file(), t);
    }
    let streams = r.get("streams").and_then(|v| v.try_clone().ok()).ok_or("no stream")?;
    let streams: Vec<(u32, Results)> = streams.try_into().map_err(|e: zbus::zvariant::Error| e.to_string())?;
    let node = streams.first().ok_or("no stream")?.0;
    let fd: zbus::zvariant::OwnedFd = p.call("OpenPipeWireRemote", &(&s, Options::new())).map_err(say)?;
    drop(p);
    Ok(Cast { _conn: c, fd: fd.into(), node })
}

// ---------------------------------------------------------------------------
// Global shortcuts

/// A connection the portal knows as blinker's (`blinker.desktop`): newer ones
/// give global shortcuts only to a program with a name, and one started from
/// a terminal has none otherwise.
fn registered() -> Result<Connection, String> {
    let mut tries = 0;
    loop {
        let c = Connection::session().map_err(say)?;
        let r = Proxy::new(&c, DEST, PATH, "org.freedesktop.host.portal.Registry").and_then(|p| p.call::<_, _, ()>("Register", &("blinker", Options::new())));
        match r {
            // the desktop entry was written a moment ago: not seen yet
            Err(zbus::Error::MethodError(name, what, _)) if name.starts_with("org.freedesktop.portal.Error") => {
                if tries == 3 {
                    crate::config::log::error(format!("the desktop portal doesn't take blinker's name: {}", what.unwrap_or_default()));
                    return Ok(c);
                }
                tries += 1;
                std::thread::sleep(Duration::from_secs(1));
            }
            // done, or a portal without it (before 1.20), which doesn't ask
            _ => return Ok(c),
        }
    }
}

/// Registers the shortcuts (id, what it does, "CTRL+SHIFT+s") with the
/// desktop, tells `bound` the ids it gave no key, and calls `on` with the id
/// of each one pressed. Blocks as long as `alive` says so; an error when the
/// desktop has no such thing (an empty one: the user said no).
pub fn shortcuts(list: &[(String, String, String)], alive: impl Fn() -> bool + Send + 'static, bound: impl FnOnce(Vec<String>), on: impl Fn(&str)) -> Result<(), String> {
    let c = registered()?;
    let p = Proxy::new(&c, DEST, PATH, "org.freedesktop.portal.GlobalShortcuts").map_err(say)?;
    let s = session(&c, &p)?;
    let pressed = p.receive_signal("Activated").map_err(say)?;
    let keys: Vec<(&str, Options)> = list
        .iter()
        .map(|(id, what, key)| (id.as_str(), Options::from([("description", Value::from(what.as_str())), ("preferred_trigger", Value::from(key.as_str()))])))
        .collect();
    let r = request(&c, |t| p.call("BindShortcuts", &(&s, keys, "", Options::from([("handle_token", Value::from(t))]))))?;
    let got: Option<Vec<(String, Results)>> = r.get("shortcuts").and_then(|v| v.try_clone().ok()).and_then(|v| v.try_into().ok());
    // no list in the answer: nothing known to be wrong
    bound(got.map_or_else(Vec::new, |got| {
        let has = |id: &str| got.iter().any(|(i, o)| i == id && string(o, "trigger_description").is_none_or(|t| !t.is_empty()));
        list.iter().map(|(id, ..)| id.clone()).filter(|id| !has(id)).collect()
    }));
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for m in pressed {
            let id = m.body().deserialize::<(OwnedObjectPath, String, u64, Results)>().map(|b| b.1);
            if let Ok(id) = id
                && tx.send(id).is_err()
            {
                return;
            }
        }
    });
    while alive() {
        match rx.recv_timeout(Duration::from_millis(300)) {
            Ok(id) => on(&id),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = Proxy::new(&c, DEST, s, "org.freedesktop.portal.Session").and_then(|p| p.call::<_, _, ()>("Close", &()));
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn uri_round_trip() {
        let p = std::path::Path::new("/tmp/снимок 100%.png");
        let u = crate::win::file_uri(p);
        assert!(u.is_ascii() && u.ends_with("100%25.png"), "{u}");
        assert_eq!(super::from_uri(&u), p);
    }
}
