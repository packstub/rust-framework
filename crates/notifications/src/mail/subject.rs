//! The subject of a derived mailable, whose `{field}` placeholders a translation keeps.

use std::borrow::Cow;

use crate::lang;

/// Translates `template`, a subject as `#[mail(subject = "..")]` writes it, and fills in its
/// `fields`: each placeholder, such as `total:.2`, with its formatted value. Without a
/// translation, the subject is `written`.
#[doc(hidden)]
#[must_use]
pub fn __subject(template: &str, written: String, fields: &[(&str, String)]) -> String {
    match lang::translate(template) {
        Cow::Borrowed(_) => written,
        Cow::Owned(translated) => fill(&translated, fields),
    }
}

/// Fills in the placeholders of a translated subject. A placeholder may leave out the format that
/// the original gives, and one that the original doesn't have stays as written.
fn fill(subject: &str, fields: &[(&str, String)]) -> String {
    let mut output = String::with_capacity(subject.len());
    let mut rest = subject;

    while let Some(start) = rest.find(['{', '}']) {
        output.push_str(&rest[..start]);
        rest = &rest[start..];

        let brace = &rest[..1];
        if rest[1..].starts_with(brace) {
            output.push_str(brace);
            rest = &rest[2..];
        } else if let Some(end) = rest.find('}').filter(|_| brace == "{") {
            output.push_str(value(&rest[1..end], fields).unwrap_or(&rest[..=end]));
            rest = &rest[end + 1..];
        } else {
            output.push_str(brace);
            rest = &rest[1..];
        }
    }
    output.push_str(rest);

    output
}

fn value<'a>(placeholder: &str, fields: &'a [(&str, String)]) -> Option<&'a str> {
    fn name(placeholder: &str) -> &str {
        placeholder.split_once(':').map_or(placeholder, |(name, _)| name).trim()
    }

    fields
        .iter()
        .find(|(field, _)| *field == placeholder)
        .or_else(|| {
            let wanted = name(placeholder);
            fields.iter().find(|(field, _)| name(field) == wanted)
        })
        .map(|(_, value)| value.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_are_filled_in_once() {
        let fields = [("name", "{total}".to_owned()), ("total:.2", "9.50".to_owned())];

        for (subject, expected) in [
            ("{name}: {total:.2}", "{total}: 9.50"),
            ("{total} é {{total}}", "9.50 é {total}"),
            ("{{{total}}}", "{9.50}"),
            ("{missing} } {", "{missing} } {"),
        ] {
            assert_eq!(fill(subject, &fields), expected);
        }
    }
}
