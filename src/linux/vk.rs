//! Windows virtual-key codes (blinker's portable key ids, see `hotkey`) and
//! their X11 keysyms. A key is looked up by what it types in any of the
//! layouts; with no Latin layout at all, by its place on a US keyboard.

#![allow(dead_code)]

pub const VK_BACK: u16 = 0x08;
pub const VK_TAB: u16 = 0x09;
pub const VK_RETURN: u16 = 0x0D;
pub const VK_SHIFT: u16 = 0x10;
pub const VK_CONTROL: u16 = 0x11;
pub const VK_MENU: u16 = 0x12;
pub const VK_PAUSE: u16 = 0x13;
pub const VK_ESCAPE: u16 = 0x1B;
pub const VK_SPACE: u16 = 0x20;
pub const VK_PRIOR: u16 = 0x21;
pub const VK_NEXT: u16 = 0x22;
pub const VK_END: u16 = 0x23;
pub const VK_HOME: u16 = 0x24;
pub const VK_LEFT: u16 = 0x25;
pub const VK_UP: u16 = 0x26;
pub const VK_RIGHT: u16 = 0x27;
pub const VK_DOWN: u16 = 0x28;
pub const VK_SNAPSHOT: u16 = 0x2C;
pub const VK_INSERT: u16 = 0x2D;
pub const VK_DELETE: u16 = 0x2E;
pub const VK_LWIN: u16 = 0x5B;
pub const VK_RWIN: u16 = 0x5C;
pub const VK_NUMPAD0: u16 = 0x60;
pub const VK_NUMPAD9: u16 = 0x69;
pub const VK_F1: u16 = 0x70;
pub const VK_F24: u16 = 0x87;
pub const VK_SCROLL: u16 = 0x91;
pub const VK_LSHIFT: u16 = 0xA0;
pub const VK_RSHIFT: u16 = 0xA1;
pub const VK_LCONTROL: u16 = 0xA2;
pub const VK_RCONTROL: u16 = 0xA3;
pub const VK_LMENU: u16 = 0xA4;
pub const VK_RMENU: u16 = 0xA5;
pub const VK_OEM_1: u16 = 0xBA;
pub const VK_OEM_PLUS: u16 = 0xBB;
pub const VK_OEM_COMMA: u16 = 0xBC;
pub const VK_OEM_MINUS: u16 = 0xBD;
pub const VK_OEM_PERIOD: u16 = 0xBE;
pub const VK_OEM_2: u16 = 0xBF;
pub const VK_OEM_3: u16 = 0xC0;
pub const VK_OEM_4: u16 = 0xDB;
pub const VK_OEM_5: u16 = 0xDC;
pub const VK_OEM_6: u16 = 0xDD;
pub const VK_OEM_7: u16 = 0xDE;

pub const MOD_ALT: u32 = 0x1;
pub const MOD_CONTROL: u32 = 0x2;
pub const MOD_SHIFT: u32 = 0x4;
/// The Super key.
pub const MOD_WIN: u32 = 0x8;

