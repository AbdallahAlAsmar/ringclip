//! Hotkey text parsing ("Alt+X", "Ctrl+Shift+S", "F9").
//!
//! The modifier bits match the Win32 `MOD_*` constants used by `RegisterHotKey`
//! so the UI crate can pass them through without another conversion.

use std::fmt;

/// Win32 `MOD_ALT`.
pub const MOD_ALT: u32 = 0x0001;
/// Win32 `MOD_CONTROL`.
pub const MOD_CONTROL: u32 = 0x0002;
/// Win32 `MOD_SHIFT`.
pub const MOD_SHIFT: u32 = 0x0004;
/// Win32 `MOD_WIN`.
pub const MOD_WIN: u32 = 0x0008;
/// Win32 `MOD_NOREPEAT` (auto-repeat suppression).
pub const MOD_NOREPEAT: u32 = 0x4000;

/// A parsed global hotkey.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Hotkey {
    /// Bit set of `MOD_ALT | MOD_CONTROL | MOD_SHIFT | MOD_WIN`.
    pub modifiers: u32,
    /// Virtual-key code (for example `0x58` for `X`).
    pub vk: u32,
}

impl Hotkey {
    /// Returns true when the key is a function key (F1..F24). Function keys
    /// are valid global hotkeys without a modifier.
    pub fn is_function_key(&self) -> bool {
        (0x70..=0x87).contains(&self.vk)
    }

    /// Human-readable form, for example `Alt+X` or `Ctrl+Shift+F9`.
    pub fn label(&self) -> String {
        let mut parts: Vec<&str> = Vec::new();
        if self.modifiers & MOD_CONTROL != 0 {
            parts.push("Ctrl");
        }
        if self.modifiers & MOD_ALT != 0 {
            parts.push("Alt");
        }
        if self.modifiers & MOD_SHIFT != 0 {
            parts.push("Shift");
        }
        if self.modifiers & MOD_WIN != 0 {
            parts.push("Win");
        }
        let key = key_name(self.vk);
        parts.push(&key);
        parts.join("+")
    }
}

impl fmt::Display for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label())
    }
}

fn key_name(vk: u32) -> String {
    match vk {
        0x08 => "Backspace".into(),
        0x09 => "Tab".into(),
        0x0D => "Enter".into(),
        0x13 => "Pause".into(),
        0x14 => "CapsLock".into(),
        0x1B => "Esc".into(),
        0x20 => "Space".into(),
        0x21 => "PageUp".into(),
        0x22 => "PageDown".into(),
        0x23 => "End".into(),
        0x24 => "Home".into(),
        0x25 => "Left".into(),
        0x26 => "Up".into(),
        0x27 => "Right".into(),
        0x28 => "Down".into(),
        0x2C => "PrintScreen".into(),
        0x2D => "Insert".into(),
        0x2E => "Delete".into(),
        0x70..=0x87 => format!("F{}", vk - 0x70 + 1),
        0x30..=0x39 => ((vk as u8) as char).to_string(),
        0x41..=0x5A => ((vk as u8) as char).to_string(),
        _ => format!("0x{vk:02X}"),
    }
}

fn key_vk(token: &str) -> Option<u32> {
    let up = token.to_ascii_uppercase();
    let bytes = up.as_bytes();
    if bytes.len() == 1 {
        let c = bytes[0];
        if c.is_ascii_uppercase() || c.is_ascii_digit() {
            return Some(c as u32);
        }
        return None;
    }
    if let Some(rest) = up.strip_prefix('F') {
        if let Ok(n) = rest.parse::<u32>() {
            if (1..=24).contains(&n) {
                return Some(0x70 + n - 1);
            }
        }
    }
    let vk = match up.as_str() {
        "SPACE" => 0x20,
        "PRINTSCREEN" | "PRTSC" | "PRTSCN" => 0x2C,
        "PAUSE" | "BREAK" => 0x13,
        "INSERT" | "INS" => 0x2D,
        "DELETE" | "DEL" => 0x2E,
        "HOME" => 0x24,
        "END" => 0x23,
        "PAGEUP" | "PGUP" => 0x21,
        "PAGEDOWN" | "PGDN" => 0x22,
        "BACKSPACE" | "BACK" => 0x08,
        "TAB" => 0x09,
        "ENTER" | "RETURN" => 0x0D,
        "ESC" | "ESCAPE" => 0x1B,
        "UP" => 0x26,
        "DOWN" => 0x28,
        "LEFT" => 0x25,
        "RIGHT" => 0x27,
        _ => return None,
    };
    Some(vk)
}

