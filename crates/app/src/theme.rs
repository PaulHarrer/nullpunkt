//! Theme mode resolution (port of `src/lib/theme.ts` and `src/stores/themeStore.ts`).
//!
//! The mode is `system` | `dark` | `light`, persisted in `ui.json` (see [`crate::prefs`]).
//! `System` follows the OS live through `Cx::system_dark()` on every view; explicit
//! `Dark`/`Light` pin the kit regardless of the OS.

use serde::{Deserialize, Serialize};

use crate::i18n::I18N;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    #[default]
    System,
    Dark,
    Light,
}

impl ThemeMode {
    /// Click order of the status-bar toggle: System -> Dark -> Light.
    pub const CYCLE: [ThemeMode; 3] = [ThemeMode::System, ThemeMode::Dark, ThemeMode::Light];

    /// Resolve the mode against the current OS appearance.
    pub fn resolve(self, system_dark: bool) -> bool {
        match self {
            ThemeMode::System => system_dark,
            ThemeMode::Dark => true,
            ThemeMode::Light => false,
        }
    }

    pub fn cycle(self) -> ThemeMode {
        let index = Self::CYCLE
            .iter()
            .position(|mode| *mode == self)
            .unwrap_or(0);
        Self::CYCLE[(index + 1) % Self::CYCLE.len()]
    }

    pub fn label(self) -> &'static str {
        self.label_in(I18N.locale())
    }

    /// [`Self::label`] in `locale`.
    pub fn label_in(self, locale: usize) -> &'static str {
        let key = match self {
            ThemeMode::System => tkey!("common.theme.system"),
            ThemeMode::Dark => tkey!("common.theme.dark"),
            ThemeMode::Light => tkey!("common.theme.light"),
        };
        I18N.text_in(locale, key)
    }

    pub fn resolved_label(self, dark: bool) -> &'static str {
        self.resolved_label_in(I18N.locale(), dark)
    }

    /// [`Self::resolved_label`] in `locale`.
    pub fn resolved_label_in(self, locale: usize, dark: bool) -> &'static str {
        let key = if dark {
            tkey!("common.theme.resolved_dark")
        } else {
            tkey!("common.theme.resolved_light")
        };
        I18N.text_in(locale, key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{DE, EN};

    #[test]
    fn labels_in_both_locales() {
        assert_eq!(
            ThemeMode::CYCLE.map(|mode| mode.label_in(EN)),
            ["System", "Dark", "Light"]
        );
        assert_eq!(
            ThemeMode::CYCLE.map(|mode| mode.label_in(DE)),
            ["System", "Dunkel", "Hell"]
        );
        assert_eq!(ThemeMode::System.resolved_label_in(EN, true), "dark");
        assert_eq!(ThemeMode::System.resolved_label_in(DE, false), "hell");
    }
}
