//! `laravel::str`, which the `laravel-rust` package documents.

use std::ops::RangeBounds;

mod case;
mod random;
mod text;
mod ulid_type;

#[doc(hidden)]
pub use self::random::try_random;
pub use self::random::{password, random, ulid, uuid, uuid7};
pub use self::ulid_type::Ulid;
pub use uuid::Uuid;

/// String helpers for every `str`, such as case conversions, slugs, substrings, shortening,
/// padding, and plurals.
///
/// ```
/// use laravel::str::Str;
///
/// let name = String::from("Blog Post Title");
///
/// assert_eq!(name.snake(), "blog_post_title");
/// assert_eq!(name.camel(), "blogPostTitle");
/// assert_eq!("app/Http/Kernel.rs".after_last("/"), "Kernel.rs");
/// ```
///
/// Lengths, positions, and widths count characters, not bytes.
pub trait Str: sealed::Sealed {
    /// Converts the string to snake case, splitting words before each capital letter and at
    /// whitespace.
    ///
    /// `BlogPostTitle` and `Blog Post Title` both become `blog_post_title`. A string of lowercase
    /// letters stays as it is.
    #[must_use]
    fn snake(&self) -> String;

    /// Converts the string to kebab case, so `BlogPostTitle` becomes `blog-post-title`.
    #[must_use]
    fn kebab(&self) -> String;

    /// Converts the string to studly case, also called Pascal case, splitting words at whitespace,
    /// `-`, and `_`. `blog_post_title` becomes `BlogPostTitle`.
    #[must_use]
    fn studly(&self) -> String;

    /// Converts the string to camel case, so `blog_post_title` becomes `blogPostTitle`.
    #[must_use]
    fn camel(&self) -> String;

    /// Returns a URL-friendly slug with words joined by `-`.
    ///
    /// `Hello World!` becomes `hello-world`, and `user@host` becomes `user-at-host`. The slug keeps
    /// letters and digits as they are, accents included, and drops other characters.
    #[must_use]
    fn slug(&self) -> String;

    /// Returns a slug with words joined by `separator`, so `"Hello World".slug_with("_")` returns
    /// `hello_world`.
    #[must_use]
    fn slug_with(&self, separator: &str) -> String;

    /// Converts the string to title case, with each word's first letter in uppercase and the rest
    /// in lowercase, so `a nice title` becomes `A Nice Title`.
    ///
    /// A word starts after any character that isn't a letter, a digit, or an apostrophe, so
    /// `o'neil's first-class` becomes `O'neil's First-Class`.
    #[must_use]
    fn title(&self) -> String;

    /// Splits the string into words at whitespace, `-`, `_`, and capitals, then joins them with
    /// spaces in title case.
    ///
    /// `email_notification_sent` and `EmailNotificationSent` both become `Email Notification Sent`.
    #[must_use]
    fn headline(&self) -> String;

    /// Converts the first letter to uppercase, so `taylor otwell` becomes `Taylor otwell`.
    #[must_use]
    fn upper_first(&self) -> String;

    /// Converts the first letter to lowercase, so `Taylor` becomes `taylor`.
    #[must_use]
    fn lower_first(&self) -> String;

    /// Splits the string before each uppercase letter, so `laravelFramework` becomes
    /// `["laravel", "Framework"]`.
    #[must_use]
    fn split_upper(&self) -> Vec<&str>;

    /// Returns the plural of an English word, or of the last word in a name, keeping its case.
    ///
    /// `post` becomes `posts`, `child` becomes `children`, and `BlogPost` becomes `BlogPosts`. A
    /// word that's already plural stays as it is. So do uncountable words, such as `sheep`, and
    /// words that end in a letter outside ASCII, such as `café`.
    #[must_use]
    fn plural(&self) -> String;

    /// Returns the singular of an English word, or of the last word in a name, following the same
    /// rules as [`plural`](Self::plural). `categories` becomes `category`.
    #[must_use]
    fn singular(&self) -> String;

