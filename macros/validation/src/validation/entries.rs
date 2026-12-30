//! The entries of a field's `#[validate(..)]` attributes, and the rules they collect.

use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote};
use syn::ext::IdentExt;
use syn::parse::ParseStream;
use syn::{Expr, LitStr, Token, Type};

use super::builtins::{Arguments, BUILTINS, Builtin, DISTINCT_BY, check_identifier};
use super::optional;
use super::settings::STRUCT_SETTINGS;
use crate::syntax::is_named;

/// Whether rules check a field or each item of a list field.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Scope {
    Field,
    Item,
}

/// The value that rules check.
#[derive(Clone, Copy)]
pub(super) struct Target<'a> {
    pub(super) scope: Scope,
    pub(super) field: &'a syn::Field,
    /// The checked value's type, without `Option`.
    pub(super) ty: &'a Type,
    /// The Rust names of the struct's fields, which rules that name another field may reference.
    pub(super) fields: &'a [String],
}

impl Target<'_> {
    /// The column a database rule checks unless it names one: the field's Rust name.
    pub(super) fn column(self) -> syn::Result<String> {
        let ident = self.field.ident.as_ref().expect("named field");
        let column = ident.to_string().trim_start_matches("r#").to_owned();
        check_identifier(&LitStr::new(&column, ident.span())).map_err(|_| {
            syn::Error::new(
                ident.span(),
                format!("`{column}` isn't a column name; name the column, as in `unique(\"table\", \"column\")`"),
            )
        })?;
        Ok(column)
    }
}

/// Presentation settings chained onto `each` or `each(...)`, such as `.label("tag")` and
/// `.invalid("Enter a valid tag.")`.
#[derive(Default)]
pub(super) struct ItemSettings {
    pub(super) label: Option<LitStr>,
    pub(super) invalid: Option<LitStr>,
}

