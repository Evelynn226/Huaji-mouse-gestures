//! Parse a single keyboard shortcut into Windows virtual-key codes without Win32 calls.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shortcut {
    /// Modifiers in input order. A sender can release them in reverse order.
    pub modifiers: Vec<u16>,
    pub key: u16,
}

/// Parse `Ctrl+Shift+T`, `Alt+Left`, `F5`, etc. Case and surrounding spaces
/// are immaterial. The one non-modifier key must appear last. Empty input is
/// an error here; clearing a binding is the caller's responsibility.
pub fn parse(input: &str) -> Result<Shortcut, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("请输入快捷键，例如 Ctrl+Shift+T".into());
    }

    let mut modifiers = Vec::with_capacity(4);
    let mut parts = input.split('+').peekable();
    while let Some(part) = parts.next() {
        let part = part.trim();
        if part.is_empty() {
            return Err("加号两侧必须有按键名；可用 NumpadAdd 表示小键盘加号".into());
        }
        let name = part.to_ascii_uppercase();
        if let Some(vk) = modifier(&name) {
            if modifiers.contains(&vk) {
                return Err(format!("修饰键重复：{part}"));
            }
            modifiers.push(vk);
            if parts.peek().is_none() {
                return Err("快捷键必须以一个主键结束，例如 Ctrl+R".into());
            }
            continue;
        }
        let key = main_key(&name).ok_or_else(|| format!("不支持的按键：{part}"))?;
        if parts.peek().is_some() {
            return Err("只支持一个主键，且主键必须放在最后".into());
        }
        return Ok(Shortcut { modifiers, key });
    }
    Err("快捷键必须包含一个主键".into())
}

// Virtual-key codes: https://learn.microsoft.com/windows/win32/inputdev/virtual-key-codes
fn modifier(name: &str) -> Option<u16> {
    Some(match name {
        "CTRL" | "CONTROL" => 0x11,
        "ALT" => 0x12,
        "SHIFT" => 0x10,
        "WIN" | "WINDOWS" | "SUPER" => 0x5B,
        _ => return None,
    })
}

fn main_key(name: &str) -> Option<u16> {
    if let [key @ (b'A'..=b'Z' | b'0'..=b'9')] = name.as_bytes() {
        return Some(u16::from(*key));
    }
    if let Some(number) = name.strip_prefix('F') {
        let ordinal = match number.as_bytes() {
            [ones @ b'1'..=b'9'] => ones - b'0',
            [tens @ b'1'..=b'2', ones @ b'0'..=b'9'] => (tens - b'0') * 10 + ones - b'0',
            _ => return None,
        };
        return (ordinal <= 24).then(|| 0x70 + u16::from(ordinal - 1));
    }
    if let Some(digit) = name.strip_prefix("NUMPAD") {
        if let [key @ b'0'..=b'9'] = digit.as_bytes() {
            return Some(0x60 + u16::from(key - b'0'));
        }
    }
    Some(match name {
        "BACKSPACE" | "BACK" | "BKSP" => 0x08,
        "TAB" => 0x09,
        "ENTER" | "RETURN" => 0x0D,
        "PAUSE" => 0x13,
        "CAPSLOCK" | "CAPS LOCK" => 0x14,
        "ESC" | "ESCAPE" => 0x1B,
        "SPACE" | "SPACEBAR" => 0x20,
        "PAGEUP" | "PAGE UP" | "PGUP" => 0x21,
        "PAGEDOWN" | "PAGE DOWN" | "PGDN" => 0x22,
        "END" => 0x23,
        "HOME" => 0x24,
        "LEFT" | "ARROWLEFT" | "LEFT ARROW" | "←" => 0x25,
        "UP" | "ARROWUP" | "UP ARROW" | "↑" => 0x26,
        "RIGHT" | "ARROWRIGHT" | "RIGHT ARROW" | "→" => 0x27,
        "DOWN" | "ARROWDOWN" | "DOWN ARROW" | "↓" => 0x28,
        "PRINTSCREEN" | "PRINT SCREEN" | "PRTSC" => 0x2C,
        "INSERT" | "INS" => 0x2D,
        "DELETE" | "DEL" => 0x2E,
        "APPS" | "MENU" | "CONTEXTMENU" => 0x5D,
        "NUMPADMULTIPLY" => 0x6A,
        "NUMPADADD" => 0x6B,
        "NUMPADSUBTRACT" => 0x6D,
        "NUMPADDECIMAL" => 0x6E,
        "NUMPADDIVIDE" => 0x6F,
        "NUMLOCK" | "NUM LOCK" => 0x90,
        "SCROLLLOCK" | "SCROLL LOCK" => 0x91,
        ";" | "SEMICOLON" => 0xBA,
        "=" | "EQUAL" | "EQUALS" => 0xBB,
        "," | "COMMA" => 0xBC,
        "-" | "MINUS" => 0xBD,
        "." | "PERIOD" => 0xBE,
        "/" | "SLASH" => 0xBF,
        "`" | "BACKTICK" => 0xC0,
        "[" | "LEFTBRACKET" => 0xDB,
        "\\" | "BACKSLASH" => 0xDC,
        "]" | "RIGHTBRACKET" => 0xDD,
        "'" | "QUOTE" => 0xDE,
        "OEM102" => 0xE2,
        _ => return None,
    })
}

