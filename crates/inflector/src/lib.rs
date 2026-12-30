//! English names shared by Laravel's model macros and string helpers.

extern crate self as laravel;

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;

/// Returns the English plural of the last word in a name.
#[must_use]
pub fn plural(value: &str) -> String {
    static RULES: LazyLock<Rules> = LazyLock::new(|| Rules::new(include_str!("../plural.txt"), true));
    RULES.inflect(value)
}

/// Returns the English singular of the last word in a name.
#[must_use]
pub fn singular(value: &str) -> String {
    static RULES: LazyLock<Rules> = LazyLock::new(|| Rules::new(include_str!("../singular.txt"), false));
    RULES.inflect(value)
}

// Rules and fixtures adapted from Doctrine Inflector 2.1.1 (see LICENSE-Doctrine)...
struct Rules {
    plural: bool,
    words: HashMap<&'static str, &'static str>,
    suffixes: Vec<(Regex, &'static str)>,
}

impl Rules {
    fn new(patterns: &'static str, plural: bool) -> Self {
        let mut words = HashMap::new();
        for line in include_str!("../words.txt").lines() {
            let (one, many) = line.split_once('\t').unwrap_or((line, line));
            let target = if plural { many } else { one };
            // Accept either spelling as input. The first singular wins for ambiguous plurals like axes...
            words.entry(one).or_insert(target);
            words.entry(many).or_insert(target);
        }

        let suffixes = patterns
            .lines()
            .map(|line| {
                let (pattern, replacement) = line.split_once(' ').unwrap_or((line, ""));
                (Regex::new(pattern).expect("a valid English suffix rule"), replacement)
            })
            .collect();
        Self {
            plural,
            words,
            suffixes,
        }
    }

    fn inflect(&self, value: &str) -> String {
        let start = if value.contains(['-', ' ']) && self.words.contains_key(value.to_lowercase().as_str()) {
            0
        } else {
            last_word(value)
        };
        let (stem, word) = value.split_at(start);
        if word.is_empty() || !word.ends_with(|c: char| c.is_ascii_alphanumeric()) {
            return value.to_owned();
        }

        if let Some(acronym) = word.strip_suffix('s')
            && is_acronym(acronym)
        {
            return if self.plural {
                value.to_owned()
            } else {
                format!("{stem}{acronym}")
            };
        }

        let lower = word.to_lowercase();
        let changed = self.change(&lower);
        if changed == lower {
            return value.to_owned();
        }
        if is_acronym(word) {
            if self.plural && value.chars().any(char::is_lowercase) && changed.strip_suffix('s') == Some(&lower) {
                return format!("{stem}{word}s");
            }
            return format!("{stem}{}", changed.to_uppercase());
        }
        if word.starts_with(char::is_uppercase)
            && let Some(first) = changed.chars().next()
        {
            return format!("{stem}{}{}", first.to_uppercase(), &changed[first.len_utf8()..]);
        }
        format!("{stem}{changed}")
    }

    fn change<'a>(&self, word: &'a str) -> Cow<'a, str> {
        if let Some(&target) = self.words.get(word) {
            return Cow::Borrowed(target);
        }
        for (pattern, replacement) in &self.suffixes {
            if let Cow::Owned(changed) = pattern.replace(word, *replacement) {
                return Cow::Owned(changed);
            }
        }
        Cow::Borrowed(word)
    }
}

fn is_acronym(word: &str) -> bool {
    word.chars().count() >= 2 && word.chars().all(char::is_uppercase)
}