    /// Transliterates the string to ASCII, so `Ünïcödé` becomes `Unicode`.
    #[must_use]
    fn ascii(&self) -> String;

    /// Returns what follows the first `search`, or the whole string when it doesn't contain
    /// `search`. `"app/Http/Kernel".after("/")` returns `Http/Kernel`.
    #[must_use]
    fn after(&self, search: &str) -> &str;

    /// Returns what follows the last `search`, or the whole string when it doesn't contain
    /// `search`. `"app/Http/Kernel".after_last("/")` returns `Kernel`.
    #[must_use]
    fn after_last(&self, search: &str) -> &str;

    /// Returns what comes before the first `search`, or the whole string when it doesn't contain
    /// `search`. `"app/Http/Kernel".before("/")` returns `app`.
    #[must_use]
    fn before(&self, search: &str) -> &str;

    /// Returns what comes before the last `search`, or the whole string when it doesn't contain
    /// `search`. `"app/Http/Kernel".before_last("/")` returns `app/Http`.
    #[must_use]
    fn before_last(&self, search: &str) -> &str;

    /// Returns what's between the first `from` and the last `to` after it, so
    /// `"[a] and [b]".between("[", "]")` returns `a] and [b`.
    ///
    /// It returns the whole string when `from` or `to` is empty.
    #[must_use]
    fn between(&self, from: &str, to: &str) -> &str;

    /// Returns what's between the first `from` and the first `to` after it, so
    /// `"[a] and [b]".between_first("[", "]")` returns `a`.
    #[must_use]
    fn between_first(&self, from: &str, to: &str) -> &str;

    /// Removes one `prefix` from the start of the string, if it's there, so
    /// `"https://laravel.com".chop_start("https://")` returns `laravel.com`.
    #[must_use]
    fn chop_start(&self, prefix: &str) -> &str;

    /// Removes one `suffix` from the end of the string, if it's there, so
    /// `"app/Models/Photograph.rs".chop_end(".rs")` returns `app/Models/Photograph`.
    #[must_use]
    fn chop_end(&self, suffix: &str) -> &str;

    /// Returns the first `count` characters, so `"Build something amazing!".take(5)` returns
    /// `Build`.
    #[must_use]
    fn take(&self, count: usize) -> &str;

    /// Makes the string start with a single `prefix`. `"this/string".start("/")` and
    /// `"//this/string".start("/")` both return `/this/string`.
    #[must_use]
    fn start(&self, prefix: &str) -> String;

    /// Makes the string end with a single `cap`. `"this/string".finish("/")` and
    /// `"this/string//".finish("/")` both return `this/string/`.
    #[must_use]
    fn finish(&self, cap: &str) -> String;

    /// Replaces the last `search`, so `"the fox the dog".replace_last("the", "a")` returns
    /// `the fox a dog`.
    #[must_use]
    fn replace_last(&self, search: &str, replace: &str) -> String;

    /// Replaces `search` only when the string starts with it, so
    /// `"Hello World".replace_start("Hello", "Laravel")` returns `Laravel World`.
    #[must_use]
    fn replace_start(&self, search: &str, replace: &str) -> String;

    /// Replaces `search` only when the string ends with it, so
    /// `"Hello World".replace_end("World", "Laravel")` returns `Hello Laravel`.
    #[must_use]
    fn replace_end(&self, search: &str, replace: &str) -> String;

    /// Replaces each key with its value in a single pass, trying longer keys first, so a
    /// replacement is never replaced again.
    ///
    /// `"Tacos are great!".swap(&[("Tacos", "Burritos"), ("great", "fantastic")])` returns
    /// `Burritos are fantastic!`.
    #[must_use]
    fn swap(&self, replacements: &[(&str, &str)]) -> String;

    /// Returns whether the string matches a pattern in which `*` stands for any characters,
    /// including none. `"posts/1/edit".resembles("posts/*")` returns `true`.
    ///
    /// Matching is case-sensitive.
    #[must_use]
    fn resembles(&self, pattern: &str) -> bool;

