use gpui::{KeyboardCharacterKey, PlatformKeyboardLayout, SharedString};
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct LinuxKeyboardLayout {
    name: SharedString,
    characters: Arc<[KeyboardCharacterKey]>,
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
}

impl LinuxKeyboardLayout {
    #[cfg(feature = "wayland")]
    pub(super) fn replace(&mut self, name: &str, keys: Vec<KeyboardCharacterKey>) -> bool {
        let same = name == self.name.as_ref()
            && keys.len() == self.characters.len()
            && keys.iter().zip(self.characters.iter()).all(|(a, b)| {
                a.usage == b.usage
                    && a.layers == b.layers
                    && a.caps_lock_layers == b.caps_lock_layers
            });
        if !same {
            self.name = name.to_owned().into();
            self.characters = keys.into();
        }
        !same
    }

    pub(crate) fn new(name: SharedString) -> Self {
        Self {
            name,
            characters: Arc::from([]),
        }
    }
}
