use std::fmt;

/// Escape text for HTML content and quoted attributes.
pub fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    escape_into(text, &mut escaped);

    escaped
}

/// Escape text onto the end of some markup.
pub fn escape_into(text: &str, markup: &mut String) {
    let _ = write_escaped(text, markup);
}

/// Escape text straight into a writer, such as a template's output, without building a string first.
///
/// # Errors
///
/// Fails when the writer fails.
pub fn write_escaped<W: fmt::Write + ?Sized>(text: &str, out: &mut W) -> fmt::Result {
    let mut start = 0;
    for (index, byte) in text.bytes().enumerate() {
        let entity = match byte {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            b'\'' => "&#039;",
            _ => continue,
        };

        out.write_str(&text[start..index])?;
        out.write_str(entity)?;
        start = index + 1;
    }

    out.write_str(&text[start..])
}

/// An element's start tag. The name and the attributes' names are in lowercase, and the attributes' values are decoded.
#[derive(Debug)]
pub struct StartTag {
    pub name: String,
    pub attributes: Vec<(String, String)>,
    /// Whether the tag ends with `/>`.
    pub self_closed: bool,
}

/// Read a start tag after its `<`: the tag, and what follows it.
pub fn start_tag(tag: &str) -> (StartTag, &str) {
    let name_end = tag
        .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
        .unwrap_or(tag.len());
    let mut start_tag = StartTag {
        name: tag[..name_end].to_ascii_lowercase(),
        attributes: Vec::new(),
        self_closed: false,
    };
    let mut rest = &tag[name_end..];

    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix("/>") {
            start_tag.self_closed = true;
            return (start_tag, after);
        }
        if let Some(after) = rest.strip_prefix('>') {
            return (start_tag, after);
        }
        if rest.is_empty() {
            return (start_tag, rest);
        }
        if let Some(after) = rest.strip_prefix('/') {
            rest = after;
            continue;
        }

        let (name, value, after) = attribute(rest);
        if !name.is_empty() {
            start_tag.attributes.push((name, value));
        }
        rest = after;
    }
}

/// Read an attribute: its name in lowercase, its decoded value, and what follows it.
fn attribute(markup: &str) -> (String, String, &str) {
    let name_end = markup
        .find(|c: char| c.is_whitespace() || matches!(c, '=' | '>' | '/'))
        .unwrap_or(markup.len());
    let name = markup[..name_end].to_ascii_lowercase();
    let rest = markup[name_end..].trim_start();
    let Some(rest) = rest.strip_prefix('=') else {
        return (name, String::new(), rest);
    };

    let rest = rest.trim_start();
    let (value, after) = match rest.chars().next() {
        Some(quote @ ('"' | '\'')) => {
            let inner = &rest[1..];
            let end = inner.find(quote).unwrap_or(inner.len());
            (&inner[..end], inner.get(end + 1..).unwrap_or(""))
        }
        _ => rest.split_at(rest.find(|c: char| c.is_whitespace() || c == '>').unwrap_or(rest.len())),
    };

    (name, decode(value), after)
}

/// Decode character references: numeric ones, and the named ones email markup uses.
pub fn decode(text: &str) -> String {
    let mut decoded = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        decoded.push_str(&rest[..start]);
        rest = &rest[start..];
        let reference = rest[1..]
            .find(';')
            .filter(|end| *end <= 10)
            .and_then(|end| character(&rest[1..=end]).map(|c| (c, end + 2)));
        match reference {
            Some((c, length)) => {
                decoded.push(c);
                rest = &rest[length..];
            }
            None => {
                decoded.push('&');
                rest = &rest[1..];
            }
        }
    }
    decoded.push_str(rest);
    decoded
}

fn character(name: &str) -> Option<char> {
    if let Some(number) = name.strip_prefix('#') {
        let code = match number.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => number.parse().ok()?,
        };
        return char::from_u32(code);
    }

    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        "copy" => '©',
        "reg" => '®',
        "trade" => '™',
        "mdash" => '—',
        "ndash" => '–',
        "hellip" => '…',
        "lsquo" => '‘',
        "rsquo" => '’',
        "ldquo" => '“',
        "rdquo" => '”',
        "laquo" => '«',
        "raquo" => '»',
        "bull" => '•',
        "middot" => '·',
        "euro" => '€',
        "pound" => '£',
        _ => return None,
    })
}

/// Whether a name is an attribute name, as HTML defines it. The name may hold
/// anything except controls, spaces, quotes, `>`, `/`, `=` and noncharacters.
pub fn is_attribute_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().all(|character| {
            let code = character as u32;
            !character.is_control()
                && !matches!(character, ' ' | '"' | '\'' | '>' | '/' | '=')
                && !(0xFDD0..=0xFDEF).contains(&code)
                && code & 0xFFFE != 0xFFFE
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_markup_and_quotes() {
        assert_eq!(
            escape(r#"<a href="x">Tom & Jerry's</a>"#),
            "&lt;a href=&quot;x&quot;&gt;Tom &amp; Jerry&#039;s&lt;/a&gt;"
        );
    }

    #[test]
    fn writes_escaped_text_onto_a_writer() {
        let mut markup = String::from("<p>");
        write_escaped("Crème & <brûlée>", &mut markup).unwrap();
        write_escaped("", &mut markup).unwrap();

        assert_eq!(markup, "<p>Crème &amp; &lt;brûlée&gt;");
    }
}
