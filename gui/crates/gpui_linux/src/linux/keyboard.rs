use gpui::{KeyboardCharacterKey, PlatformKeyboardLayout, SharedString};
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct LinuxKeyboardLayout {
    name: SharedString,
    characters: Arc<[KeyboardCharacterKey]>,
    keymap: Option<Arc<str>>,
}

impl PlatformKeyboardLayout for LinuxKeyboardLayout {
    fn id(&self) -> &str {
        &self.name
    }

    fn character_keys(&self) -> Vec<KeyboardCharacterKey> {
        self.characters.to_vec()
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn xkb_keymap(&self) -> Option<Arc<str>> {
        self.keymap.clone()
    }
}

impl LinuxKeyboardLayout {
    /// Adopts a layout of `keymap`, returning whether anything changed.
    #[cfg(feature = "wayland")]
    pub(super) fn replace(
        &mut self,
        name: &str,
        keys: Vec<KeyboardCharacterKey>,
        keymap: &xkbcommon::xkb::Keymap,
    ) -> bool {
        let keymap = keymap.get_as_string(xkbcommon::xkb::KEYMAP_FORMAT_TEXT_V1);
        let same = name == self.name.as_ref()
            && self.keymap.as_deref() == Some(keymap.as_str())
            && keys.len() == self.characters.len()
            && keys.iter().zip(self.characters.iter()).all(|(a, b)| {
                a.usage == b.usage
                    && a.layers == b.layers
                    && a.caps_lock_layers == b.caps_lock_layers
            });
        if !same {
            self.name = name.to_owned().into();
            self.characters = keys.into();
            self.keymap = Some(keymap.into());
        }
        !same
    }

    pub(crate) fn new(name: SharedString) -> Self {
        Self {
            name,
            characters: Arc::from([]),
            keymap: None,
        }
    }
}
