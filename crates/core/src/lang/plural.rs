use std::collections::HashMap;

use fixed_decimal::Decimal;
use icu_locale_core::Locale;
use icu_plurals::{PluralCategory, PluralRules};
use serde_json::Value;

/// The names of the plural forms, in order.
pub const CATEGORIES: [&str; 6] = ["zero", "one", "two", "few", "many", "other"];

/// The plural forms that `locale` needs, in order, or `None` when it isn't a locale. The name of a
/// language, such as `spanish`, isn't one, since codes have two or three letters.
#[must_use]
pub fn plural_forms(locale: &str) -> Option<Vec<&'static str>> {
    let language = locale.split(['-', '_']).next()?;
    if language.len() > 3 {
        return None;
    }
    let used: Vec<_> = rules(locale)?.categories().map(name).collect();

    Some(CATEGORIES.into_iter().filter(|form| used.contains(form)).collect())
}

/// A text's translation into one language.
#[derive(Debug)]
pub(super) enum Line {
    Text(String),
    Plural {
        /// The forms besides `other`, by plural category or by exact number, such as `=0`.
        forms: HashMap<String, String>,
        other: String,
    },
}

impl Line {
    /// Reads a translation: a string, or an object of plural forms. Empty text isn't translated
    /// yet, so an empty form counts as left out, and an empty string or `other` returns `None`.
    ///
    /// # Errors
    ///
    /// Returns what the value is, when it's neither.
    pub(super) fn parse(value: Value) -> Result<Option<Self>, String> {
        let entries = match value {
            Value::String(text) => return Ok((!text.is_empty()).then_some(Self::Text(text))),
            Value::Object(entries) => entries,
            _ => return Err("a value that isn't a string or an object of plural forms".to_owned()),
        };

        let mut forms = HashMap::new();
        for (form, text) in entries {
            if !is_form(&form) {
                return Err(format!(
                    "the unknown plural form `{form}`: use `zero`, `one`, `two`, `few`, `many`, `other`, or a number \
                     such as `=0`"
                ));
            }
            let Value::String(text) = text else {
                return Err(format!("a plural form `{form}` that isn't a string"));
            };
            forms.insert(form, text);
        }
        let other = forms.remove("other").ok_or("plural forms that don't include `other`")?;
        forms.retain(|_, text| !text.is_empty());

        Ok((!other.is_empty()).then_some(Self::Plural { forms, other }))
    }

    /// The translation when no count chooses its form.
    pub(super) fn text(&self) -> &str {
        match self {
            Self::Text(text) | Self::Plural { other: text, .. } => text,
        }
    }

    /// The form for `count`: the one for that exact number, then for its category in `locale`, and
    /// then `other`.
    pub(super) fn for_count(&self, count: &str, locale: &str) -> &str {
        let Self::Plural { forms, other } = self else {
            return self.text();
        };

        forms
            .get(&format!("={count}"))
            .or_else(|| forms.get(category(count, locale)))
            .unwrap_or(other)
    }
}

fn is_form(name: &str) -> bool {
    CATEGORIES.contains(&name)
        || name
            .strip_prefix('=')
            .is_some_and(|number| number.parse::<Decimal>().is_ok())
}

/// The plural category of `count` in `locale`, such as `few` for 3 in Czech. An unknown language
/// has only `other`.
fn category(count: &str, locale: &str) -> &'static str {
    let (Some(rules), Ok(count)) = (rules(locale), count.parse::<Decimal>()) else {
        return "other";
    };

    name(rules.category_for(&count))
}

fn rules(locale: &str) -> Option<PluralRules> {
    let locale: Locale = locale.replace('_', "-").parse().ok()?;

    PluralRules::try_new_cardinal(locale.into()).ok()
}

const fn name(category: PluralCategory) -> &'static str {
    match category {
        PluralCategory::Zero => "zero",
        PluralCategory::One => "one",
        PluralCategory::Two => "two",
        PluralCategory::Few => "few",
        PluralCategory::Many => "many",
        PluralCategory::Other => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn categories_follow_the_languages_rules() {
        for (locale, count, expected) in [
            ("en", "1", "one"),
            ("en", "0", "other"),
            ("fr", "0", "one"),
            ("pt_BR", "0", "one"),
            ("pt_PT", "0", "other"),
            ("cs", "3", "few"),
            ("cs", "1.5", "many"),
            ("ru", "21", "one"),
            ("ar", "2", "two"),
            ("ja", "1", "other"),
            ("not a locale", "1", "other"),
        ] {
            assert_eq!(category(count, locale), expected, "{count} in {locale}");
        }
    }
}
