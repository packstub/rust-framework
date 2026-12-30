//! The `lang:publish` command.

use std::cmp::Ordering;
use std::io::ErrorKind;
use std::path::Path;

use serde::Serialize as _;
use serde_json::ser::PrettyFormatter;
use serde_json::{Map, Serializer, Value};

use super::messages::{PLURALS, TEXTS};
use super::{PLURAL_CATEGORIES, locale_of, normalize, plural_forms};
use crate::console::{Console, clap};
use crate::container::Registrar;
use crate::foundation::ServiceProvider;
use crate::{ErrorContext as _, Result};

pub(crate) struct LangServiceProvider;

impl ServiceProvider for LangServiceProvider {
    fn register(&self, app: &mut Registrar) {
        app.commands().add::<Publish>();
    }
}

/// Add Laravel's messages to a language file to translate.
#[derive(clap::Parser)]
#[command(name = "lang:publish")]
struct Publish {
    /// The language to translate into, such as `es` or `pt_BR`.
    #[arg(value_parser = parse_locale)]
    locale: Locale,
}

#[crate::console::command]
impl Publish {
    async fn handle(self, console: &mut Console) -> Result<()> {
        let Locale { name, forms } = self.locale;
        let directory = crate::config().app.base_path.join("lang");
        let file = file_for(&name, &directory).context("failed to read `lang`")?;
        let path = directory.join(&file);
        let mut translations = read(&path).with_context(|| format!("failed to read `lang/{file}`"))?;

        let before = translations.len();
        for text in laravel_http::validation::messages::TEMPLATES.iter().chain(TEXTS) {
            translations.entry(*text).or_insert_with(|| "".into());
        }
        for text in PLURALS {
            translations
                .entry(*text)
                .or_insert_with(|| forms.iter().map(|form| (*form, "")).collect());
        }
        let added = translations.len() - before;

        std::fs::create_dir_all(&directory).context("failed to create `lang`")?;
        std::fs::write(&path, to_json(translations)?).with_context(|| format!("failed to write `lang/{file}`"))?;

        match added {
            0 => console.info(format!("No messages to add to `lang/{file}`.")),
            1 => console.success(format!("1 message added to `lang/{file}`.")),
            added => console.success(format!("{added} messages added to `lang/{file}`.")),
        }

        Ok(())
    }
}

/// A language's code, and the plural forms that it needs.
#[derive(Clone)]
struct Locale {
    name: String,
    forms: Vec<&'static str>,
}

fn parse_locale(name: &str) -> Result<Locale, &'static str> {
    let forms = plural_forms(name).ok_or("expected a language code, such as `es` or `pt_BR`")?;

    Ok(Locale {
        name: name.to_owned(),
        forms,
    })
}

/// The language's file, as the `lang` directory already spells it, such as `pt_BR.json` for `pt-br`.
fn file_for(locale: &str, directory: &Path) -> std::io::Result<String> {
    let entries = match std::fs::read_dir(directory) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(format!("{locale}.json")),
        entries => entries?,
    };
    for entry in entries {
        if let Ok(file) = entry?.file_name().into_string()
            && locale_of(&file).is_some_and(|existing| normalize(existing) == normalize(locale))
        {
            return Ok(file);
        }
    }

    Ok(format!("{locale}.json"))
}

fn read(path: &Path) -> Result<Map<String, Value>> {
    match std::fs::read(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Map::new()),
        json => Ok(serde_json::from_slice(&json?)?),
    }
}

/// The translations as a JSON file, in alphabetical order, with each text's plural forms in the
/// order that people count in.
fn to_json(translations: Map<String, Value>) -> Result<Vec<u8>> {
    let sorted = sort(translations, |a, b| {
        a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| a.cmp(b))
    });
    let sorted: Map<String, Value> = sorted
        .into_iter()
        .map(|(text, value)| match value {
            Value::Object(forms) => (text, sort(forms, compare_forms).into()),
            value => (text, value),
        })
        .collect();

    let mut json = Vec::new();
    sorted.serialize(&mut Serializer::with_formatter(
        &mut json,
        PrettyFormatter::with_indent(b"    "),
    ))?;
    json.push(b'\n');

    Ok(json)
}

fn sort(map: Map<String, Value>, compare: impl Fn(&str, &str) -> Ordering) -> Map<String, Value> {
    let mut entries: Vec<_> = map.into_iter().collect();
    entries.sort_by(|(a, _), (b, _)| compare(a, b));

    entries.into_iter().collect()
}

/// Exact numbers such as `=0` come first, and then the categories from `zero` to `other`.
fn compare_forms(a: &str, b: &str) -> Ordering {
    let number = |form: &str| form.strip_prefix('=').and_then(|number| number.parse::<f64>().ok());
    let category = |form: &str| PLURAL_CATEGORIES.iter().position(|category| *category == form);

    match (number(a), number(b)) {
        (Some(a), Some(b)) => a.total_cmp(&b),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => category(a).cmp(&category(b)),
    }
}
