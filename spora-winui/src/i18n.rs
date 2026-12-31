//! The UI's language. English is written in the code; every other language
//! is one gettext catalog, `lang/<language>/LC_MESSAGES/spora-winui.po`,
//! which build.rs compiles in twice: into the .slint files' `@tr("…")`
//! (Slint's bundled translations) and into the table `tr` and `trf` read
//! here. Both look a text up by its English, so a text that the window and
//! the Rust side share is translated once. Nothing is read from disk or
//! needed from gettext at run time. How to add a text or a language:
//! AGENTS.md, "Translations".

use std::fmt::Display;
use std::sync::OnceLock;

/// `(language, [(English, translation)])`, sorted by the English.
type Catalog = (&'static str, &'static [(&'static str, &'static str)]);
include!(concat!(env!("OUT_DIR"), "/catalogs.rs"));

/// Overrides the language, for testing: a catalog's name, or "en".
const LANG_ENV: &str = "SPORA_UI_LANG";

/// Languages written from right to left, should they get a catalog.
const RTL: [&str; 4] = ["ar", "fa", "he", "ur"];

/// The catalog in use; none = English.
static CATALOG: OnceLock<Option<&'static Catalog>> = OnceLock::new();

/// Choose the language, once, before any text is made: `SPORA_UI_LANG`,
/// else the first of the user's display languages the UI has.
pub fn init() {
    let wanted = match std::env::var(LANG_ENV) {
        Ok(l) if !l.is_empty() => vec![l],
        _ => display_languages(),
    };
    let chosen = CATALOG.get_or_init(|| pick(&wanted));
    log::info!(
        "language: {} (asked for: {})",
        chosen.map_or("en", |c| c.0),
        wanted.join(", ")
    );
}

/// The language in use, as Slint's `select_bundled_translation` takes it.
pub fn language() -> &'static str {
    current().map_or("en", |c| c.0)
}

pub fn rtl() -> bool {
    RTL.contains(&language())
}

/// `msgid` (the English) in the UI's language.
pub fn tr(msgid: &'static str) -> &'static str {
    lookup(current(), msgid)
}

/// `tr` for a text with places to fill: `{}` in order, or `{0}`, `{1}` when
/// a translation needs another order (Slint's own forms).
pub fn trf(msgid: &'static str, args: &[&dyn Display]) -> String {
    fill(tr(msgid), args)
}

/// A text of ours for Windows itself to draw (menu, tooltip, toast): set
/// right to left where the language is, whatever it starts with, and
/// without build.rs's marks before each word, which are for Slint's lines.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn native(text: &str) -> String {
    if rtl() {
        embedded(text)
    } else {
        text.to_string()
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn embedded(text: &str) -> String {
    let plain: String = text.chars().filter(|&c| c != '\u{200f}').collect();
    format!("\u{202b}{plain}\u{202c}")
}

/// A name inside an all-capitals line; Arabic has no capitals, and leaves
/// other scripts' names as they are.
pub fn upper(name: &str) -> String {
    if rtl() {
        name.to_string()
    } else {
        name.to_uppercase()
    }
}

fn current() -> Option<&'static Catalog> {
    CATALOG.get().copied().flatten()
}

fn lookup(catalog: Option<&'static Catalog>, msgid: &'static str) -> &'static str {
    catalog
        .and_then(|(_, texts)| {
            let i = texts.binary_search_by(|(id, _)| (*id).cmp(msgid)).ok()?;
            Some(texts[i].1)
        })
        .unwrap_or(msgid)
}

/// The first of `wanted` (BCP 47 tags, best first) there is a catalog for:
/// the tag itself, else its language ("es-MX" is served by "es"). English
/// among them ends the search: whoever puts it before a language we have
/// reads it better.
fn pick(wanted: &[String]) -> Option<&'static Catalog> {
    for tag in wanted {
        let tag = tag.replace('_', "-").to_ascii_lowercase();
        let language = tag.split('-').next().unwrap_or_default();
        if language == "en" {
            return None;
        }
        let found = CATALOGS
            .iter()
            .find(|c| c.0.eq_ignore_ascii_case(&tag))
            .or_else(|| CATALOGS.iter().find(|c| c.0 == language));
        if found.is_some() {
            return found;
        }
    }
    None
}

