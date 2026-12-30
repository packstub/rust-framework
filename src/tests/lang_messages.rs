//! Checks that `lang:publish` knows every text that the framework translates.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::lang::messages::{PLURALS, TEXTS};

#[test]
fn the_published_messages_are_the_ones_the_framework_translates() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for directory in ["src", "crates", "resources/views"] {
        collect(&root.join(directory), &mut files);
    }

    let mut texts = BTreeSet::new();
    let mut plurals = BTreeSet::new();
    for file in files {
        let source = source(&file);
        for call in ["lang::get!(", "lang::translate(", "__("] {
            texts.extend(calls(&source, call).filter_map(|arguments| text(arguments, &source)));
        }
        for call in ["lang::choice!(", "lang::choose(", "trans_choice("] {
            // The arguments are the count, the singular, and the plural...
            plurals.extend(calls(&source, call).filter_map(|arguments| literals(arguments).nth(1)));
        }
    }

    assert_eq!(texts, TEXTS.iter().map(ToString::to_string).collect());
    assert_eq!(plurals, PLURALS.iter().map(ToString::to_string).collect());
}

fn collect(directory: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            if !path.ends_with("tests") {
                collect(&path, files);
            }
        } else if path
            .extension()
            .is_some_and(|extension| extension == "rs" || extension == "html")
        {
            files.push(path);
        }
    }
}

/// The file without its comments and unit tests.
fn source(file: &Path) -> String {
    let source = fs::read_to_string(file).unwrap();
    let source = source.split("#[cfg(test)]\nmod tests {").next().unwrap();

    source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The arguments of each call of `function`, and what follows them on their last line.
fn calls<'a>(source: &'a str, function: &'a str) -> impl Iterator<Item = &'a str> {
    source.match_indices(function).filter_map(move |(start, _)| {
        // `__(` also ends other names...
        let named = source[..start].ends_with(|character: char| character.is_alphanumeric() || character == '_');

        let arguments = source[start + function.len()..].trim_start();
        // A call ends at the first line that closes it, whether it's written on one line or several...
        let end = arguments
            .match_indices('\n')
            .map(|(end, _)| end)
            .find(|end| arguments[..*end].matches(')').count() > arguments[..*end].matches('(').count());

        (!named).then(|| &arguments[..end.unwrap_or(arguments.len())])
    })
}

/// The first argument, when it's a string or a constant of the file. Other text comes from the
/// application, or from the validation messages.
fn text(arguments: &str, source: &str) -> Option<String> {
    if arguments.starts_with('"') {
        return literals(arguments).next();
    }

    let name: String = arguments
        .chars()
        .take_while(|character| character.is_ascii_uppercase() || *character == '_')
        .collect();
    let definition = source.split(&format!("const {name}: &str = ")).nth(1)?;

    literals(definition).next()
}

/// The string literals in `source`, none of which hold an escaped quote.
fn literals(source: &str) -> impl Iterator<Item = String> {
    source.split('"').skip(1).step_by(2).map(ToOwned::to_owned)
}
