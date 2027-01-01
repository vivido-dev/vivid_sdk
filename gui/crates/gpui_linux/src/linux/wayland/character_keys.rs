//! Printable USB key positions from a Wayland seat's XKB keymap.

// Rust guideline compliant 2026-10-07
use gpui::{KeyboardCharacterKey, Modifiers, XkbState};
use xkbcommon::xkb;

// USB keyboard page in usage order. XKB physical key names are independent of
// the symbols selected by a layout and also work with non-evdev keycodes.
const POSITIONS: &[(u16, &str)] = &[
    (4, "AC01"),
    (5, "AB05"),
    (6, "AB03"),
    (7, "AC03"),
    (8, "AD03"),
    (9, "AC04"),
    (10, "AC05"),
    (11, "AC06"),
    (12, "AD08"),
    (13, "AC07"),
    (14, "AC08"),
    (15, "AC09"),
    (16, "AB07"),
    (17, "AB06"),
    (18, "AD09"),
    (19, "AD10"),
    (20, "AD01"),
    (21, "AD04"),
    (22, "AC02"),
    (23, "AD05"),
    (24, "AD07"),
    (25, "AB04"),
    (26, "AD02"),
    (27, "AB02"),
    (28, "AD06"),
    (29, "AB01"),
    (30, "AE01"),
    (31, "AE02"),
    (32, "AE03"),
    (33, "AE04"),
    (34, "AE05"),
    (35, "AE06"),
    (36, "AE07"),
    (37, "AE08"),
    (38, "AE09"),
    (39, "AE10"),
    (45, "AE11"),
    (46, "AE12"),
    (47, "AD11"),
    (48, "AD12"),
    (49, "BKSL"),
    (51, "AC10"),
    (52, "AC11"),
    (53, "TLDE"),
    (54, "AB08"),
    (55, "AB09"),
    (56, "AB10"),
    (84, "KPDV"),
    (85, "KPMU"),
    (86, "KPSU"),
    (87, "KPAD"),
    (100, "LSGT"),
    (103, "KPEQ"),
    (135, "AB11"),
    (137, "AE13"),
];

pub(super) fn physical(
    state: &xkb::State,
    code: xkb::Keycode,
    mut modifiers: Modifiers,
) -> Option<(u16, Modifiers)> {
    let map = state.get_keymap();
    let name = map.key_get_name(code)?;
    let (usage, _) = POSITIONS.iter().find(|(_, position)| *position == name)?;
    modifiers.alt |=
        state.mod_name_is_active(xkb::MOD_NAME_ISO_LEVEL3_SHIFT, xkb::STATE_MODS_EFFECTIVE);
    Some((*usage, modifiers))
}

/// The evdev code of `code`, with the keyboard state an application needs to interpret it.
pub(super) fn xkb_key(state: &xkb::State, code: xkb::Keycode) -> Option<(u32, XkbState)> {
    Some((
        code.raw().checked_sub(8)?,
        XkbState {
            depressed: state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            latched: state.serialize_mods(xkb::STATE_MODS_LATCHED),
            locked: state.serialize_mods(xkb::STATE_MODS_LOCKED),
            layout: state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE),
        },
    ))
}

pub(super) fn sample(map: &xkb::Keymap, group: u32) -> Vec<KeyboardCharacterKey> {
    let mask = |name: &str| 1u32.checked_shl(map.mod_get_index(name)).unwrap_or(0);
    let shift = mask(xkb::MOD_NAME_SHIFT);
    let level3 = mask(xkb::MOD_NAME_ISO_LEVEL3_SHIFT);
    let caps = mask(xkb::MOD_NAME_CAPS);
    // Use a private state so sampling never changes the live composition or lock state.
    let mut state = xkb::State::new(map);
    let mut layer = |code, depressed, locked| {
        state.update_mask(depressed, 0, locked, 0, 0, group);
        let text = state.key_get_utf8(code);
        if text.len() <= 32 && !text.chars().any(char::is_control) {
            text
        } else {
            String::new()
        }
    };
    POSITIONS
        .iter()
        .filter_map(|&(usage, name)| {
            let code = map.key_by_name(name)?;
            let layers =
                [0, shift, level3, level3 | shift, 0, shift].map(|mods| layer(code, mods, 0));
            let caps_lock_layers =
                Some([0, shift, level3, level3 | shift].map(|mods| layer(code, mods, caps)));
            Some(KeyboardCharacterKey {
                usage,
                layers,
                caps_lock_layers,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux::LinuxKeyboardLayout;

    #[test]
    fn xkb_group_maps_physical_positions_without_consuming_modifier_state() {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let map = xkb::Keymap::new_from_names(
            &context,
            "evdev",
            "pc105",
            "us,fr",
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .unwrap();
        let french = sample(&map, 1);
        let us = sample(&map, 0);
        assert!(french.windows(2).all(|w| w[0].usage < w[1].usage));
        let key = french.iter().find(|k| k.usage == 31).unwrap();
        assert_eq!(&key.layers[..3], &["é", "2", "~"]);
        let key = us.iter().find(|k| k.usage == 4).unwrap();
        assert_eq!(key.caps_lock_layers.as_ref().unwrap()[0], "A");

        let mut state = xkb::State::new(&map);
        let altgr = 1 << map.mod_get_index(xkb::MOD_NAME_ISO_LEVEL3_SHIFT);
        state.update_mask(altgr, 0, 0, 0, 0, 1);
        let position = map.key_by_name("AE02").unwrap();
        let (usage, mods) = physical(&state, position, Modifiers::default()).unwrap();
        assert_eq!(usage, 31);
        assert!(mods.alt);
        assert_eq!(state.key_get_utf8(position), "~");
        let mut layout = LinuxKeyboardLayout::new("same name".into());
        assert!(layout.replace("same name", french, &map));
        assert!(!layout.replace("same name", sample(&map, 1), &map));
        assert!(layout.replace("same name", us, &map));
    }
}