fn fill(text: &str, args: &[&dyn Display]) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut next = 0;
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        let Some(len) = rest[open..].find('}') else {
            break;
        };
        out.push_str(&rest[..open]);
        let name = &rest[open + 1..open + len];
        let index = if name.is_empty() {
            next += 1;
            Some(next - 1)
        } else {
            name.parse::<usize>().ok()
        };
        match index.and_then(|i| args.get(i)) {
            Some(arg) => out.push_str(&arg.to_string()),
            None => out.push_str(&rest[open..=open + len]),
        }
        rest = &rest[open + len + 1..];
    }
    out.push_str(rest);
    out
}

/// The languages Windows shows its own interface in for this user, best
/// first (Settings › Time & language › Windows display language).
#[cfg(windows)]
fn display_languages() -> Vec<String> {
    use windows_sys::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};
    let (mut count, mut len) = (0u32, 0u32);
    // SAFETY: the first call asks for the length only (no buffer); the
    // second gets a buffer of exactly that length, in UTF-16 units.
    let buf = unsafe {
        if GetUserPreferredUILanguages(
            MUI_LANGUAGE_NAME,
            &mut count,
            std::ptr::null_mut(),
            &mut len,
        ) == 0
        {
            return Vec::new();
        }
        let mut buf = vec![0u16; len as usize];
        if GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, buf.as_mut_ptr(), &mut len)
            == 0
        {
            return Vec::new();
        }
        buf
    };
    // Names one after another, each ending in a zero.
    buf.split(|&c| c == 0)
        .filter(|name| !name.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

/// Linux dev builds: the locale ("es_ES.UTF-8"; "C" is no language of ours).
#[cfg(not(windows))]
fn display_languages() -> Vec<String> {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|v| std::env::var(v).ok().filter(|l| !l.is_empty()))
        .map(|l| l.split(['.', '@']).next().unwrap_or_default().to_string())
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::path::Path;

    #[test]
    fn windows_gets_arabic_set_right_to_left_and_without_marks() {
        assert_eq!(
            embedded("\u{200f}فتح \u{200f}لدى Spora"),
            "\u{202b}فتح لدى Spora\u{202c}"
        );
        assert_eq!(native("Open Spora"), "Open Spora");
    }

    /// Every string literal that is the first argument of a call to one of
    /// `calls` in the files `dir/*.ext`, unescaped.
    fn messages(dir: &str, ext: &str, calls: &[&str]) -> BTreeSet<String> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join(dir);
        let mut found = BTreeSet::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != ext) || path.ends_with("i18n.rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            for call in calls {
                for (at, _) in text.match_indices(call) {
                    // Not the tail of a longer name.
                    if text[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_') {
                        continue;
                    }
                    let rest = text[at + call.len()..].trim_start();
                    let Some(literal) = rest.strip_prefix('"') else {
                        panic!(
                            "{}: {call}…) takes a string literal, so that it can be checked: {}",
                            path.display(),
                            rest.lines().next().unwrap_or_default()
                        );
                    };
                    found.insert(unescape(literal));
                }
            }
        }
        found
    }

    /// The literal that starts at `s` (past its opening quote).
    fn unescape(s: &str) -> String {
        let mut out = String::new();
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '"' => return out,
                '\\' => match chars.next() {
                    Some('n') => out.push('\n'),
                    // A line continuation: the break and the indentation go.
                    Some('\n') => {
                        while chars.peek().is_some_and(|c| c.is_whitespace()) {
                            chars.next();
                        }
                    }
                    Some(c) => out.push(c),
                    None => break,
                },
                c => out.push(c),
            }
        }
        panic!("unterminated string literal");
    }

    fn all_messages() -> BTreeSet<String> {
        let mut m = messages("ui", "slint", &["@tr("]);
        m.extend(messages("src", "rs", &["tr(", "trf("]));
        m
    }

    /// The places a text has to fill: how many `{}`, or which numbers.
    fn places(s: &str) -> Vec<String> {
        let mut found: Vec<String> = s
            .match_indices('{')
            .map(|(i, _)| s[i + 1..i + s[i..].find('}').expect("a closed place")].to_string())
            .collect();
        for (i, p) in found.iter_mut().enumerate() {
            if p.is_empty() {
                *p = i.to_string();
            }
        }
        found.sort();
        found
    }

    #[test]
    fn every_catalog_has_every_message_and_no_other() {
        let used = all_messages();
        assert!(used.len() > 100, "the sources were not read: {used:?}");
        assert!(!CATALOGS.is_empty());
        for (lang, texts) in CATALOGS {
            let has: BTreeSet<String> = texts.iter().map(|(id, _)| id.to_string()).collect();
            let missing: Vec<_> = used.difference(&has).collect();
            let stale: Vec<_> = has.difference(&used).collect();
            assert!(missing.is_empty(), "{lang} lacks: {missing:#?}");
            assert!(stale.is_empty(), "{lang} has texts no one uses: {stale:#?}");
        }
    }

    #[test]
    fn translations_are_filled_in_and_keep_their_places() {
        for (lang, texts) in CATALOGS {
            for (id, text) in *texts {
                assert!(!text.trim().is_empty(), "{lang}: {id:?} is empty");
                assert_eq!(places(id), places(text), "{lang}: {id:?} -> {text:?}");
                // What a reader takes for the same control: its arrow, its "…".
                for mark in ["↑", "↓", "…"] {
                    assert_eq!(
                        id.contains(mark),
                        text.contains(mark),
                        "{lang}: {mark} in {id:?} -> {text:?}"
                    );
                }
                assert_eq!(
                    id.contains('→'),
                    text.contains(if RTL.contains(lang) { '←' } else { '→' }),
                    "{lang}: the onward arrow in {id:?} -> {text:?}"
                );
            }
        }
    }

    /// The renderer takes a line's direction from its first letter, and a
    /// Latin name or address in the middle must not drag the punctuation
    /// around it along: a right-to-left text starts with a letter of its
    /// own script or the mark U+200F, and isolates what it is filled with.
    #[test]
    fn right_to_left_texts_say_so() {
        let is_rtl = |c: char| ('\u{590}'..='\u{8ff}').contains(&c) || c == '\u{200f}';
        for (lang, texts) in CATALOGS.iter().filter(|c| RTL.contains(&c.0)) {
            for (id, text) in *texts {
                // (A text without letters, such as a date's order, has none.)
                let first = text
                    .chars()
                    .find(|&c| c.is_alphabetic() || is_rtl(c) || c == '{');
                assert!(
                    first.is_none_or(is_rtl) || !text.contains(char::is_alphabetic),
                    "{lang}: {id:?} -> {text:?} needs U+200F at its start"
                );
                let mut depth = 0;
                for c in text.chars() {
                    match c {
                        '\u{2066}'..='\u{2068}' => depth += 1,
                        '\u{2069}' => depth -= 1,
                        '{' if text.contains(char::is_alphabetic) => {
                            assert!(depth > 0, "{lang}: {id:?} -> {text:?}: isolate its places");
                        }
                        _ => {}
                    }
                }
                assert_eq!(depth, 0, "{lang}: {id:?} -> {text:?}");
            }
        }
    }

    /// The Arabic font and the texts (tools/fonts/arabic.py, `drawable` in
    /// build.rs) make up for what the text stack of Slint 1.15 gets wrong.
    /// With another one, look whether they still should: the marks of جارٍ
    /// and مُرحِّل, the digits of a date, the first word of each wrapped line.
    #[test]
    fn the_text_stack_is_the_one_arabic_was_fitted_to() {
        let lock = include_str!("../../Cargo.lock");
        for package in [("parley", "0.7.0"), ("fontdue", "0.9.3")] {
            let entry = format!("name = \"{}\"\nversion = \"{}\"\n", package.0, package.1);
            assert!(
                lock.contains(&entry),
                "{package:?} is no longer in Cargo.lock"
            );
        }
    }

    #[test]
    fn the_language_is_the_first_we_have() {
        let pick = |tags: &[&str]| {
            super::pick(&tags.iter().map(|t| t.to_string()).collect::<Vec<_>>()).map(|c| c.0)
        };
        assert_eq!(pick(&["es-MX", "en-US"]), Some("es"));
        assert_eq!(pick(&["es_ES"]), Some("es"));
        assert_eq!(pick(&["ar-EG"]), Some("ar"));
        assert_eq!(pick(&["AR"]), Some("ar"));
        assert_eq!(pick(&["xx-YY", "ar-SA"]), Some("ar"));
        assert_eq!(pick(&["en-GB", "es-ES"]), None);
        assert_eq!(pick(&["xx"]), None);
        assert_eq!(pick(&[]), None);
    }

    #[test]
    fn texts_are_looked_up_and_filled() {
        let es = CATALOGS.iter().find(|c| c.0 == "es");
        assert_eq!(lookup(es, "Settings"), "Ajustes");
        assert_eq!(lookup(es, "no such text"), "no such text");
        assert_eq!(lookup(None, "Settings"), "Settings");
        assert_eq!(fill("a {} b {}", &[&1, &"x"]), "a 1 b x");
        assert_eq!(fill("{1} de {0}", &[&1, &"x"]), "x de 1");
        assert_eq!(fill("{} {", &[&"{}"]), "{} {");
        assert_eq!(fill("{7}", &[&1]), "{7}");
    }
}