/// (virtual key, keysym) of the keys without a formula.
const NAMED: &[(u16, u32)] = &[
    (VK_BACK, 0xFF08),
    (VK_TAB, 0xFF09),
    (VK_RETURN, 0xFF0D),
    (VK_PAUSE, 0xFF13),
    (VK_SCROLL, 0xFF14),
    (VK_ESCAPE, 0xFF1B),
    (VK_SPACE, 0x20),
    (VK_PRIOR, 0xFF55),
    (VK_NEXT, 0xFF56),
    (VK_END, 0xFF57),
    (VK_HOME, 0xFF50),
    (VK_LEFT, 0xFF51),
    (VK_UP, 0xFF52),
    (VK_RIGHT, 0xFF53),
    (VK_DOWN, 0xFF54),
    (VK_SNAPSHOT, 0xFF61),
    (VK_INSERT, 0xFF63),
    (VK_DELETE, 0xFFFF),
    (VK_SHIFT, 0xFFE1),
    (VK_CONTROL, 0xFFE3),
    (VK_MENU, 0xFFE9),
    (VK_LSHIFT, 0xFFE1),
    (VK_RSHIFT, 0xFFE2),
    (VK_LCONTROL, 0xFFE3),
    (VK_RCONTROL, 0xFFE4),
    (VK_LMENU, 0xFFE9),
    (VK_RMENU, 0xFFEA),
    (VK_LWIN, 0xFFEB),
    (VK_RWIN, 0xFFEC),
    (VK_OEM_1, b';' as u32),
    (VK_OEM_PLUS, b'=' as u32),
    (VK_OEM_COMMA, b',' as u32),
    (VK_OEM_MINUS, b'-' as u32),
    (VK_OEM_PERIOD, b'.' as u32),
    (VK_OEM_2, b'/' as u32),
    (VK_OEM_3, b'`' as u32),
    (VK_OEM_4, b'[' as u32),
    (VK_OEM_5, b'\\' as u32),
    (VK_OEM_6, b']' as u32),
    (VK_OEM_7, b'\'' as u32),
];

/// The keysym of a virtual key.
pub fn keysym(vk: u32) -> Option<u32> {
    match vk {
        0x30..=0x39 => Some(vk),
        0x41..=0x5A => Some(vk + 0x20),
        v if (VK_F1 as u32..=VK_F24 as u32).contains(&v) => Some(0xFFBE + v - VK_F1 as u32),
        v if (VK_NUMPAD0 as u32..=VK_NUMPAD9 as u32).contains(&v) => Some(0xFFB0 + v - VK_NUMPAD0 as u32),
        v => NAMED.iter().find(|(k, _)| *k as u32 == v).map(|(_, s)| *s),
    }
}

/// X keycodes (evdev + 8) of the letter, digit and punctuation keys in rows.
const ROWS: &[(u8, &[u8])] = &[(10, b"1234567890-="), (24, b"qwertyuiop[]"), (38, b"asdfghjkl;'`"), (51, b"\\zxcvbnm,./")];

/// The keyboard's keysyms: `per` of them for every keycode from `first` on.
#[derive(Clone, Default)]
pub struct Keymap {
    pub first: u8,
    pub per: usize,
    pub syms: Vec<u32>,
}

impl Keymap {
    /// The keycode that types `vk`'s character (in any layout).
    pub fn code(&self, vk: u32) -> Option<u8> {
        let sym = keysym(vk)?;
        let per = self.per.max(1);
        // the plain level of the first layout before anything else
        let found = (0..per).find_map(|level| self.syms.chunks_exact(per).position(|k| k[level] == sym));
        if let Some(i) = found {
            return u8::try_from(self.first as usize + i).ok();
        }
        let c = u8::try_from(sym).ok()?;
        ROWS.iter().find_map(|(at, row)| row.iter().position(|k| *k == c).map(|i| at + i as u8))
    }

    /// The virtual key of a keycode.
    pub fn vk(&self, code: u8) -> Option<u32> {
        (1u32..=0xFE).find(|vk| keysym(*vk).is_some() && self.code(*vk) == Some(code))
    }
}

/// X modifier mask of MOD_* flags.
pub fn x_mods(mods: u32) -> u16 {
    let mut m = 0;
    for (flag, mask) in [(MOD_SHIFT, 1u16), (MOD_CONTROL, 4), (MOD_ALT, 8), (MOD_WIN, 64)] {
        if mods & flag != 0 {
            m |= mask;
        }
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_in_any_layout() {
        // keycode 24 types q / й, 25 only ц (no Latin layout for it)
        let map = Keymap { first: 24, per: 4, syms: vec![0x71, 0x51, 0x6CA, 0x6EA, 0x6C3, 0x6E3, 0, 0] };
        assert_eq!(map.code(b'Q' as u32), Some(24));
        assert_eq!(map.code(b'W' as u32), Some(25));
        assert_eq!(map.vk(24), Some(b'Q' as u32));
        assert_eq!(x_mods(MOD_CONTROL | MOD_SHIFT), 5);
    }
}
