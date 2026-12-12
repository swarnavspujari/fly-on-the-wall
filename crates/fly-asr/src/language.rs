//! The spoken languages a meeting can be transcribed in: the values stored in
//! `asr.language` and `meetings.language`, and what the menus show.

/// People switching between Hindi and English. Not a whisper language: the
/// engine picks one of the two for each piece of speech (see
/// `whisper_cpp::WhisperCppEngine`), because whisper given either one for a
/// whole recording loses or invents the other.
pub const HINDI_ENGLISH: &str = "hi-en";
/// Let whisper detect the language.
pub const AUTO: &str = "auto";
pub const ENGLISH: &str = "en";

/// The first entries of every menu, in order.
const FIRST: &[(&str, &str)] = &[
    (ENGLISH, "English"),
    (HINDI_ENGLISH, "Hindi + English"),
    (AUTO, "Detect automatically"),
];

/// Every other language all the app's whisper models know, by English name.
/// Hindi alone isn't offered: [`HINDI_ENGLISH`] gives the same result on it.
/// Nor is Cantonese, which only the large models have.
const OTHERS: &[(&str, &str)] = &[
    ("af", "Afrikaans"),
    ("sq", "Albanian"),
    ("am", "Amharic"),
    ("ar", "Arabic"),
    ("hy", "Armenian"),
    ("as", "Assamese"),
    ("az", "Azerbaijani"),
    ("ba", "Bashkir"),
    ("eu", "Basque"),
    ("be", "Belarusian"),
    ("bn", "Bengali"),
    ("bs", "Bosnian"),
    ("br", "Breton"),
    ("bg", "Bulgarian"),
    ("my", "Burmese"),
    ("ca", "Catalan"),
    ("zh", "Chinese"),
    ("hr", "Croatian"),
    ("cs", "Czech"),
    ("da", "Danish"),
    ("nl", "Dutch"),
    ("et", "Estonian"),
    ("fo", "Faroese"),
    ("fi", "Finnish"),
    ("fr", "French"),
    ("gl", "Galician"),
    ("ka", "Georgian"),
    ("de", "German"),
    ("el", "Greek"),
    ("gu", "Gujarati"),
    ("ht", "Haitian Creole"),
    ("ha", "Hausa"),
    ("haw", "Hawaiian"),
    ("he", "Hebrew"),
    ("hu", "Hungarian"),
    ("is", "Icelandic"),
    ("id", "Indonesian"),
    ("it", "Italian"),
    ("ja", "Japanese"),
    ("jw", "Javanese"),
    ("kn", "Kannada"),
    ("kk", "Kazakh"),
    ("km", "Khmer"),
    ("ko", "Korean"),
    ("lo", "Lao"),
    ("la", "Latin"),
    ("lv", "Latvian"),
    ("ln", "Lingala"),
    ("lt", "Lithuanian"),
    ("lb", "Luxembourgish"),
    ("mk", "Macedonian"),
    ("mg", "Malagasy"),
    ("ms", "Malay"),
    ("ml", "Malayalam"),
    ("mt", "Maltese"),
    ("mi", "Maori"),
    ("mr", "Marathi"),
    ("mn", "Mongolian"),
    ("ne", "Nepali"),
    ("no", "Norwegian"),
    ("nn", "Norwegian Nynorsk"),
    ("oc", "Occitan"),
    ("ps", "Pashto"),
    ("fa", "Persian"),
    ("pl", "Polish"),
    ("pt", "Portuguese"),
    ("pa", "Punjabi"),
    ("ro", "Romanian"),
    ("ru", "Russian"),
    ("sa", "Sanskrit"),
    ("sr", "Serbian"),
    ("sn", "Shona"),
    ("sd", "Sindhi"),
    ("si", "Sinhala"),
    ("sk", "Slovak"),
    ("sl", "Slovenian"),
    ("so", "Somali"),
    ("es", "Spanish"),
    ("su", "Sundanese"),
    ("sw", "Swahili"),
    ("sv", "Swedish"),
    ("tl", "Tagalog"),
    ("tg", "Tajik"),
    ("ta", "Tamil"),
    ("tt", "Tatar"),
    ("te", "Telugu"),
    ("th", "Thai"),
    ("bo", "Tibetan"),
    ("tr", "Turkish"),
    ("tk", "Turkmen"),
    ("uk", "Ukrainian"),
    ("ur", "Urdu"),
    ("uz", "Uzbek"),
    ("vi", "Vietnamese"),
    ("cy", "Welsh"),
    ("yi", "Yiddish"),
    ("yo", "Yoruba"),
];

/// `(value, label)` of every choice, in menu order.
pub fn choices() -> impl Iterator<Item = (&'static str, &'static str)> {
    FIRST.iter().chain(OTHERS).copied()
}

/// The stored form of a language value, or `None` for one the app doesn't
/// know. `hi` (settable only by hand before the menu existed) is
/// [`HINDI_ENGLISH`].
pub fn canonical(value: &str) -> Option<&'static str> {
    let value = if value == "hi" { HINDI_ENGLISH } else { value };
    choices().map(|(v, _)| v).find(|v| *v == value)
}

/// What to transcribe in: the choice made for this run, else the meeting's
/// own, else the default in Settings, else English. A meeting's can come from
/// a copied-in manifest, so an unknown one counts as none; an unknown default
/// (set by hand) goes to the engine as it is, as it always did.
pub fn resolve(run: Option<&str>, meeting: Option<&str>, default: Option<&str>) -> String {
    let chosen = [run, meeting].into_iter().flatten().find_map(canonical);
    let default = default.filter(|v| !v.is_empty()).unwrap_or(ENGLISH);
    chosen
        .or_else(|| canonical(default))
        .unwrap_or(default)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_order_and_unique_values() {
        let all: Vec<_> = choices().collect();
        assert_eq!(all[0].0, "en");
        assert_eq!(all[1], ("hi-en", "Hindi + English"));
        assert_eq!(all[2].0, "auto");
        assert!(all[3..].windows(2).all(|w| w[0].1 < w[1].1), "by name");
        let values: std::collections::HashSet<_> = all.iter().map(|(v, _)| v).collect();
        assert_eq!(values.len(), all.len());
        assert!(!values.contains(&"hi"));
    }

    #[test]
    fn hindi_is_the_mixed_mode_and_unknown_values_are_refused() {
        assert_eq!(canonical("hi"), Some("hi-en"));
        assert_eq!(canonical("de"), Some("de"));
        for bad in ["", "xx", "EN", "en; rm"] {
            assert_eq!(canonical(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_nearest_choice_wins() {
        assert_eq!(resolve(None, None, None), "en");
        assert_eq!(resolve(None, None, Some("")), "en");
        assert_eq!(resolve(None, None, Some("hi")), "hi-en");
        assert_eq!(resolve(None, Some("de"), Some("hi-en")), "de");
        assert_eq!(resolve(Some("en"), Some("de"), Some("hi-en")), "en");
        assert_eq!(resolve(None, Some("auto"), Some("en")), "auto");
        assert_eq!(resolve(None, Some("--help"), Some("de")), "de");
        // set by hand: passed through
        assert_eq!(resolve(None, None, Some("german")), "german");
    }
}
