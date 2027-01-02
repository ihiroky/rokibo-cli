//! ZMK key names.

use std::sync::LazyLock;

const FIRST_MODIFIER: u32 = 0x700e0;
const KEYBOARD_PAGE: u32 = 0x7_0000;

/// Names and HID usages. Several names may share a usage. Those of symbols such as `EXCL`
/// include a modifier.
static KEYS: LazyLock<Vec<(&str, u32)>> = LazyLock::new(|| {
    include_str!("../proto/zmk/keys.txt")
        .lines()
        .filter_map(|line| {
            let (name, usage) = line.split_once(" 0x")?;
            Some((name, u32::from_str_radix(usage, 16).ok()?))
        })
        .collect()
});

fn usage(name: &str) -> Option<u32> {
    KEYS.iter()
        .find_map(|&(key, usage)| (key == name).then_some(usage))
}

/// The shortest name, which is also the most common one in keymaps.
fn name(usage: u32) -> Option<&'static str> {
    KEYS.iter()
        .filter(|(_, key)| *key == usage)
        .map(|(name, _)| *name)
        .min_by_key(|name| name.len())
}

fn modifier(name: &str) -> Result<u32, String> {
    usage(name)
        .and_then(|usage| usage.checked_sub(FIRST_MODIFIER))
        .filter(|bit| *bit < 8)
        .map(|bit| 1 << bit)
        .ok_or_else(|| {
            format!("{name} は修飾キーではありません。LSHFT や RCTRL のように指定してください。")
        })
}

fn modifier_names(mods: u32) -> impl Iterator<Item = &'static str> {
    (0..8)
        .filter(move |bit| mods & (1 << bit) != 0)
        .filter_map(|bit| name(FIRST_MODIFIER + bit))
}

pub fn number(text: &str) -> Option<u32> {
    match text.strip_prefix("0x") {
        Some(digits) => u32::from_str_radix(digits, 16).ok(),
        None => text.parse().ok(),
    }
}

/// Reads a key such as `A`, `LSHFT+N2` or `0x70004`.
///
/// Keymaps may leave out the page of a keyboard key, as in `0x87`. ZMK accepts that when it is
/// built, but not from a client, so this adds the page.
pub fn parse(text: &str) -> Result<u32, String> {
    if text.starts_with("0x") {
        let value = number(text).ok_or_else(|| format!("{text} は16進数として読めません。"))?;
        let has_page = value & 0xff_0000 != 0 || value & 0xffff == 0;
        return Ok(if has_page {
            value
        } else {
            value | KEYBOARD_PAGE
        });
    }
    let (mods, key) = match text.rsplit_once('+') {
        Some((mods, key)) => (
            mods.split('+')
                .try_fold(0, |mask, name| Ok::<_, String>(mask | modifier(name)?))?,
            key,
        ),
        None => (0, text),
    };
    let usage = usage(key).ok_or_else(|| {
        format!("キー {key} はありません。A、N1、ESC など、ZMK のキー名で指定してください。")
    })?;
    Ok(mods << 24 | usage)
}

/// Writes modifiers separately: what a shifted key types depends on the layout of the host.
pub fn format(value: u32) -> String {
    match name(value & 0xff_ffff) {
        Some(key) => modifier_names(value >> 24)
            .chain([key])
            .collect::<Vec<_>>()
            .join("+"),
        None => format!("{value:#x}"),
    }
}

/// Reads modifiers such as `LSHFT,RSHFT`, or `none`.
pub fn parse_mods(text: &str) -> Result<u32, String> {
    if text == "none" {
        return Ok(0);
    }
    text.split(',')
        .try_fold(0, |mask, name| Ok(mask | modifier(name.trim())?))
}

pub fn mod_list(mods: u32) -> Vec<&'static str> {
    modifier_names(mods).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_read_back_the_same() {
        for (text, value, printed) in [
            ("A", 0x70004, "A"),
            ("ESCAPE", 0x70029, "ESC"),
            ("EXCL", 0x0207_001e, "LSHFT+N1"),
            ("LCTRL+EXCL", 0x0307_001e, "LCTRL+LSHFT+N1"),
            ("LSHIFT+NUMBER_2", 0x0207_001f, "LSHFT+N2"),
            ("LCTRL+LALT+DEL", 0x0507_004c, "LCTRL+LALT+DEL"),
            ("C_VOLUME_UP", 0xc_00e9, "C_VOL_UP"),
            ("0x0107ffff", 0x0107_ffff, "0x107ffff"),
        ] {
            assert_eq!(parse(text), Ok(value), "{text}");
            assert_eq!(parse(&format(value)), Ok(value), "{text}");
            assert_eq!(format(value), printed);
        }
        for text in ["", "a", "+A", "A+", "A+B", "LSHFT+0x70004", "0xzz", "NOPE"] {
            assert!(parse(text).is_err(), "{text}");
        }
        for &(name, usage) in KEYS.iter() {
            assert_eq!(parse(name), Ok(usage), "{name}");
            assert_eq!(parse(&format(usage)), Ok(usage), "{name}");
        }
    }

    #[test]
    fn modifiers_read_back_the_same() {
        assert_eq!(parse_mods("none"), Ok(0));
        assert_eq!(parse_mods("LSHIFT, RSHIFT"), Ok(0x22));
        for mods in 1..=0xff {
            assert_eq!(parse_mods(&mod_list(mods).join(",")), Ok(mods));
        }
        assert!(parse_mods("").is_err());
        assert!(parse_mods("A").is_err());
    }
}