    /// Cuts the string to `limit` characters and ends it with `...` when it was longer, so
    /// `"The quick brown fox".limit(9)` returns `The quick...`.
    ///
    /// The `...` doesn't count toward the limit, and `limit` trims whitespace before it.
    #[must_use]
    fn limit(&self, limit: usize) -> String;

    /// Cuts the string to `limit` characters and ends it with `end` when it was longer.
    #[must_use]
    fn limit_with(&self, limit: usize, end: &str) -> String;

    /// Cuts the string to `words` words and ends it with `...` when there were more, so
    /// `"Perfectly balanced, as all things should be.".words(3)` returns
    /// `Perfectly balanced, as...`.
    #[must_use]
    fn words(&self, words: usize) -> String;

    /// Cuts the string to `words` words and ends it with `end` when there were more.
    #[must_use]
    fn words_with(&self, words: usize, end: &str) -> String;

    /// Returns the number of words, counting words separated by whitespace.
    #[must_use]
    fn word_count(&self) -> usize;

    /// Returns the text around the first match of `phrase`, ignoring case, with up to `radius`
    /// characters on each side and `...` where the text is cut.
    ///
    /// `"This is my name".excerpt("my", 3)` returns `...is my na...`. It returns `None` when the
    /// string doesn't contain `phrase`.
    #[must_use]
    fn excerpt(&self, phrase: &str, radius: usize) -> Option<String>;

    /// Breaks the string into lines at spaces, so each line is at most `width` characters where
    /// its words allow. A word longer than `width` gets a line of its own.
    #[must_use]
    fn word_wrap(&self, width: usize) -> String;

    /// Trims the string and replaces each run of whitespace with a single space, so
    /// `"  laravel   framework "` becomes `laravel framework`.
    #[must_use]
    fn squish(&self) -> String;

    /// Replaces each run of `character` with a single `character`, so
    /// `"The   Laravel   Framework".deduplicate(' ')` returns `The Laravel Framework`.
    #[must_use]
    fn deduplicate(&self, character: char) -> String;

    /// Replaces the characters in `range` with `character`, so
    /// `"taylor@example.com".mask('*', 3..)` returns `tay***************`.
    ///
    /// The range counts characters, and `mask` ignores positions past the end.
    #[must_use]
    fn mask(&self, character: char, range: impl RangeBounds<usize>) -> String;

    /// Pads the start of the string with `pad` to `width` characters, so
    /// `"42".pad_start(5, '0')` returns `00042`.
    #[must_use]
    fn pad_start(&self, width: usize, pad: char) -> String;

    /// Pads the end of the string with `pad` to `width` characters.
    #[must_use]
    fn pad_end(&self, width: usize, pad: char) -> String;

    /// Pads both sides of the string with `pad` to `width` characters, putting any extra character
    /// at the end. `"James".pad_both(10, '_')` returns `__James___`.
    #[must_use]
    fn pad_both(&self, width: usize, pad: char) -> String;

    /// Returns only the string's ASCII digits, so `"(555) 123-4567".digits()` returns `5551234567`.
    #[must_use]
    fn digits(&self) -> String;
}

impl Str for str {
    fn snake(&self) -> String {
        case::delimited(self, '_')
    }

    fn kebab(&self) -> String {
        case::delimited(self, '-')
    }

    fn studly(&self) -> String {
        self.split(|c: char| c == '-' || c == '_' || c.is_whitespace())
            .map(case::upper_first)
            .collect()
    }

    fn camel(&self) -> String {
        case::lower_first(&self.studly())
    }

    fn slug(&self) -> String {
        self.slug_with("-")
    }

    fn slug_with(&self, separator: &str) -> String {
        case::slug(self, separator)
    }

    fn title(&self) -> String {
        case::title(self)
    }

    fn headline(&self) -> String {
        case::headline(self)
    }

    fn upper_first(&self) -> String {
        case::upper_first(self)
    }

