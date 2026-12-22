//! Key combinations: reading them from text, writing them back, and listening for a new one.
use windows::Win32::UI::Input::KeyboardAndMouse::*;

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Hotkey {
    pub mods: HOT_KEY_MODIFIERS,
    pub vk: u32,
}

const MODS: [(&str, HOT_KEY_MODIFIERS, &[VIRTUAL_KEY]); 4] = [
    ("Ctrl", MOD_CONTROL, &[VK_CONTROL]),
    ("Alt", MOD_ALT, &[VK_MENU]),
    ("Shift", MOD_SHIFT, &[VK_SHIFT]),
    ("Win", MOD_WIN, &[VK_LWIN, VK_RWIN]),
];
const SPECIAL: [(&str, VIRTUAL_KEY); 8] = [
    ("Insert", VK_INSERT),
    ("Delete", VK_DELETE),
    ("Home", VK_HOME),
    ("End", VK_END),
    ("PageUp", VK_PRIOR),
    ("PageDown", VK_NEXT),
    ("Pause", VK_PAUSE),
    ("PrintScreen", VK_SNAPSHOT),
];

/// Every key that can be used, with its name.
fn keys() -> impl Iterator<Item = (String, u32)> {
    let typing = (b'0'..=b'9').chain(b'A'..=b'Z').map(|c| ((c as char).to_string(), c as u32));
    let function = (1..=24).map(|n| (format!("F{n}"), VK_F1.0 as u32 + n - 1));
    let special = SPECIAL.iter().map(|(name, vk)| (name.to_string(), vk.0 as u32));
    typing.chain(function).chain(special)
}

fn mods_text(mods: HOT_KEY_MODIFIERS) -> String {
    MODS.iter().filter(|m| mods.contains(m.1)).map(|m| format!("{}+", m.0)).collect()
}

impl Hotkey {
    pub fn parse(s: &str) -> Option<Hotkey> {
        let mut mods = HOT_KEY_MODIFIERS(0);
        let mut key = None;
        for part in s.split('+').map(str::trim) {
            if let Some(m) = MODS.iter().find(|m| m.0.eq_ignore_ascii_case(part)) {
                mods |= m.1;
            } else {
                let (_, vk) = keys().find(|(name, _)| name.eq_ignore_ascii_case(part))?;
                if key.replace(vk).is_some() {
                    return None;
                }
            }
        }
        Some(Hotkey { mods, vk: key? })
    }

    /// Letters and digits need Ctrl, Alt or Win, or they could no longer be typed.
    fn blocks_typing(&self) -> bool {
        let letter_or_digit = matches!(self.vk, 0x30..=0x39 | 0x41..=0x5A);
        letter_or_digit && (self.mods & (MOD_CONTROL | MOD_ALT | MOD_WIN)).0 == 0
    }

    /// Whether Windows would let us have it right now.
    fn is_free(&self) -> bool {
        unsafe {
            let ok = RegisterHotKey(None, 1, self.mods | MOD_NOREPEAT, self.vk).is_ok();
            if ok {
                let _ = UnregisterHotKey(None, 1);
            }
            ok
        }
    }
}

impl std::fmt::Display for Hotkey {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let name = keys().find(|(_, vk)| *vk == self.vk).map(|(name, _)| name).unwrap_or_default();
        write!(f, "{}{name}", mods_text(self.mods))
    }
}

pub fn taken_message(key: &str) -> String {
    crate::tf!(
        "{} is already used by another program.",
        "{} já é usado por outro programa.",
        "{} ya lo usa otro programa.",
        key
    )
}

/// Listens for the next key combination. Reads the keyboard directly, because the GUI
/// toolkit doesn't report some keys (Win, PrintScreen) and turns others into commands.
pub struct Listener {
    held: HOT_KEY_MODIFIERS,
}

impl Listener {
    pub fn new() -> Self {
        for (_, vk) in keys() {
            unsafe { GetAsyncKeyState(vk as i32) }; // forget earlier presses
        }
        Listener { held: HOT_KEY_MODIFIERS(0) }
    }

    /// The modifiers being held, like "Ctrl+Alt+".
    pub fn held(&self) -> String {
        mods_text(self.held)
    }

    /// Call often. Returns the combination once a key is pressed, or why it can't be used.
    pub fn poll(&mut self) -> Option<Result<Hotkey, String>> {
        // Bit 15: down now. Bit 0: pressed since the last call.
        let state = |vk: u32| unsafe { GetAsyncKeyState(vk as i32) } as u16;
        let mut now = HOT_KEY_MODIFIERS(0);
        for (_, m, vks) in MODS {
            if vks.iter().any(|vk| state(vk.0 as u32) & 0x8000 != 0) {
                now |= m;
            }
        }
        let before = std::mem::replace(&mut self.held, now);
        let vk = keys().map(|(_, vk)| vk).filter(|vk| state(*vk) & 0x8001 != 0).last()?;
        // A very quick press may already be released again.
        let key = Hotkey { mods: if now.0 == 0 { before } else { now }, vk };
        Some(if key.blocks_typing() {
            Err(crate::tf!(
                "{} needs Ctrl, Alt or Win with it.",
                "{} precisa de Ctrl, Alt ou Win junto.",
                "{} necesita Ctrl, Alt o Win junto.",
                key
            ))
        } else if !key.is_free() {
            Err(taken_message(&key.to_string()))
        } else {
            Ok(key)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse() {
        let key = |mods, vk| Some(Hotkey { mods, vk });
        assert_eq!(Hotkey::parse("Ctrl+Alt+F10"), key(MOD_CONTROL | MOD_ALT, 0x79));
        assert_eq!(Hotkey::parse("shift + s"), key(MOD_SHIFT, 0x53));
        for bad in ["", "Ctrl", "A+B", "F25"] {
            assert_eq!(Hotkey::parse(bad), None);
        }
    }

    #[test]
    fn every_key_survives_text() {
        for (_, vk) in keys() {
            let key = Hotkey { mods: MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_WIN, vk };
            assert_eq!(Hotkey::parse(&key.to_string()), Some(key));
        }
    }

    #[test]
    fn typing_keys_need_a_modifier() {
        let blocks = |s| Hotkey::parse(s).unwrap().blocks_typing();
        assert!(blocks("A") && blocks("Shift+7"));
        assert!(!blocks("Alt+A") && !blocks("F9") && !blocks("Insert"));
    }
}
