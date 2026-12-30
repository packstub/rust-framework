//! `laravel::lang`, which the `laravel-rust` package documents.

mod plural;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Display;
use std::io::ErrorKind;
use std::path::Path;

use icu_locale_core::Locale as LanguageTag;
use icu_locale_fallback::LocaleFallbacker;
use serde_json::Value;

use self::plural::Line;
pub use self::plural::{CATEGORIES as PLURAL_CATEGORIES, plural_forms};
use crate::context::{Context, Internals};
use crate::embed::{Embedded, EmbeddedInternals};
use crate::str::Str;

/// Translates `text` into the current language, filling in its placeholders.
///
/// The text is the English wording, which is also the key of its translation in the language's
/// JSON file, such as `lang/es.json`. Name each placeholder's value after the placeholder, without
/// its colon. When the current language has no translation, the text is used as written.
///
/// ```no_run
/// use laravel::lang;
///
/// let name = "Taylor";
///
/// let title = lang::get!("Dashboard");
/// let greeting = lang::get!("Welcome back, :name!", name = name);
/// ```
///
/// A placeholder written with a capital, such as `:Name`, capitalizes the value's first letter,
/// and one in capitals, such as `:NAME`, capitalizes all of it.
///
/// # Panics
///
/// Panics outside the application.
#[macro_export]
#[doc(hidden)]
macro_rules! __lang_get {
    ($text:expr $(, $name:ident = $value:expr)* $(,)?) => {
        $crate::lang::__get(
            $text,
            &[$((::std::stringify!($name), ::std::string::ToString::to_string(&$value))),*],
        )
    };
}

#[doc(inline)]
pub use crate::__lang_get as get;

#[doc(hidden)]
#[track_caller]
#[must_use]
pub fn __get(text: &str, replacements: &[(&str, String)]) -> String {
    let context = Context::expect("lang::get!");

    replace(find(&context, text).map_or(text, |(_, line)| line.text()), replacements)
}

/// Translates the singular or plural form of a text, whichever `count` needs in the current
/// language, filling in `:count` and its other placeholders.
///
/// The first text is the English singular, and the second is the English plural, which is also the
/// key of the translation. The count may be any number.
///
/// ```no_run
/// use laravel::lang;
///
/// let (count, name) = (3, "Taylor");
///
/// let comments = lang::choice!(count, ":count comment", ":count comments");
/// let left = lang::choice!(count, ":name left :count comment", ":name left :count comments", name = name);
/// ```
///
/// A language's JSON file gives the forms that the language needs, named after the
/// [plural categories](https://cldr.unicode.org/index/cldr-spec/plural-rules) `zero`, `one`,
/// `two`, `few`, `many`, and `other`. A form such as `=0` is for that number alone and wins over
/// the categories. `other` is required, and stands in for a missing form:
///
/// ```json
/// {
///     ":count comments": {
///         "=0": "Žádné komentáře",
///         "one": ":count komentář",
///         "few": ":count komentáře",
///         "other": ":count komentářů"
///     }
/// }
/// ```
///
/// To format the number, pass your own `count`, such as `count = "1,204"`.
///
/// # Panics
///
/// Panics outside the application.
#[macro_export]
#[doc(hidden)]
macro_rules! __lang_choice {
    ($count:expr, $singular:expr, $plural:expr $(, $name:ident = $value:expr)* $(,)?) => {
        $crate::lang::__choice(
            &$count,
            $singular,
            $plural,
            &[$((::std::stringify!($name), ::std::string::ToString::to_string(&$value))),*],
        )
    };
}

#[doc(inline)]
pub use crate::__lang_choice as choice;

#[doc(hidden)]
#[track_caller]
#[must_use]
pub fn __choice(count: impl Display, singular: &str, plural: &str, replacements: &[(&str, String)]) -> String {
    let _ = Context::expect("lang::choice!");

    choose(count, singular, plural, replacements)
}

/// Returns the current language, such as `en`: the one [`set_locale`] chose, or `APP_LOCALE`.
///
/// # Panics
///
/// Panics outside the application.
#[track_caller]
#[must_use]
pub fn locale() -> String {
    let context = Context::expect("lang::locale");

    context.locale().unwrap_or_else(|| context.config().app.locale.clone())
}

/// Sets the language of the current request, command, or job, such as `es` or `pt_BR`.
///
/// Jobs and workflows started afterwards run in this language too, so their emails and
/// notifications are translated like the request that started them. Inside an email or notification
/// that has a language of its own, only that message's language changes.
///
/// # Panics
///
/// Panics outside the application.
#[track_caller]
pub fn set_locale(locale: impl Into<String>) {
    Context::expect("lang::set_locale").set_locale(locale.into());
}