    fn lower_first(&self) -> String {
        case::lower_first(self)
    }

    fn split_upper(&self) -> Vec<&str> {
        case::split_upper(self)
    }

    fn plural(&self) -> String {
        laravel_inflector::plural(self)
    }

    fn singular(&self) -> String {
        laravel_inflector::singular(self)
    }

    fn ascii(&self) -> String {
        deunicode::deunicode(self)
    }

    fn after(&self, search: &str) -> &str {
        if search.is_empty() {
            return self;
        }
        self.split_once(search).map_or(self, |(_, after)| after)
    }

    fn after_last(&self, search: &str) -> &str {
        if search.is_empty() {
            return self;
        }
        self.rsplit_once(search).map_or(self, |(_, after)| after)
    }

    fn before(&self, search: &str) -> &str {
        if search.is_empty() {
            return self;
        }
        self.split_once(search).map_or(self, |(before, _)| before)
    }

    fn before_last(&self, search: &str) -> &str {
        if search.is_empty() {
            return self;
        }
        self.rsplit_once(search).map_or(self, |(before, _)| before)
    }

    fn between(&self, from: &str, to: &str) -> &str {
        if from.is_empty() || to.is_empty() {
            return self;
        }
        self.after(from).before_last(to)
    }

    fn between_first(&self, from: &str, to: &str) -> &str {
        if from.is_empty() || to.is_empty() {
            return self;
        }
        self.after(from).before(to)
    }

    fn chop_start(&self, prefix: &str) -> &str {
        self.strip_prefix(prefix).unwrap_or(self)
    }

    fn chop_end(&self, suffix: &str) -> &str {
        self.strip_suffix(suffix).unwrap_or(self)
    }

    fn take(&self, count: usize) -> &str {
        self.char_indices().nth(count).map_or(self, |(index, _)| &self[..index])
    }

    fn start(&self, prefix: &str) -> String {
        if prefix.is_empty() {
            return self.to_owned();
        }
        format!("{prefix}{}", self.trim_start_matches(prefix))
    }

    fn finish(&self, cap: &str) -> String {
        if cap.is_empty() {
            return self.to_owned();
        }
        format!("{}{cap}", self.trim_end_matches(cap))
    }

    fn replace_last(&self, search: &str, replace: &str) -> String {
        match self.rfind(search).filter(|_| !search.is_empty()) {
            Some(index) => format!("{}{replace}{}", &self[..index], &self[index + search.len()..]),
            None => self.to_owned(),
        }
    }

    fn replace_start(&self, search: &str, replace: &str) -> String {
        match self.strip_prefix(search).filter(|_| !search.is_empty()) {
            Some(rest) => format!("{replace}{rest}"),
            None => self.to_owned(),
        }
    }

    fn replace_end(&self, search: &str, replace: &str) -> String {
        match self.strip_suffix(search).filter(|_| !search.is_empty()) {
            Some(rest) => format!("{rest}{replace}"),
            None => self.to_owned(),
        }
    }

    fn swap(&self, replacements: &[(&str, &str)]) -> String {
        text::swap(self, replacements)
    }

    fn resembles(&self, pattern: &str) -> bool {
        text::resembles(self, pattern)
    }

    fn limit(&self, limit: usize) -> String {
        self.limit_with(limit, "...")
    }

    fn limit_with(&self, limit: usize, end: &str) -> String {
        text::limit(self, limit, end)
    }

    fn words(&self, words: usize) -> String {
        self.words_with(words, "...")
    }

    fn words_with(&self, words: usize, end: &str) -> String {
        text::words(self, words, end)
    }

    fn word_count(&self) -> usize {
        self.split_whitespace().count()
    }

    fn excerpt(&self, phrase: &str, radius: usize) -> Option<String> {
        text::excerpt(self, phrase, radius)
    }

    fn word_wrap(&self, width: usize) -> String {
        text::word_wrap(self, width)
    }