impl ItemSettings {
    pub(super) fn presentation(&self, name: &str) -> TokenStream {
        let label = self.label.as_ref().map(|label| quote!(.item_label(#name, #label)));
        let invalid = self
            .invalid
            .as_ref()
            .map(|invalid| quote!(.item_invalid(#name, #invalid)));
        quote!(#label #invalid)
    }
}

/// What validates a field's children.
pub(super) enum Children {
    /// `nested`: the field's type validates it as an object.
    Nested,
    /// `each`: the item type validates each item of the list.
    Each(ItemSettings),
    /// `each(rule, ...)`: these rules validate each item of the list.
    Values(Vec<Entry>, ItemSettings),
}

pub(super) enum Entry {
    Builtin(&'static Builtin, syn::Ident, TokenStream),
    Custom(Expr, Option<LitStr>),
    Children(Span, Children),
    Label(LitStr),
    Invalid(LitStr),
}

impl Entry {
    /// Parse comma-separated entries whose rules check `target`.
    pub(super) fn parse_list(input: ParseStream<'_>, target: Target<'_>) -> syn::Result<Vec<Self>> {
        let mut entries = Vec::new();
        while !input.is_empty() {
            entries.push(Self::parse(input, target)?);
            if input.is_empty() {
                break;
            }
            input.parse::<Token![,]>()?;
        }
        Ok(entries)
    }

    fn parse(input: ParseStream<'_>, target: Target<'_>) -> syn::Result<Self> {
        let lookahead = input.fork();
        if let Ok(ident) = lookahead.call(syn::Ident::parse_any)
            && !lookahead.peek(Token![::])
        {
            let ident = ident.unraw();
            let name = ident.to_string();
            if let Some(rule) = BUILTINS.iter().find(|rule| rule.name == name) {
                input.call(syn::Ident::parse_any)?;
                let compares_items = rule.name == "distinct";
                if compares_items && is_scalar(target.ty) {
                    return Err(syn::Error::new(
                        ident.span(),
                        "`distinct` compares the items of a list, so it goes on the `Vec` or map field; to compare one field across the items, name it there, as in `distinct(email)`",
                    ));
                }
                let rule = if compares_items && input.peek(syn::token::Paren) {
                    DISTINCT_BY
                } else {
                    rule
                };
                let mut tokens = rule.arguments.parse(&ident, input, target)?;
                if let Some(message) = parse_chained_message(input)? {
                    if rule.name == "bail" {
                        return Err(syn::Error::new_spanned(message, "`bail` doesn't fail with a message"));
                    }
                    tokens = quote!(#tokens.message(#message));
                }
                return Ok(Self::Builtin(rule, ident, tokens));
            }
            if let Some(entry) = Self::parse_setting(&ident, input, target)? {
                return Ok(entry);
            }
            if name == "messages" {
                return Err(syn::Error::new(
                    ident.span(),
                    "attach `.message(\"...\")` to each rule, or use `invalid = \"...\"` for type errors",
                ));
            }
            if STRUCT_SETTINGS.contains(&name.as_str()) {
                return Err(syn::Error::new(
                    ident.span(),
                    format!("`{name}` configures the struct, so it belongs in `#[validate(..)]` above the struct"),
                ));
            }
            // `in` is a keyword, so it can't start a custom rule's expression...
            if name == "in" {
                return Err(unknown_rule(&ident));
            }
        }
        let expression: Expr = input.parse()?;
        if let Expr::Assign(assign) = &expression {
            return Err(match unknown_rule_name(&assign.left) {
                Some(name) if matches!(assign.right.as_ref(), Expr::Lit(_)) => unknown_rule(name),
                Some(name) => syn::Error::new_spanned(
                    name,
                    "custom rules don't take a name; attach `.message(\"...\")` directly to the rule",
                ),
                None => syn::Error::new_spanned(
                    expression,
                    "custom rules must be Rust expressions, such as `Slug::new()`",
                ),
            });
        }
        let (expression, message) = peel_custom_message(expression)?;
        if let Some(name) = unknown_rule_name(&expression) {
            return Err(unknown_rule(name));
        }
        Ok(Self::Custom(expression, message))
    }

    fn parse_setting(ident: &syn::Ident, input: ParseStream<'_>, target: Target<'_>) -> syn::Result<Option<Self>> {
        let usage = |message: &str| syn::Error::new(ident.span(), message);
        let bare = |input: ParseStream<'_>| input.is_empty() || input.peek(Token![,]);
        let entry = match ident.to_string().as_str() {
            "nested" | "each" if target.scope == Scope::Item => {
                return Err(syn::Error::new_spanned(
                    target.field,
                    "use a validated item struct for nested `each` rules",
                ));
            }
            "label" if target.scope == Scope::Item => {
                return Err(usage(
                    "chain `.label(\"...\")` onto `each(...)`, as in `each(...).label(\"...\")`",
                ));
            }
            "invalid" if target.scope == Scope::Item => {
                return Err(usage(
                    "chain `.invalid(\"...\")` onto `each(...)`, as in `each(...).invalid(\"...\")`",
                ));
            }
            "nested" => {
                input.call(syn::Ident::parse_any)?;
                if !bare(input) {
                    return Err(usage("`nested` takes no arguments"));
                }
                Self::Children(ident.span(), Children::Nested)
            }
            "each" => {
                input.call(syn::Ident::parse_any)?;
                if !bare(input) && !input.peek(syn::token::Paren) && !input.peek(Token![.]) {
                    return Err(usage("expected `each` or `each(rule, ...)`"));
                }
                let (_, item) = super::collection_item(target.ty)
                    .ok_or_else(|| syn::Error::new_spanned(target.field, "`each` requires a `Vec` or map field"))?;
                let entries = if input.peek(syn::token::Paren) {
                    let content;
                    syn::parenthesized!(content in input);
                    let items = Target {
                        scope: Scope::Item,
                        ty: optional(item).1,
                        ..target
                    };
                    Some(Self::parse_list(&content, items)?)
                } else {
                    None
                };
                let settings = parse_item_settings(input)?;
                let children = match entries {
                    Some(entries) => Children::Values(entries, settings),
                    None => Children::Each(settings),
                };
                Self::Children(ident.span(), children)
            }
            name @ ("label" | "invalid") => {
                input.call(syn::Ident::parse_any)?;
                let expected = format!("expected `{name} = \"...\"`");
                input.parse::<Token![=]>().map_err(|_| usage(&expected))?;
                let value = input
                    .parse()
                    .map_err(|error: syn::Error| syn::Error::new(error.span(), &expected))?;
                if name == "label" {
                    Self::Label(value)
                } else {
                    Self::Invalid(value)
                }
            }
            _ => return Ok(None),
        };
        Ok(Some(entry))
    }
}

/// Parse a parenthesized single string literal argument, such as `("...")`.
fn parse_chained_string(input: ParseStream<'_>, method_span: Span, expected: &str) -> syn::Result<LitStr> {
    if !input.peek(syn::token::Paren) {
        return Err(syn::Error::new(method_span, expected));
    }
    let content;
    syn::parenthesized!(content in input);
    let text: LitStr = content
        .parse()
        .map_err(|error: syn::Error| syn::Error::new(error.span(), expected))?;
    content.parse::<Option<Token![,]>>()?;
    if !content.is_empty() {
        return Err(syn::Error::new(content.span(), expected));
    }
    Ok(text)
}

/// Parse an optional `.message("...")` chained onto a built-in rule.
fn parse_chained_message(input: ParseStream<'_>) -> syn::Result<Option<LitStr>> {
    let mut message = None;
    while input.peek(Token![.]) {
        input.parse::<Token![.]>()?;
        let method = input.call(syn::Ident::parse_any)?.unraw();
        let expected = "expected `.message(\"...\")`";
        if method != "message" {
            return Err(syn::Error::new(method.span(), expected));
        }
        let text = parse_chained_string(input, method.span(), expected)?;
        if message.replace(text).is_some() {
            return Err(syn::Error::new(method.span(), "duplicate validation message"));
        }
    }
    Ok(message)
}

/// Parse optional `.label("...")` and `.invalid("...")` calls chained onto `each` or `each(...)`.
fn parse_item_settings(input: ParseStream<'_>) -> syn::Result<ItemSettings> {
    let mut settings = ItemSettings::default();
    while input.peek(Token![.]) {
        input.parse::<Token![.]>()?;
        let method = input.call(syn::Ident::parse_any)?.unraw();
        let expected = match method.to_string().as_str() {
            "label" => "expected `.label(\"...\")`",
            "invalid" => "expected `.invalid(\"...\")`",
            _ => {
                return Err(syn::Error::new(
                    method.span(),
                    "expected `.label(\"...\")` or `.invalid(\"...\")`",
                ));
            }
        };
        let text = parse_chained_string(input, method.span(), expected)?;
        if method == "label" {
            if settings.label.replace(text).is_some() {
                return Err(syn::Error::new(method.span(), "duplicate validation label"));
            }
        } else if settings.invalid.replace(text).is_some() {
            return Err(syn::Error::new(method.span(), "duplicate `invalid` message"));
        }
    }
    Ok(settings)
}

/// Peel a trailing `.message("...")` off a custom rule expression so any `ValidationRule` can use
/// `MyRule.message("...")` without implementing a `.message` method of its own.
fn peel_custom_message(expression: Expr) -> syn::Result<(Expr, Option<LitStr>)> {
    let Expr::MethodCall(call) = expression else {
        return Ok((expression, None));
    };
    if call.method != "message" || call.turbofish.is_some() {
        return Ok((Expr::MethodCall(call), None));
    }
    let expected = "expected `.message(\"...\")`";
    if call.args.len() != 1 {
        return Err(syn::Error::new_spanned(&call.method, expected));
    }
    let Some(Expr::Lit(syn::ExprLit {
        lit: syn::Lit::Str(message),
        ..
    })) = call.args.into_iter().next()
    else {
        return Err(syn::Error::new_spanned(&call.method, expected));
    };
    let receiver = *call.receiver;
    if matches!(&receiver, Expr::MethodCall(inner) if inner.method == "message" && inner.turbofish.is_none()) {
        return Err(syn::Error::new_spanned(&call.method, "duplicate validation message"));
    }
    Ok((receiver, Some(message)))
}

fn unknown_rule_name(expression: &Expr) -> Option<&syn::Ident> {
    let Expr::Path(path) = expression else {
        return None;
    };
    let ident = path.path.get_ident()?;
    (path.qself.is_none() && ident.to_string().starts_with(|c: char| c.is_ascii_lowercase())).then_some(ident)
}

/// The error for a rule name that's neither a built-in rule nor a field setting.
fn unknown_rule(ident: &syn::Ident) -> syn::Error {
    let name = ident.to_string();
    // A two-letter name, such as `in`, is one edit from unrelated rules, such as `ip`...
    let candidates = BUILTINS.iter().map(|rule| rule.name).chain(FIELD_SETTINGS);
    let help = match (
        rule_alternative(&name),
        closest(&name, candidates).filter(|_| name.len() > 2),
    ) {
        (Some(alternative), _) => format!("; {alternative}"),
        (None, Some(candidate)) => format!("; did you mean `{candidate}`?"),
        (None, None) => String::new(),
    };
    syn::Error::new(ident.span(), format!("validation rule `{name}` doesn't exist{help}"))
}

/// What to write instead of a rule from other validation libraries that has no built-in here.
fn rule_alternative(name: &str) -> Option<&'static str> {
    Some(match name {
        "min" => "use `min_length`, `min_items` or `min_value`",
        "max" => "use `max_length`, `max_items` or `max_value`",
        "in" => "use `one_of`",
        "not_in" => "use `not_one_of`",
        "nullable" => "declare the field as `Option<T>`",
        "sometimes" => "declare the field as `Sometimes<T>`",
        "integer" | "numeric" => "declare the field with a numeric type, such as `u32` or `f64`",
        "boolean" => "declare the field as `bool`",
        "array" => "declare the field as a `Vec` or map",
        _ => return None,
    })
}

pub(super) fn closest<'a>(name: &str, candidates: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    candidates
        .map(|candidate| (distance(name, candidate), candidate))
        .filter(|(distance, candidate)| *distance <= (candidate.len() / 3).max(1))
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, candidate)| candidate)
}

fn distance(left: &str, right: &str) -> usize {
    let (left, right): (Vec<char>, Vec<char>) = (left.chars().collect(), right.chars().collect());
    let mut rows = vec![(0..=right.len()).collect::<Vec<_>>()];
    for i in 1..=left.len() {
        let mut row = vec![i; right.len() + 1];
        for j in 1..=right.len() {
            let substitution = rows[i - 1][j - 1] + usize::from(left[i - 1] != right[j - 1]);
            row[j] = substitution.min(rows[i - 1][j] + 1).min(row[j - 1] + 1);
            if i > 1 && j > 1 && left[i - 1] == right[j - 2] && left[i - 2] == right[j - 1] {
                row[j] = row[j].min(rows[i - 2][j - 2] + 1);
            }
        }
        rows.push(row);
    }
    rows[left.len()][right.len()]
}

pub(super) const FIELD_SETTINGS: [&str; 4] = ["nested", "each", "label", "invalid"];

#[derive(Default)]
pub(super) struct ParsedRules {
    rules: Vec<TokenStream>,
    pub(super) builtins: std::collections::HashSet<&'static str>,
    required_position: usize,
    pub(super) children: Option<Children>,
    label: Option<LitStr>,
    invalid: Option<LitStr>,
}

impl ParsedRules {
    /// Collect a field's or an item's entries.
    pub(super) fn new(entries: impl IntoIterator<Item = Entry>) -> syn::Result<Self> {
        let mut parsed = Self::default();
        for entry in entries {
            match entry {
                Entry::Builtin(rule, ident, tokens) => {
                    let repeatable = matches!(
                        rule.arguments,
                        Arguments::Conditional | Arguments::References | Arguments::ItemReference
                    );
                    if !parsed.builtins.insert(rule.name) && !repeatable {
                        return Err(syn::Error::new_spanned(ident, "duplicate validation rule"));
                    }
                    parsed.rules.push(tokens);
                    if rule.implicit {
                        parsed.required_position = parsed.rules.len();
                    }
                }
                Entry::Custom(expression, message) => {
                    let message = message.map(|message| quote!(.message(#message)));
                    parsed
                        .rules
                        .push(quote!(::laravel::validation::Rule::custom(#expression) #message));
                }
                Entry::Label(label) => {
                    if parsed.label.is_some() {
                        return Err(syn::Error::new_spanned(label, "duplicate validation label"));
                    }
                    parsed.label = Some(label);
                }
                Entry::Invalid(invalid) => {
                    if parsed.invalid.is_some() {
                        return Err(syn::Error::new_spanned(invalid, "duplicate `invalid` message"));
                    }
                    parsed.invalid = Some(invalid);
                }
                Entry::Children(span, children) => {
                    if parsed.children.is_some() {
                        return Err(syn::Error::new(
                            span,
                            "a field takes one `nested`, `each`, or bare `#[validate]`",
                        ));
                    }
                    parsed.children = Some(children);
                }
            }
        }
        Ok(parsed)
    }

    /// Whether the entries declared nothing for the value.
    pub(super) fn is_empty(&self) -> bool {
        self.rules.is_empty() && self.children.is_none() && self.label.is_none() && self.invalid.is_none()
    }

    /// The rules for a value of type `ty` as a list `Rules::field` accepts, with the type check that a `String`
    /// or `Password` needs after the presence rules. An empty list names its type, which Rust can't infer from
    /// no elements.
    pub(super) fn rule_list(&self, ty: &Type) -> TokenStream {
        let mut rules = self.rules.clone();
        if is_named(ty, "Password") {
            rules.insert(
                self.required_position,
                quote!(::laravel::validation::Rule::__password()),
            );
        } else if is_named(ty, "String") && !self.builtins.contains("string") {
            rules.insert(
                self.required_position,
                quote!(::laravel::validation::Rule::__string_type()),
            );
        } else if let Some((rule, check)) = format_check(ty)
            && !self.builtins.contains(rule)
        {
            rules.insert(self.required_position, check);
        }
        if rules.is_empty() {
            quote!(::std::iter::empty::<::laravel::validation::Rule>())
        } else {
            quote!([#(#rules),*])
        }
    }

    pub(super) fn presentation(&self, name: &str) -> TokenStream {
        let label = self.label.as_ref().map(|label| quote!(.label(#name, #label)));
        let invalid = self.invalid.as_ref().map(|invalid| quote!(.invalid(#name, #invalid)));
        quote!(#label #invalid)
    }
}

/// Whether the type is known to hold one value, never a list or map.
fn is_scalar(ty: &Type) -> bool {
    const SCALARS: [&str; 26] = [
        "String",
        "Password",
        "bool",
        "char",
        "i8",
        "i16",
        "i32",
        "i64",
        "i128",
        "isize",
        "u8",
        "u16",
        "u32",
        "u64",
        "u128",
        "usize",
        "f32",
        "f64",
        "Decimal",
        "Uuid",
        "Ulid",
        "IpAddr",
        "Ipv4Addr",
        "Ipv6Addr",
        "Date",
        "Timestamp",
    ];

    SCALARS.iter().any(|name| is_named(ty, name))
}

/// The format rule a field of a parsed type implies, such as `ip` for an `IpAddr`, so that input the type can't
/// parse fails with the format's message rather than a generic one.
fn format_check(ty: &Type) -> Option<(&'static str, TokenStream)> {
    const FORMATS: [(&str, &str); 7] = [
        ("IpAddr", "ip"),
        ("Ipv4Addr", "ipv4"),
        ("Ipv6Addr", "ipv6"),
        ("Uuid", "uuid"),
        ("Ulid", "ulid"),
        ("Date", "date"),
        ("Timestamp", "datetime"),
    ];

    let (_, rule) = FORMATS.into_iter().find(|(name, _)| is_named(ty, name))?;
    let constructor = format_ident!("{rule}");
    let arguments = (rule == "uuid").then(|| quote!(::std::option::Option::<u8>::None));

    Some((
        rule,
        quote!(::laravel::validation::Rule::#constructor(#arguments).__implied_by_type()),
    ))
}
