//! The languages of the panel and the tray menu.
//!
//! The texts in the code are English. Another language needs a translation like
//! `lang/de/LC_MESSAGES/vr-screen-cap.po`, which `overlay.slint` uses as well, and an
//! entry in `LANGUAGES`.

struct Translation {
    /// Its folder, and the beginning of its locales, like `de-AT`.
    code: &'static str,
    name: &'static str,
    texts: &'static str,
}

const LANGUAGES: &[Translation] = &[
    Translation {
        code: "en",
        name: "English",
        texts: "",
    },
    Translation {
        code: "de",
        name: "Deutsch",
        texts: include_str!("../lang/de/LC_MESSAGES/vr-screen-cap.po"),
    },
];

/// An index of `LANGUAGES`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Language(usize);

impl Language {
    pub const ENGLISH: Self = Self(0);

    pub fn all() -> impl Iterator<Item = Self> {
        (0..LANGUAGES.len()).map(Self)
    }

    /// The language of a locale like `de`, `de-AT` or `de_DE`.
    pub fn of_locale(locale: &str) -> Option<Self> {
        let code = locale.split(['-', '_']).next()?;
        Self::all().find(|language| language.code().eq_ignore_ascii_case(code))
    }

    /// The first language of the user that there is a translation for.
    pub fn of_system() -> Self {
        first_known(&system_locales())
    }

    pub fn code(self) -> &'static str {
        LANGUAGES[self.0].code
    }

    /// What its speakers call it.
    pub fn name(self) -> &'static str {
        LANGUAGES[self.0].name
    }

    /// Translates a text. What is not translated stays English.
    pub fn text(self, english: &'static str) -> &'static str {
        self.find_text(english).unwrap_or(english)
    }

    fn find_text(self, english: &str) -> Option<&'static str> {
        let mut lines = LANGUAGES[self.0].texts.lines();
        lines.find(|line| quoted(line, "msgid ") == Some(english))?;
        quoted(lines.next()?, "msgstr ").filter(|text| !text.is_empty())
    }
}

fn quoted<'a>(line: &'a str, keyword: &str) -> Option<&'a str> {
    line.strip_prefix(keyword)?
        .strip_prefix('"')?
        .strip_suffix('"')
}

fn first_known(locales: &[String]) -> Language {
    locales
        .iter()
        .find_map(|locale| Language::of_locale(locale))
        .unwrap_or(Language::ENGLISH)
}

/// The languages in which the user wants to see Windows, the best one first.
#[cfg(target_os = "windows")]
fn system_locales() -> Vec<String> {
    use windows::{
        core::PWSTR,
        Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME},
    };

    let (mut count, mut length) = (0, 0);
    let mut names = vec![];
    let result = unsafe {
        GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, PWSTR::null(), &mut length)
            .and_then(|()| {
                names.resize(length as usize, 0);
                let buffer = PWSTR(names.as_mut_ptr());
                GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, buffer, &mut length)
            })
    };
    if let Err(err) = result {
        log::warn!("Cannot find out the language of Windows: {err}");
        return vec![];
    }
    // Each one ends with a zero.
    names
        .split(|&unit| unit == 0)
        .filter(|name| !name.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

#[cfg(not(target_os = "windows"))]
fn system_locales() -> Vec<String> {
    vec![]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_follows_the_system_or_is_english() {
        let first = |locales: &[&str]| {
            let locales: Vec<_> = locales.iter().map(|locale| locale.to_string()).collect();
            first_known(&locales).name()
        };
        assert_eq!(first(&["de-AT", "en-US"]), "Deutsch");
        assert_eq!(first(&["en-GB", "de-DE"]), "English");
        assert_eq!(first(&["fr-FR", "de-DE"]), "Deutsch");
        assert_eq!(first(&["fr-FR"]), "English");
        // Not everything that begins with the same letters.
        assert_eq!(first(&["den-CA"]), "English");
        assert_eq!(first(&[]), "English");

        let system = system_locales();
        println!("{system:?}");
        #[cfg(target_os = "windows")]
        assert!(!system.is_empty());
    }

    #[test]
    fn everything_is_translated() {
        let panel: Vec<_> = include_str!("../ui/overlay.slint")
            .split("@tr(\"")
            .skip(1)
            .map(|rest| rest.split('"').next().unwrap())
            .collect();
        assert!(panel.len() > 40, "{}", panel.len());
        #[allow(unused_mut)]
        let mut texts = panel;
        texts.extend(["No picture", "Automatic"]);
        #[cfg(target_os = "windows")]
        texts.extend(crate::utils::tray::MENU.iter().map(|(text, _)| *text));
        for language in Language::all().filter(|&language| language != Language::ENGLISH) {
            for text in &texts {
                let translated = language
                    .find_text(text)
                    .unwrap_or_else(|| panic!("{}: {text}", language.name()));
                let gaps = |text: &str| text.matches("{}").count();
                assert_eq!(gaps(text), gaps(translated), "{text}");
            }
        }
        let german = Language::of_locale("de").unwrap();
        assert_eq!(german.text("Size"), "Größe");
        assert_eq!(german.text("Something new"), "Something new");
        assert_eq!(Language::ENGLISH.text("Size"), "Size");
    }
}
