use winapi::shared::minwindef::UINT;
use winapi::shared::windef::HWND;
use winapi::um::winuser::{
    RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
};

pub const VK_UP: u32 = 0x26;
pub const VK_DOWN: u32 = 0x28;
pub const VK_LEFT: u32 = 0x25;
pub const VK_RIGHT: u32 = 0x27;

#[derive(Clone, Copy, Debug)]
pub struct Hotkey {
    pub modifiers: UINT,
    pub vk: u32,
}

pub fn parse(text: &str) -> Result<Hotkey, String> {
    let mut modifiers = 0;
    let mut key: Option<u32> = None;

    for part in text.split('+').map(|p| p.trim().to_lowercase()) {
        match part.as_str() {
            "" => continue,
            "ctrl" | "control" => modifiers |= MOD_CONTROL as u32,
            "alt" => modifiers |= MOD_ALT as u32,
            "shift" => modifiers |= MOD_SHIFT as u32,
            "win" | "super" => modifiers |= MOD_WIN as u32,
            "up" => key = Some(VK_UP),
            "down" => key = Some(VK_DOWN),
            "left" => key = Some(VK_LEFT),
            "right" => key = Some(VK_RIGHT),
            "space" => key = Some(0x20),
            "enter" | "return" => key = Some(0x0D),
            "esc" | "escape" => key = Some(0x1B),
            "tab" => key = Some(0x09),
            "delete" | "del" => key = Some(0x2E),
            "home" => key = Some(0x24),
            "end" => key = Some(0x23),
            "pgup" | "pageup" => key = Some(0x21),
            "pgdn" | "pagedown" => key = Some(0x22),
            other => {
                if let Some(num) = other.strip_prefix('f') {
                    let index: u32 = num.parse().map_err(|_| format!("неизвестная клавиша: {other}"))?;
                    if !(1..=12).contains(&index) {
                        return Err(format!("неизвестная клавиша: {other}"));
                    }
                    key = Some(0x6F + index);
                } else if let Some(hex) = other.strip_prefix("0x") {
                    let vk = u32::from_str_radix(hex, 16)
                        .map_err(|_| format!("неизвестная клавиша: {other}"))?;
                    if vk == 0 || vk > 0xFF {
                        return Err(format!("неизвестная клавиша: {other}"));
                    }
                    key = Some(vk);
                } else if other.chars().count() == 1 {
                    let ch = other.chars().next().unwrap().to_ascii_uppercase();
                    key = Some(ch as u32);
                } else {
                    return Err(format!("неизвестная клавиша: {other}"));
                }
            }
        }
    }

    let vk = key.ok_or_else(|| "не задана клавиша".to_string())?;
    if modifiers == 0 && !(0x70..=0x7B).contains(&vk) {
        return Err("добавьте модификатор (Ctrl/Alt/Shift/Win) или F1-F12".to_string());
    }
    Ok(Hotkey { modifiers, vk })
}

pub fn format(modifiers: UINT, vk: u32) -> String {
    let mut parts = Vec::new();
    if modifiers & MOD_CONTROL as u32 != 0 {
        parts.push("Ctrl".to_string());
    }
    if modifiers & MOD_ALT as u32 != 0 {
        parts.push("Alt".to_string());
    }
    if modifiers & MOD_SHIFT as u32 != 0 {
        parts.push("Shift".to_string());
    }
    if modifiers & MOD_WIN as u32 != 0 {
        parts.push("Win".to_string());
    }
    parts.push(key_name(vk));
    parts.join("+")
}

fn key_name(vk: u32) -> String {
    match vk {
        VK_UP => "Up".to_string(),
        VK_DOWN => "Down".to_string(),
        VK_LEFT => "Left".to_string(),
        VK_RIGHT => "Right".to_string(),
        0x20 => "Space".to_string(),
        0x0D => "Enter".to_string(),
        0x1B => "Esc".to_string(),
        0x09 => "Tab".to_string(),
        0x2E => "Delete".to_string(),
        0x24 => "Home".to_string(),
        0x23 => "End".to_string(),
        0x21 => "PgUp".to_string(),
        0x22 => "PgDn".to_string(),
        0x70..=0x7B => format!("F{}", vk - 0x6F),
        0x30..=0x39 | 0x41..=0x5A => char::from_u32(vk).map(|c| c.to_string()).unwrap_or_default(),
        _ => format!("0x{vk:X}"),
    }
}

pub fn register(hwnd: HWND, id: i32, hotkey: Hotkey) -> bool {
    unsafe {
        RegisterHotKey(
            hwnd,
            id,
            hotkey.modifiers | MOD_NOREPEAT as u32,
            hotkey.vk,
        ) != 0
    }
}

pub fn unregister(hwnd: HWND, id: i32) {
    unsafe {
        UnregisterHotKey(hwnd, id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ctrl_alt_up() {
        let hotkey = parse("Ctrl+Alt+Up").expect("parse");
        assert_eq!(hotkey.vk, VK_UP);
        assert_ne!(hotkey.modifiers & MOD_CONTROL as u32, 0);
        assert_ne!(hotkey.modifiers & MOD_ALT as u32, 0);
    }

    #[test]
    fn parses_function_and_letter_keys() {
        assert_eq!(parse("Shift+F5").expect("parse").vk, 0x74);
        assert_eq!(parse("Win+B").expect("parse").vk, 'B' as u32);
    }

    #[test]
    fn formats_modifiers_and_key() {
        let text = format(MOD_CONTROL as u32 | MOD_ALT as u32, VK_DOWN);
        assert_eq!(text, "Ctrl+Alt+Down");
    }

    #[test]
    fn rejects_unknown_key() {
        assert!(parse("Ctrl+Alt+Nope").is_err());
        assert!(parse("Ctrl+Alt").is_err());
    }

    #[test]
    fn requires_modifier_or_function_key() {
        assert!(parse("A").is_err());
        assert!(parse("F5").is_ok());
    }

    #[test]
    fn parses_hex_virtual_key() {
        assert_eq!(parse("Ctrl+0xBB").expect("hex").vk, 0xBB);
        assert!(parse("Ctrl+0xFFFF").is_err());
    }
}