    fn squish(&self) -> String {
        text::squish(self)
    }

    fn deduplicate(&self, character: char) -> String {
        text::deduplicate(self, character)
    }

    fn mask(&self, character: char, range: impl RangeBounds<usize>) -> String {
        text::mask(self, character, range)
    }

    fn pad_start(&self, width: usize, pad: char) -> String {
        text::pad(self, width, pad, text::Side::Start)
    }

    fn pad_end(&self, width: usize, pad: char) -> String {
        text::pad(self, width, pad, text::Side::End)
    }

    fn pad_both(&self, width: usize, pad: char) -> String {
        text::pad(self, width, pad, text::Side::Both)
    }

    fn digits(&self) -> String {
        self.chars().filter(char::is_ascii_digit).collect()
    }
}

mod sealed {
    pub trait Sealed {}

    impl Sealed for str {}
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case("LaravelPHPFramework", "laravel_p_h_p_framework")]
    #[case("LaravelPhpFramework", "laravel_php_framework")]
    #[case("Laravel Php Framework", "laravel_php_framework")]
    #[case("Laravel    Php      Framework   ", "laravel_php_framework")]
    #[case("LaravelPhpFramework_", "laravel_php_framework_")]
    #[case("laravel php Framework", "laravel_php_framework")]
    #[case("laravel php FrameWork", "laravel_php_frame_work")]
    #[case("foo-bar", "foo-bar")]
    #[case("Foo-Bar", "foo-_bar")]
    #[case("Foo_Bar", "foo__bar")]
    #[case("ŻółtaŁódka", "żółtałódka")]
    #[case("userName", "user_name")]
    #[case("lowercase", "lowercase")]
    #[case("", "")]
    fn snake_case_splits_words_before_capitals(#[case] value: &str, #[case] expected: &str) {
        assert_eq!(value.snake(), expected);
    }

    #[rstest]
    #[case("LaravelPhpFramework", "laravel-php-framework")]
    #[case("Laravel Php Framework", "laravel-php-framework")]
    #[case("Laravel ❤ Php Framework", "laravel❤-php-framework")]
    #[case("", "")]
    fn kebab_case_joins_words_with_dashes(#[case] value: &str, #[case] expected: &str) {
        assert_eq!(value.kebab(), expected);
    }

    #[rstest]
    #[case("laravel_p_h_p_framework", "LaravelPHPFramework")]
    #[case("laravel_php_framework", "LaravelPhpFramework")]
    #[case("laravel-phP-framework", "LaravelPhPFramework")]
    #[case("laravel  -_-  php   -_-   framework   ", "LaravelPhpFramework")]
    #[case("fooBar", "FooBar")]
    #[case("foo-barBaz", "FooBarBaz")]
    #[case("foo-bar_baz", "FooBarBaz")]
    #[case("öffentliche-überraschungen", "ÖffentlicheÜberraschungen")]
    #[case("❤ multi-byte☆", "❤MultiByte☆")]
    #[case("laravel rocks!", "LaravelRocks!")]
    fn studly_case_capitalizes_each_word(#[case] value: &str, #[case] expected: &str) {
        assert_eq!(value.studly(), expected);
    }

    #[rstest]
    #[case("Laravel_p_h_p_framework", "laravelPHPFramework")]
    #[case("Laravel-phP-framework", "laravelPhPFramework")]
    #[case("Laravel  -_-  php   -_-   framework   ", "laravelPhpFramework")]
    #[case("FooBar", "fooBar")]
    #[case("Foo-barBaz", "fooBarBaz")]
    #[case("", "")]
    #[case("LARAVEL_PHP_FRAMEWORK", "lARAVELPHPFRAMEWORK")]
    #[case("   laravel   php   framework   ", "laravelPhpFramework")]
    #[case("foo1_bar", "foo1Bar")]
    #[case("1 foo bar", "1FooBar")]
    #[case("Über uns", "überUns")]
    #[case("Élan-vital", "élanVital")]
    fn camel_case_lowers_the_first_letter(#[case] value: &str, #[case] expected: &str) {
        assert_eq!(value.camel(), expected);
    }

    #[rstest]
    #[case("hello world", "-", "hello-world")]
    #[case("hello-world", "-", "hello-world")]
    #[case("hello_world", "-", "hello-world")]
    #[case("hello_world", "_", "hello_world")]
    #[case("hello-world", "_", "hello_world")]
    #[case("user@host", "-", "user-at-host")]
    #[case("سلام دنیا", "-", "سلام-دنیا")]
    #[case("some text", "", "sometext")]
    #[case("", "-", "")]
    #[case("  Hello,   World!  ", "-", "hello-world")]
    #[case("My App!", "_", "my_app")]
    #[case("Laravel's App", "_", "laravels_app")]
    fn slugs_keep_letters_and_digits_in_separated_words(
        #[case] value: &str,
        #[case] separator: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(value.slug_with(separator), expected);
    }

    #[rstest]
    #[case("app/Http/Kernel", "/", "Http/Kernel", "Kernel", "app", "app/Http")]
    #[case("hannah", "n", "nah", "ah", "ha", "han")]
    #[case("hannah", "xxxx", "hannah", "hannah", "hannah", "hannah")]
    #[case("hannah", "", "hannah", "hannah", "hannah", "hannah")]
    #[case("ééé hannah", "n", "nah", "ah", "ééé ha", "ééé han")]
    fn substrings_around_a_search(
        #[case] value: &str,
        #[case] search: &str,
        #[case] after: &str,
        #[case] after_last: &str,
        #[case] before: &str,
        #[case] before_last: &str,
    ) {
        assert_eq!(value.after(search), after);
        assert_eq!(value.after_last(search), after_last);
        assert_eq!(value.before(search), before);
        assert_eq!(value.before_last(search), before_last);
    }

    #[test]
    fn between_finds_the_text_inside_delimiters() {
        assert_eq!("[a] and [b]".between("[", "]"), "a] and [b");
        assert_eq!("[a] and [b]".between_first("[", "]"), "a");
        assert_eq!("abc".between("", "c"), "abc");
        assert_eq!("abc".between("x", "c"), "ab");
        assert_eq!("hannah".between("ha", "ah"), "nn");
    }

    #[test]
    fn prefixes_and_suffixes_are_added_or_removed_once() {
        assert_eq!("//this/string".start("/"), "/this/string");
        assert_eq!("this/string".start("/"), "/this/string");
        assert_eq!("this/string//".finish("/"), "this/string/");
        assert_eq!("this/string".finish("/"), "this/string/");
        assert_eq!("http://http://x".chop_start("http://"), "http://x");
        assert_eq!("file.rs.rs".chop_end(".rs"), "file.rs");
        assert_eq!("file".chop_end(".rs"), "file");
        assert_eq!("这是一段中文".take(2), "这是");
        assert_eq!("abc".take(10), "abc");
    }

    #[test]
    fn replacements_target_the_last_start_or_end() {
        assert_eq!("the fox the dog".replace_last("the", "a"), "the fox a dog");
        assert_eq!("Hello World Hello".replace_start("Hello", "Hi"), "Hi World Hello");
        assert_eq!("World Hello".replace_start("Hello", "Hi"), "World Hello");
        assert_eq!(
            "Hello World World".replace_end("World", "Laravel"),
            "Hello World Laravel"
        );
        assert_eq!("abc".replace_last("", "x"), "abc");
    }

    #[test]
    fn small_helpers_work_on_characters() {
        assert_eq!("taylor otwell".upper_first(), "Taylor otwell");
        assert_eq!("Élan".lower_first(), "élan");
        assert_eq!("(555) 123-4567".digits(), "5551234567");
        assert_eq!("Ünïcödé".ascii(), "Unicode");
        assert_eq!(" Hello   world \n".word_count(), 2);
        assert_eq!("42".pad_start(5, '0'), "00042");
    }
}
