//! The user's keys as GNOME's own custom shortcuts: before GNOME 48 its
//! portal gives programs no global ones. Each runs `blinker --capture` and
//! the like; they are there while blinker runs. The desktop's own shortcuts
//! aren't touched.

use std::collections::HashSet;
use std::process::Command;

const KEYS: &str = "org.gnome.settings-daemon.plugins.media-keys";
const PLACE: &str = "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/blinker-";

/// One shortcut: the action's name, what it does, "CTRL+SHIFT+s", the
/// setting it comes from.
pub struct Key {
    pub action: &'static str,
    pub what: String,
    pub key: String,
    pub binding: String,
}

fn gsettings(args: &[&str]) -> Result<String, String> {
    let o = Command::new("gsettings").args(args).output().map_err(|e| format!("gsettings: {e}"))?;
    if o.status.success() { Ok(String::from_utf8_lossy(&o.stdout).into_owned()) } else { Err(format!("gsettings: {}", String::from_utf8_lossy(&o.stderr).trim())) }
}

pub fn here() -> bool {
    super::desktop().contains("gnome") && super::tool("gsettings").is_some()
}

/// The strings of a list as gsettings prints it: ['a', 'b'].
fn strings(text: &str) -> Vec<String> {
    text.split('\'').skip(1).step_by(2).map(str::to_string).collect()
}

fn list(l: &[String]) -> String {
    if l.is_empty() { "@as []".into() } else { format!("[{}]", l.iter().map(|s| quote(s)).collect::<Vec<_>>().join(", ")) }
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// "CTRL+SHIFT+s" → "<Control><Shift>s".
fn accelerator(key: &str) -> String {
    key.replace("CTRL+", "<Control>").replace("ALT+", "<Alt>").replace("SHIFT+", "<Shift>").replace("LOGO+", "<Super>")
}

/// The same combination written the same way: modifiers in order, in lower case.
fn plain(accel: &str) -> String {
    let mut a = accel.to_lowercase().replace("<primary>", "<control>").replace("<ctrl>", "<control>").replace("<mod4>", "<super>");
    let mut out = String::new();
    for m in ["<control>", "<alt>", "<shift>", "<super>"] {
        if a.contains(m) {
            a = a.replace(m, "");
            out += m;
        }
    }
    out + &a
}

/// What the desktop itself has on keys.
fn desktops_own() -> HashSet<String> {
    let mut all = HashSet::new();
    for schema in ["org.gnome.shell.keybindings", "org.gnome.desktop.wm.keybindings", "org.gnome.mutter.keybindings", KEYS] {
        if let Ok(text) = gsettings(&["list-recursively", schema]) {
            all.extend(strings(&text).iter().map(|s| plain(s)));
        }
    }
    all
}

/// The custom shortcuts that aren't blinker's, and whether any of its are there.
fn others() -> Result<(Vec<String>, bool), String> {
    let all = strings(&gsettings(&["get", KEYS, "custom-keybindings"])?);
    let count = all.len();
    let rest: Vec<String> = all.into_iter().filter(|p| !p.starts_with(PLACE)).collect();
    let ours = rest.len() != count;
    Ok((rest, ours))
}

/// Puts the shortcuts into the desktop's settings in place of the ones
/// before. The settings' bindings the desktop has on something else.
pub fn set(keys: &[Key]) -> Result<HashSet<String>, String> {
    let (mut paths, _) = others()?;
    let own = desktops_own();
    let exe = super::launcher().to_string_lossy().replace('\'', "'\\''");
    let mut bad = HashSet::new();
    for (i, k) in keys.iter().enumerate() {
        let accel = accelerator(&k.key);
        if own.contains(&plain(&accel)) {
            bad.insert(k.binding.clone());
            continue;
        }
        let path = format!("{PLACE}{}-{i}/", k.action);
        let schema = format!("{KEYS}.custom-keybinding:{path}");
        gsettings(&["set", &schema, "name", &quote(&k.what)])?;
        gsettings(&["set", &schema, "command", &quote(&format!("'{exe}' --{}", k.action))])?;
        gsettings(&["set", &schema, "binding", &quote(&accel)])?;
        paths.push(path);
    }
    gsettings(&["set", KEYS, "custom-keybindings", &list(&paths)])?;
    Ok(bad)
}

/// Takes them out again.
pub fn clear() {
    if let Ok((rest, true)) = others() {
        let _ = gsettings(&["set", KEYS, "custom-keybindings", &list(&rest)]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_and_accelerators() {
        assert_eq!(strings("@as []\n"), Vec::<String>::new());
        let l = strings("['/a/', '/b/']\n");
        assert_eq!(l, ["/a/", "/b/"]);
        assert_eq!(list(&l), "['/a/', '/b/']");
        assert_eq!(list(&[]), "@as []");
        assert_eq!(accelerator("CTRL+SHIFT+Print"), "<Control><Shift>Print");
        assert_eq!(plain("<Shift><Primary>Print"), plain("<Control><Shift>Print"));
        assert_eq!(plain("Print"), "print");
    }
}
