use std::ops::RangeBounds;

pub(super) fn limit(value: &str, limit: usize, end: &str) -> String {
    match value.char_indices().nth(limit) {
        Some((index, _)) => format!("{}{end}", value[..index].trim_end()),
        None => value.to_owned(),
    }
}

pub(super) fn words(value: &str, words: usize, end: &str) -> String {
    let mut seen = 0;
    let mut in_word = false;
    for (index, c) in value.char_indices() {
        if c.is_whitespace() {
            in_word = false;
        } else if !in_word {
            if seen == words {
                return format!("{}{end}", value[..index].trim_end());
            }
            seen += 1;
            in_word = true;
        }
    }

    value.to_owned()
}

pub(super) fn excerpt(text: &str, phrase: &str, radius: usize) -> Option<String> {
    let (start, end) = find_ignoring_case(text, phrase)?;

    let before = text[..start].trim_start();
    let kept = before
        .char_indices()
        .rev()
        .nth(radius.saturating_sub(1))
        .map_or(0, |(index, _)| index);
    let kept = if radius == 0 { "" } else { before[kept..].trim_start() };
    let before = if kept == before {
        kept.to_owned()
    } else {
        format!("...{kept}")
    };

    let after = text[end..].trim_end();
    let kept = after.char_indices().nth(radius).map_or(after.len(), |(index, _)| index);
    let kept = after[..kept].trim_end();
    let after = if kept == after {
        kept.to_owned()
    } else {
        format!("{kept}...")
    };

    Some(format!("{before}{}{after}", &text[start..end]))
}

fn find_ignoring_case(text: &str, phrase: &str) -> Option<(usize, usize)> {
    let lower = |c: char| c.to_lowercase().next().unwrap_or(c);

    text.char_indices()
        .map(|(index, _)| index)
        .chain([text.len()])
        .find_map(|start| {
            let mut rest = text[start..].char_indices();
            for wanted in phrase.chars() {
                let (_, c) = rest.next()?;
                if lower(c) != lower(wanted) {
                    return None;
                }
            }
            let end = rest.next().map_or(text.len(), |(index, _)| start + index);
            Some((start, end))
        })
}

pub(super) fn mask(value: &str, character: char, range: impl RangeBounds<usize>) -> String {
    let bounds = (range.start_bound().cloned(), range.end_bound().cloned());

    value
        .chars()
        .enumerate()
        .map(|(index, c)| if bounds.contains(&index) { character } else { c })
        .collect()
}

#[derive(Clone, Copy)]
pub(super) enum Side {
    Start,
    End,
    Both,
}

pub(super) fn pad(value: &str, width: usize, pad: char, side: Side) -> String {
    let missing = width.saturating_sub(value.chars().count());
    let (left, right) = match side {
        Side::Start => (missing, 0),
        Side::End => (0, missing),
        Side::Both => (missing / 2, missing - missing / 2),
    };

    let mut padded = String::with_capacity(value.len() + missing * pad.len_utf8());
    padded.extend(std::iter::repeat_n(pad, left));
    padded.push_str(value);
    padded.extend(std::iter::repeat_n(pad, right));
    padded
}