/// Whether a key needs `KEYEVENTF_EXTENDEDKEY` for its usual dedicated/keypad
/// location. VK_RETURN is the main Enter key; keypad Enter shares its VK and
/// is intentionally not part of this shortcut syntax. Num Lock and right Shift
/// are not extended keys (see Microsoft's Keyboard Input Overview).
pub fn is_extended(vk: u16) -> bool {
    matches!(
        vk,
        0x21..=0x28 // dedicated PageUp/PageDown/End/Home/arrow keys
            | 0x2C..=0x2E // PrintScreen, Insert, Delete
            | 0x5B..=0x5D // Windows keys and Apps
            | 0x6F // keypad divide
            | 0xA3 | 0xA5 // right Ctrl/Alt (left and generic codes are not extended)
            | 0xA6..=0xB7 // browser, volume, media and launch keys
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_oem_punctuation_bindings() {
        assert_eq!(parse("Ctrl+/").unwrap().key, 0xBF);
        assert_eq!(parse("Ctrl+Shift+=").unwrap().key, 0xBB);
        assert_eq!(parse("Ctrl+Backslash").unwrap().key, 0xDC);
        assert_eq!(parse("Win+[").unwrap().key, 0xDB);
        assert!(parse("Ctrl++").is_err());
    }

    #[test]
    fn parses_modifier_aliases_and_preserves_order() {
        assert_eq!(
            parse(" windows + sHiFt + Control + Alt + t ").unwrap(),
            Shortcut {
                modifiers: vec![0x5B, 0x10, 0x11, 0x12],
                key: 0x54,
            }
        );
        assert_eq!(parse("Ctrl+7").unwrap().key, 0x37);
        assert!(parse("0").unwrap().modifiers.is_empty());
    }

    #[test]
    fn parses_navigation_editing_and_keypad_keys() {
        for (input, expected) in [
            ("Alt+Left", 0x25),
            ("alt+ArrowRight", 0x27),
            ("Ctrl+↓", 0x28),
            ("PgUp", 0x21),
            ("Page Down", 0x22),
            ("ctrl+del", 0x2E),
            ("Escape", 0x1B),
            ("Return", 0x0D),
            ("Numpad0", 0x60),
            ("Numpad9", 0x69),
            ("NumpadAdd", 0x6B),
            ("NumpadDivide", 0x6F),
        ] {
            assert_eq!(parse(input).unwrap().key, expected, "{input}");
        }
    }

    #[test]
    fn parses_the_full_function_key_range() {
        for i in 1..=24 {
            assert_eq!(parse(&format!("F{i}")).unwrap().key, 0x70 + i - 1);
        }
        assert_eq!(parse("F").unwrap().key, 0x46);
    }

    #[test]
    fn rejects_incomplete_duplicate_and_multiple_main_keys() {
        for invalid in [
            "",
            "  ",
            "Ctrl",
            "Ctrl+Alt",
            "+R",
            "Ctrl+",
            "Ctrl++R",
            "Ctrl+R+",
            "Control+CTRL+R",
            "Win+Super+A",
            "Ctrl+R+T",
            "R+Ctrl",
            "Ctrl+K, Ctrl+C",
            "Ctrl+K Ctrl+C",
            "F0",
            "F01",
            "F25",
            "Numpad10",
            "Ctrl+未知",
            "Ctrl+?",
        ] {
            assert!(parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn identifies_extended_keys_without_marking_keypad_digits_or_normal_modifiers() {
        for key in [
            0x21, 0x25, 0x28, 0x2C, 0x2D, 0x2E, 0x5B, 0x5D, 0x6F, 0xA3, 0xA5,
        ] {
            assert!(is_extended(key), "{key:#x}");
        }
        for key in [
            0x08, 0x0D, 0x10, 0x11, 0x12, 0x41, 0x60, 0x6B, 0x70, 0x90, 0xA1, 0xA2, 0xA4,
        ] {
            assert!(!is_extended(key), "{key:#x}");
        }
    }
}