/// The application language that best matches `preferred`, a list of language tags such as
/// `es-mx` with the most preferred first, or the default language when none matches.
#[doc(hidden)]
#[must_use]
pub fn negotiate(context: &Context, preferred: &[String]) -> String {
    let default = &context.config().app.locale;
    let translations = context.part::<Translations>();
    let translated = translations.locales.values().filter(|locale| locale.application);
    let locales: Vec<(&String, Vec<String>)> = std::iter::once(default)
        .chain(translated.map(|locale| &locale.name))
        .map(|locale| (locale, broader(locale).collect()))
        .collect();

    preferred
        .iter()
        .find_map(|tag| {
            if tag == "*" {
                return Some(default);
            }

            let tags: Vec<_> = broader(tag).collect();
            let named = |tag| locales.iter().find(|(_, broader)| broader.first() == Some(tag));
            let within = |tag| locales.iter().find(|(_, broader)| broader.contains(tag));

            tags.iter()
                .find_map(named)
                .or_else(|| tags.iter().find_map(within))
                .map(|(locale, _)| *locale)
        })
        .unwrap_or(default)
        .clone()
}

/// Translates `text` without filling in its placeholders. Outside the application, the text is
/// returned as written.
#[doc(hidden)]
#[must_use]
pub fn translate(text: &str) -> Cow<'_, str> {
    Context::with_current(|context| find(context, text).map(|(_, line)| line.text().to_owned()))
        .flatten()
        .map_or(Cow::Borrowed(text), Cow::Owned)
}

/// Translates `plural` into the form for `count`, filling in its placeholders. Without a
/// translation, or outside the application, the text is `singular` or `plural` as written.
#[doc(hidden)]
#[must_use]
pub fn choose(count: impl Display, singular: &str, plural: &str, replacements: &[(&str, String)]) -> String {
    let count = count.to_string();
    let translated = Context::with_current(|context| {
        find(context, plural).map(|(locale, line)| line.for_count(&count, &locale.name).to_owned())
    })
    .flatten();
    let text = translated
        .as_deref()
        .unwrap_or(if count == "1" { singular } else { plural });

    // The caller's replacements come first, so `count = ...` can format the number...
    let mut replacements = replacements.to_vec();
    replacements.push(("count", count));

    replace(text, &replacements)
}

/// Looks for a translation in the current locale, the [broader](broader) locales it belongs to, and
/// then the same for the fallback locale. Returns it with the locale it's from, whose plural rules
/// it follows.
fn find<'a>(context: &'a Context, text: &str) -> Option<(&'a Locale, &'a Line)> {
    let translations = context.part::<Translations>();
    if translations.locales.is_empty() {
        return None;
    }

    let app = &context.config().app;
    let locale = context.locale();
    let locale = locale.as_deref().unwrap_or(&app.locale);

    broader(locale)
        .chain(broader(&app.fallback_locale))
        .find_map(|locale| translations.find(&locale, text))
}

/// The [normalized](normalize) locale, and then each broader one whose readers share its script:
/// `pt_br` and `pt`, but `zh_tw` and `zh_hant`, since `zh` is Simplified Chinese.
fn broader(locale: &str) -> impl Iterator<Item = String> {
    std::iter::successors(Some(normalize(locale)), |locale| parent(locale))
}

/// The [parent](https://www.unicode.org/reports/tr35/#Parent_Locales) that Unicode gives a
/// normalized locale.
fn parent(locale: &str) -> Option<String> {
    let Ok(tag) = locale.replace('_', "-").parse::<LanguageTag>() else {
        return locale.split_once('_').map(|(language, _)| language.to_owned());
    };

    // Unicode leaves out a language's usual script, but `zh_hans_cn` belongs to `zh_hans` too...
    if let (Some(script), Some(_)) = (tag.id.script, tag.id.region) {
        return Some(normalize(&format!("{}_{script}", tag.id.language)));
    }

    let mut parents = LocaleFallbacker::new()
        .for_config(Default::default())
        .fallback_for(tag.into());
    while !parents.get().is_unknown() {
        let parent = normalize(&parents.get().to_string());
        if parent != locale {
            return Some(parent);
        }
        parents.step();
    }

    None
}

/// The spelling that locales are compared by, so `pt-br` matches `pt_BR`.
pub fn normalize(locale: &str) -> String {
    locale.replace('-', "_").to_lowercase()
}