fn last_word(value: &str) -> usize {
    let start = value
        .char_indices()
        .rev()
        .find(|(_, c)| !c.is_alphanumeric())
        .map_or(0, |(index, c)| index + c.len_utf8());
    let word = &value[start..];
    let Some((last_upper, c)) = word.char_indices().rev().find(|(_, c)| c.is_uppercase()) else {
        return start;
    };

    let tail = &word[last_upper + c.len_utf8()..];
    if !tail.is_empty() && tail != "s" {
        return start + last_upper;
    }

    let run_start = word[..last_upper]
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_uppercase())
        .last()
        .map_or(last_upper, |(index, _)| index);

    start + run_start
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[test]
    fn english_inflection() {
        for line in include_str!("../english.tsv").lines() {
            let (one, many) = line.split_once('\t').unwrap();
            assert_eq!(plural(one), many, "plural of {one}");
            assert_eq!(singular(many), one, "singular of {many}");
        }
    }

    #[rstest]
    #[case("photo", "photos")]
    #[case("photos", "photos")]
    #[case("hero", "heroes")]
    #[case("quiz", "quizzes")]
    #[case("wolf", "wolves")]
    #[case("category", "categories")]
    #[case("day", "days")]
    #[case("address", "addresses")]
    #[case("box", "boxes")]
    #[case("watch", "watches")]
    #[case("dish", "dishes")]
    #[case("status", "statuses")]
    #[case("analysis", "analyses")]
    #[case("person", "people")]
    #[case("salesperson", "salespeople")]
    #[case("child", "children")]
    #[case("human", "humans")]
    #[case("leaf", "leaves")]
    #[case("sheep", "sheep")]
    #[case("blog-post", "blog-posts")]
    #[case("user_profile", "user_profiles")]
    #[case("BlogPost", "BlogPosts")]
    #[case("Child", "Children")]
    #[case("CHILD", "CHILDREN")]
    #[case("VIDEO", "VIDEOS")]
    #[case("iPhone", "iPhones")]
    #[case("APIs", "APIs")]
    #[case("CPUs", "CPUs")]
    #[case("IDs", "IDs")]
    #[case("UserIDs", "UserIDs")]
    #[case("UserID", "UserIDs")]
    #[case("UserAPI", "UserAPIs")]
    #[case("PhotoURL", "PhotoURLs")]
    #[case("user_ID", "user_IDs")]
    #[case("UserIDS", "UserIDS")]
    #[case("UserSMS", "UserSMS")]
    #[case("UserNEWS", "UserNEWS")]
    #[case("UserBUS", "UserBUSES")]
    #[case("user_CHILD", "user_CHILDREN")]
    #[case("Is", "Are")]
    #[case("UserIs", "UserAre")]
    #[case("AP Is", "AP Are")]
    #[case("", "")]
    fn plurals_follow_english_rules(#[case] value: &str, #[case] expected: &str) {
        assert_eq!(plural(value), expected);
    }

    #[rstest]
    #[case("", "")]
    #[case("monies", "money")]
    #[case("ceremonies", "ceremony")]
    #[case("regatta", "regatta")]
    #[case("axis", "axis")]
    #[case("lens", "lens")]
    #[case("photos", "photo")]
    #[case("photo", "photo")]
    #[case("movies", "movie")]
    #[case("houses", "house")]
    #[case("wolves", "wolf")]
    #[case("user_categories", "user_category")]
    #[case("categories", "category")]
    #[case("addresses", "address")]
    #[case("boxes", "box")]
    #[case("watches", "watch")]
    #[case("statuses", "status")]
    #[case("status", "status")]
    #[case("analyses", "analysis")]
    #[case("people", "person")]
    #[case("salespeople", "salesperson")]
    #[case("blog-posts", "blog-post")]
    #[case("sheep", "sheep")]
    #[case("leaves", "leaf")]
    #[case("BlogPosts", "BlogPost")]
    #[case("Children", "Child")]
    #[case("USERS", "USER")]
    #[case("APIs", "API")]
    #[case("CPUs", "CPU")]
    #[case("SKUs", "SKU")]
    #[case("IDs", "ID")]
    #[case("URLs", "URL")]
    #[case("UserIDs", "UserID")]
    #[case("PhotoURLs", "PhotoURL")]
    #[case("user_IDs", "user_ID")]
    #[case("UserIDS", "UserID")]
    #[case("user_CHILDREN", "user_CHILD")]
    fn singulars_follow_english_rules(#[case] value: &str, #[case] expected: &str) {
        assert_eq!(singular(value), expected);
    }
}