pub(super) fn word_wrap(value: &str, width: usize) -> String {
    value
        .split('\n')
        .map(|line| {
            let mut wrapped = String::with_capacity(line.len());
            let mut length = 0;
            for (index, word) in line.split(' ').enumerate() {
                let word_length = word.chars().count();
                if index > 0 {
                    // Break only after something, so a leading or repeated space doesn't make an empty line...
                    if length > 0 && length + 1 + word_length > width {
                        wrapped.push('\n');
                        length = 0;
                    } else {
                        wrapped.push(' ');
                        length += 1;
                    }
                }
                wrapped.push_str(word);
                length += word_length;
            }
            wrapped
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn squish(value: &str) -> String {
    value
        .split(|c: char| c.is_whitespace() || c == '\u{3164}' || c == '\u{1160}')
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn deduplicate(value: &str, character: char) -> String {
    let mut deduplicated = String::with_capacity(value.len());
    let mut previous = None;
    for c in value.chars() {
        if c != character || previous != Some(character) {
            deduplicated.push(c);
        }
        previous = Some(c);
    }

    deduplicated
}

pub(super) fn swap(value: &str, replacements: &[(&str, &str)]) -> String {
    let mut keys: Vec<&(&str, &str)> = replacements.iter().filter(|(key, _)| !key.is_empty()).collect();
    keys.sort_by_key(|(key, _)| std::cmp::Reverse(key.len()));

    let mut swapped = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(c) = rest.chars().next() {
        match keys.iter().find(|(key, _)| rest.starts_with(key)) {
            Some((key, replacement)) => {
                swapped.push_str(replacement);
                rest = &rest[key.len()..];
            }
            None => {
                swapped.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
    }

    swapped
}

pub(super) fn resembles(value: &str, pattern: &str) -> bool {
    let Some(first) = pattern.find('*') else {
        return value == pattern;
    };
    let Some(value) = value.strip_prefix(&pattern[..first]) else {
        return false;
    };
    let rest = &pattern[first + 1..];
    let Some(last) = rest.rfind('*') else {
        return value.ends_with(rest);
    };
    let Some(value) = value.strip_suffix(&rest[last + 1..]) else {
        return false;
    };

    // Bytes match the same strings as characters: `*` is ASCII, and a literal character's first byte never equals
    // another character's continuation byte, so a match can't start or end inside a character.
    let (pattern, value) = (&pattern.as_bytes()[first..=first + 1 + last], value.as_bytes());

    let (mut p, mut v) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while v < value.len() {
        if p < pattern.len() && pattern[p] == b'*' {
            star = Some((p, v));
            p += 1;
        } else if p < pattern.len() && pattern[p] == value[v] {
            p += 1;
            v += 1;
        } else if let Some((star_p, star_v)) = star {
            p = star_p + 1;
            v = star_v + 1;
            star = Some((star_p, star_v + 1));
        } else {
            return false;
        }
    }

    pattern[p..].iter().all(|&c| c == b'*')
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case("Laravel is a framework", 7, "Laravel...")]
    #[case("Laravel is a framework", 8, "Laravel...")]
    #[case("Laravel", 7, "Laravel")]
    #[case("Laravel", 10, "Laravel")]
    #[case("这是一段中文", 3, "这是一...")]
    #[case("", 3, "")]
    fn limits_cut_characters(#[case] value: &str, #[case] count: usize, #[case] expected: &str) {
        assert_eq!(limit(value, count, "..."), expected);
    }

    #[rstest]
    #[case("Taylor Otwell", 1, "Taylor...")]
    #[case("Taylor Otwell", 2, "Taylor Otwell")]
    #[case("Taylor Otwell", 3, "Taylor Otwell")]
    #[case("Taylor Otwell  ", 2, "Taylor Otwell  ")]
    #[case("  Taylor   Otwell  Laravel", 2, "  Taylor   Otwell...")]
    #[case("Taylor\nOtwell", 1, "Taylor...")]
    #[case("Taylor", 0, "...")]
    fn words_cut_whole_words(#[case] value: &str, #[case] count: usize, #[case] expected: &str) {
        assert_eq!(words(value, count, "..."), expected);
    }

    #[rstest]
    #[case("This is my name", "my", 3, Some("...is my na..."))]
    #[case("This is my name", "name", 3, Some("...my name"))]
    #[case("This is my name", "This", 3, Some("This is..."))]
    #[case("This is my name", "MY", 3, Some("...is my na..."))]
    #[case("This is my name", "my", 100, Some("This is my name"))]
    #[case("This is my name", "", 4, Some("This..."))]
    #[case("This is my name", "my", 0, Some("...my..."))]
    #[case("Ölçü birimi", "birimi", 2, Some("...ü birimi"))]
    #[case("This is my name", "nothing", 3, None)]
    fn excerpts_surround_the_phrase(
        #[case] text: &str,
        #[case] phrase: &str,
        #[case] radius: usize,
        #[case] expected: Option<&str>,
    ) {
        assert_eq!(excerpt(text, phrase, radius).as_deref(), expected);
    }

    #[test]
    fn masks_cover_a_range_of_characters() {
        assert_eq!(mask("taylor@email.com", '*', 3..), "tay*************");
        assert_eq!(mask("taylor@email.com", '*', ..6), "******@email.com");
        assert_eq!(mask("taylor@email.com", '*', 2..=4), "ta***r@email.com");
        assert_eq!(mask("这是一段中文", '*', 1..3), "这**段中文");
        assert_eq!(mask("short", '*', 10..), "short");
    }

    #[test]
    fn padding_fills_to_a_width_in_characters() {
        assert_eq!(pad("Alien", 10, '-', Side::Start), "-----Alien");
        assert_eq!(pad("Alien", 10, '-', Side::End), "Alien-----");
        assert_eq!(pad("Alien", 10, '_', Side::Both), "__Alien___");
        assert_eq!(pad("❤MultiByte☆", 13, '❤', Side::Both), "❤❤MultiByte☆❤");
        assert_eq!(pad("Alien", 3, '-', Side::Start), "Alien");
    }

    #[rstest]
    #[case("The quick brown fox", 10, "The quick\nbrown fox")]
    #[case("A very long woooooooooooord.", 8, "A very\nlong\nwoooooooooooord.")]
    #[case("Hello\nthe world", 5, "Hello\nthe\nworld")]
    #[case("Short", 20, "Short")]
    #[case(" indented line", 8, " indented\nline")]
    #[case("two  spaces", 3, "two\n spaces")]
    fn word_wrap_breaks_lines_at_spaces(#[case] value: &str, #[case] width: usize, #[case] expected: &str) {
        assert_eq!(word_wrap(value, width), expected);
    }

    #[rstest]
    #[case(" laravel   php  framework ", "laravel php framework")]
    #[case("laravel\t\tphp\n\nframework", "laravel php framework")]
    #[case("laravel\u{3164}\u{1160}php", "laravel php")]
    #[case("", "")]
    fn squish_collapses_whitespace(#[case] value: &str, #[case] expected: &str) {
        assert_eq!(squish(value), expected);
    }

    #[test]
    fn deduplicate_collapses_runs_of_one_character() {
        assert_eq!(
            deduplicate(" laravel   php  framework ", ' '),
            " laravel php framework "
        );
        assert_eq!(deduplicate("whaaat", 'a'), "what");
        assert_eq!(deduplicate("/some//odd//path/", '/'), "/some/odd/path/");
        assert_eq!(deduplicate("ムだだム", 'だ'), "ムだム");
    }

    #[test]
    fn swaps_replace_every_key_once_preferring_longer_keys() {
        let swapped = swap("Tacos are great!", &[("Tacos", "Burritos"), ("great", "fantastic")]);
        assert_eq!(swapped, "Burritos are fantastic!");
        assert_eq!(swap("ab", &[("a", "b"), ("b", "a")]), "ba");
        assert_eq!(swap("abc", &[("a", "x"), ("ab", "y")]), "yc");
        assert_eq!(swap("abc", &[("", "x")]), "abc");
    }

    #[rstest]
    #[case("/", "/", true)]
    #[case("/", " /", false)]
    #[case("*/", "/a/", true)]
    #[case("*/", "/", true)]
    #[case("/*", "/", true)]
    #[case("*", "anything", true)]
    #[case("*", "", true)]
    #[case("git *", "git log\nmain", true)]
    #[case("foo/*/baz", "foo/bar/baz", true)]
    #[case("foo/*/baz", "foo/bar/qux", false)]
    #[case("*.dev", "app.test.dev", true)]
    #[case("a*b*c", "aXbYc", true)]
    #[case("a*b*c", "aXbY", false)]
    #[case("Foo", "foo", false)]
    #[case("blah/baz", "blah/baz/foo", false)]
    #[case("ä*", "ä/", true)]
    #[case("a*a", "a", false)]
    #[case("a**b", "ab", true)]
    #[case("a*b*c", "ac", false)]
    #[case("*.sku", "0.sku", true)]
    #[case("*.sku", "0.note", false)]
    fn patterns_match_with_wildcards(#[case] pattern: &str, #[case] value: &str, #[case] expected: bool) {
        assert_eq!(resembles(value, pattern), expected);
    }
}