/// Parses a hotkey string such as `Alt+X`, `Ctrl+Shift+S` or `F9`.
///
/// Returns `None` for an empty string, an unknown key name, duplicate
/// modifiers, or a non-function key without any modifier.
pub fn parse_hotkey(text: &str) -> Option<Hotkey> {
    let tokens: Vec<&str> = text
        .split('+')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .collect();
    let (key_token, modifier_tokens) = tokens.split_last()?;
    // "X+" has an empty trailing token; reject it.
    if text.trim_end().ends_with('+') {
        return None;
    }
    let mut modifiers = 0u32;
    for token in modifier_tokens {
        let bit = match token.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => MOD_CONTROL,
            "alt" => MOD_ALT,
            "shift" => MOD_SHIFT,
            "win" | "windows" | "super" | "meta" => MOD_WIN,
            _ => return None,
        };
        if modifiers & bit != 0 {
            return None;
        }
        modifiers |= bit;
    }
    let vk = key_vk(key_token)?;
    if modifiers == 0 && !(0x70..=0x87).contains(&vk) {
        return None;
    }
    Some(Hotkey { modifiers, vk })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_hotkey_round_trips() {
        let hk = parse_hotkey("Alt+X").expect("Alt+X must parse");
        assert_eq!(hk.modifiers, MOD_ALT);
        assert_eq!(hk.vk, 0x58);
        assert_eq!(hk.label(), "Alt+X");
        assert_eq!(parse_hotkey(&hk.label()), Some(hk));
    }

    #[test]
    fn various_hotkeys() {
        let hk = parse_hotkey("ctrl + shift + s").unwrap();
        assert_eq!(hk.modifiers, MOD_CONTROL | MOD_SHIFT);
        assert_eq!(hk.vk, b'S' as u32);
        assert_eq!(hk.label(), "Ctrl+Shift+S");

        let f9 = parse_hotkey("F9").unwrap();
        assert_eq!(f9.modifiers, 0);
        assert_eq!(f9.vk, 0x78);
        assert!(f9.is_function_key());
        assert_eq!(f9.label(), "F9");

        let prt = parse_hotkey("Ctrl+PrintScreen").unwrap();
        assert_eq!(prt.vk, 0x2C);

        let all = parse_hotkey("Win+Alt+Shift+Ctrl+1").unwrap();
        assert_eq!(
            all.modifiers,
            MOD_WIN | MOD_ALT | MOD_SHIFT | MOD_CONTROL
        );
        assert_eq!(all.vk, b'1' as u32);
        assert_eq!(all.label(), "Ctrl+Alt+Shift+Win+1");
    }

    #[test]
    fn invalid_hotkeys_are_rejected() {
        assert_eq!(parse_hotkey(""), None);
        assert_eq!(parse_hotkey("X"), None, "plain keys need a modifier");
        assert_eq!(parse_hotkey("Alt+"), None);
        assert_eq!(parse_hotkey("Alt+Alt+X"), None);
        assert_eq!(parse_hotkey("Hyper+X"), None);
        assert_eq!(parse_hotkey("Alt+F25"), None);
        assert_eq!(parse_hotkey("Alt+Nope"), None);
    }
}