/// Fills in `:name` placeholders. `:Name` capitalizes the value's first letter, `:NAME` all of it,
/// and placeholders without a value stay as written.
#[doc(hidden)]
#[must_use]
pub fn replace(template: &str, replacements: &[(&str, String)]) -> String {
    let mut output = String::with_capacity(template.len());
    let mut rest = template;

    while let Some(start) = rest.find(':') {
        output.push_str(&rest[..start]);
        rest = &rest[start + 1..];

        let end = rest
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .unwrap_or(rest.len());
        let (placeholder, after) = rest.split_at(end);
        if let Some(value) = replacement(placeholder, replacements) {
            output.push_str(&value);
        } else {
            output.push(':');
            output.push_str(placeholder);
        }
        rest = after;
    }
    output.push_str(rest);

    output
}

fn replacement<'a>(placeholder: &str, replacements: &'a [(&str, String)]) -> Option<Cow<'a, str>> {
    if let Some((_, value)) = replacements.iter().find(|(name, _)| *name == placeholder) {
        return Some(Cow::Borrowed(value));
    }

    replacements.iter().find_map(|(name, value)| {
        if placeholder == name.upper_first() {
            Some(Cow::Owned(value.upper_first()))
        } else if placeholder == name.to_uppercase() {
            Some(Cow::Owned(value.to_uppercase()))
        } else {
            None
        }
    })
}

/// Every language's translations, from the application's `lang` directory and its packages.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct Translations {
    /// Each locale's translations, by its [normalized](normalize) name.
    locales: BTreeMap<String, Locale>,
}

#[derive(Debug, Default)]
struct Locale {
    /// The locale as its file spells it, such as `pt_BR`.
    name: String,
    /// Whether the application has a file for the locale, rather than only its packages.
    application: bool,
    /// The locale's translations, by their English text.
    lines: HashMap<String, Line>,
}

impl Translations {
    /// Reads the JSON files of the packages' embedded directories, in order, then of `directory`.
    /// A later file's translation of a text replaces an earlier one's.
    ///
    /// # Errors
    ///
    /// Returns an error naming a file that can't be read or holds an invalid translation.
    pub fn load(directory: &Path, packages: &[Embedded], debug: bool) -> Result<Self, String> {
        let mut translations = Self::default();

        for package in packages {
            for (file, _) in package.files() {
                if let Some(locale) = locale_of(file)
                    && let Some(json) = package.read(file, debug)
                {
                    translations.add(locale, false, &json, &package.path(file))?;
                }
            }
        }

        let unreadable = |path: &Path, error| format!("`{}` can't be read: {error}", path.display());
        let entries = match std::fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                return Ok(translations);
            }
            // A Worker has no filesystem: only the embedded translations exist there.
            #[cfg(target_arch = "wasm32")]
            Err(error) if error.kind() == ErrorKind::Unsupported => return Ok(translations),
            Err(error) => return Err(unreadable(directory, error)),
        };
        for entry in entries {
            let entry = entry.map_err(|error| unreadable(directory, error))?;
            if let Some(locale) = entry.file_name().to_str().and_then(locale_of) {
                let path = entry.path();
                let json = std::fs::read(&path).map_err(|error| unreadable(&path, error))?;
                translations.add(locale, true, &json, &path)?;
            }
        }

        Ok(translations)
    }

    fn add(&mut self, locale: &str, application: bool, json: &[u8], path: &Path) -> Result<(), String> {
        let entries: HashMap<String, Value> = serde_json::from_slice(json)
            .map_err(|error| format!("`{}` isn't a JSON object: {error}", path.display()))?;
        let lines = entries
            .into_iter()
            .filter_map(|(text, value)| match Line::parse(value) {
                Ok(line) => line.map(|line| Ok((text, line))),
                Err(problem) => Some(Err(format!("`{}` translates `{text}` with {problem}", path.display()))),
            })
            .collect::<Result<Vec<_>, _>>()?;

        let entry = self.locales.entry(normalize(locale)).or_default();
        locale.clone_into(&mut entry.name);
        entry.application |= application;
        entry.lines.extend(lines);

        Ok(())
    }

    fn find(&self, locale: &str, text: &str) -> Option<(&Locale, &Line)> {
        let locale = self.locales.get(locale)?;

        Some((locale, locale.lines.get(text)?))
    }
}

/// The locale that a file of a `lang` directory translates into, such as `es` for `es.json`.
pub fn locale_of(file: &str) -> Option<&str> {
    file.strip_suffix(".json")
        .filter(|_| !file.starts_with('.') && !file.contains('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_fills_placeholders_and_their_capitalized_forms() {
        let replacements = [("name", "taylor".to_owned())];

        assert_eq!(
            replace(":Name, :name, :NAME: :missing :name_full", &replacements),
            "Taylor, taylor, TAYLOR: :missing :name_full"
        );
        assert_eq!(
            replace("At 10:30, a ratio of 2:", &replacements),
            "At 10:30, a ratio of 2:"
        );
    }
}
