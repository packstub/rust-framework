//! The built-in rules, the arguments each accepts, and the literal checks they run at compile time.

use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};
use syn::ext::IdentExt;
use syn::parse::{Parse, ParseStream};
use syn::visit_mut::VisitMut;
use syn::{Expr, LitInt, LitStr, Token};

use super::entries::{Target, closest};

/// A built-in rule.
pub(super) struct Builtin {
    /// The rule's attribute, which is also its `Rule` constructor.
    pub(super) name: &'static str,
    pub(super) arguments: Arguments,
    /// Whether the rule is implicit: it runs for a missing or empty value too.
    pub(super) implicit: bool,
}

const fn rule(name: &'static str, arguments: Arguments) -> Builtin {
    Builtin {
        name,
        arguments,
        implicit: false,
    }
}

const fn implicit(name: &'static str, arguments: Arguments) -> Builtin {
    Builtin {
        name,
        arguments,
        implicit: true,
    }
}

pub(super) const BUILTINS: &[Builtin] = {
    use Arguments::*;
    &[
        rule("bail", Bare),
        implicit("required", Bare),
        rule("string", Bare),
        rule("min_value", Number),
        rule("max_value", Number),
        rule("between", Bounds),
        rule("decimal", Places),
        rule("multiple_of", Number),
        rule("gt", Reference),
        rule("gte", Reference),
        rule("lt", Reference),
        rule("lte", Reference),
        rule("date", Bare),
        rule("datetime", Bare),
        rule("timezone", Bare),
        rule("date_equals", Reference),
        rule("date_format", DateFormats),
        rule("after", Reference),
        rule("after_or_equal", Reference),
        rule("after_today", Bare),
        rule("today_or_after", Bare),
        rule("before_today", Bare),
        rule("today_or_before", Bare),
        rule("before", Reference),
        rule("before_or_equal", Reference),
        rule("max_length", Count),
        rule("min_items", Count),
        rule("max_items", Count),
        rule("list", Bare),
        rule("allowed_keys", Choices),
        rule("required_keys", Choices),
        rule("contains", Values),
        rule("doesnt_contain", Values),
        rule("distinct", Bare),
        rule("confirmed", Bare),
        rule("current_password", Bare),
        rule("password", PasswordOptions),
        rule("unique", UniqueLookup),
        rule("exists", Lookup),
        implicit("required_if", Conditional),
        rule("prohibited_if", Conditional),
        implicit("required_with", References),
        implicit("filled", Bare),
        implicit("present", Bare),
        implicit("missing", Bare),
        rule("prohibited", Bare),
        implicit("accepted", Bare),
        implicit("declined", Bare),
        rule("ascii", Bare),
        rule("alpha", Bare),
        rule("alpha_dash", Bare),
        rule("alpha_num", Bare),
        rule("lowercase", Bare),
        rule("uppercase", Bare),
        rule("email", Bare),
        rule("url", Schemes),
        rule("hex_color", Bare),
        rule("ip", Bare),
        rule("ipv4", Bare),
        rule("ipv6", Bare),
        rule("mac_address", Bare),
        rule("json", Bare),
        rule("uuid", Uuid),
        rule("ulid", Bare),
        rule("regex", Pattern),
        rule("not_regex", Pattern),
        rule("base64", Bare),
        rule("min_length", Count),
        rule("digits", Count),
        rule("min_digits", Count),
        rule("max_digits", Count),
        implicit("accepted_if", Conditional),
        implicit("declined_if", Conditional),
        implicit("present_if", Conditional),
        implicit("present_unless", Conditional),
        implicit("missing_if", Conditional),
        implicit("missing_unless", Conditional),
        implicit("required_unless", Conditional),
        rule("prohibited_unless", Conditional),
        implicit("required_if_accepted", Reference),
        implicit("required_if_declined", Reference),
        rule("prohibited_if_accepted", Reference),
        rule("prohibited_if_declined", Reference),
        rule("same", Reference),
        rule("different", Reference),
        implicit("required_with_all", References),
        implicit("required_without", References),
        implicit("required_without_all", References),
        implicit("present_with", References),
        implicit("present_with_all", References),
        implicit("missing_with", References),
        implicit("missing_with_all", References),
        rule("prohibits", References),
        rule("starts_with", Choices),
        rule("ends_with", Choices),
        rule("doesnt_start_with", Choices),
        rule("doesnt_end_with", Choices),
        rule("one_of", ChoiceList),
        rule("not_one_of", ChoiceList),
        rule("digits_between", Range),
        rule("file", Bare),
        rule("image", Bare),
        rule("mimes", Choices),
        rule("extensions", Choices),
        rule("min_kilobytes", Count),
        rule("max_kilobytes", Count),
    ]
};

/// `distinct(email)`, which compares one field of a list's items. The bare `distinct` compares whole items.
pub(super) const DISTINCT_BY: &Builtin = &rule("distinct_by", Arguments::ItemReference);

#[derive(Clone, Copy)]
pub(super) enum Arguments {
    Bare,
    Uuid,
    Pattern,
    DateFormats,
    Count,
    Range,
    Conditional,
    Reference,
    References,
    ItemReference,
    Choices,
    ChoiceList,
    Values,
    Schemes,
    Number,
    Bounds,
    Places,
    Lookup,
    UniqueLookup,
    PasswordOptions,
}

impl Arguments {
    fn usage(self, name: &str) -> String {
        match self {
            Self::Bare => format!("`{name}` takes no arguments"),
            Self::Uuid => format!("expected `{name}` or `{name}(7)`"),
            Self::Pattern => format!("expected `{name}(r\"...\")`"),
            Self::DateFormats => format!("expected `{name}(\"%Y-%m-%d\", ...)`"),
            Self::Count | Self::Number => format!("expected `{name}(10)`"),
            Self::Range => format!("expected `{name}(2, 4)`"),
            Self::Conditional => format!("expected `{name}(other_field, value)`"),
            Self::Reference => format!("expected `{name}(other_field)`"),
            Self::References => format!("expected `{name}(other_field, ...)`"),
            Self::ItemReference => format!("expected `{name}` or `{name}(item_field)`"),
            Self::Choices => format!("expected `{name}(\"value\", ...)`"),
            Self::ChoiceList => format!("expected `{name}([value, ...])` or `{name}(CONSTANT)`"),
            Self::Values => format!("expected `{name}([value, ...])`"),
            Self::Schemes => format!("expected `{name}` or `{name}(\"https\", ...)`"),
            Self::Bounds => format!("expected `{name}(1, 10)`"),
            Self::Places => format!("expected `{name}(2)` or `{name}(2, 4)`"),
            Self::PasswordOptions => {
                format!("expected `{name}` or `{name}(min = 8, max = 64, letters, mixed_case, numbers, symbols)`")
            }
            Self::Lookup => format!(
                "expected `{name}(Model::column)`, `{name}(\"table\")`, or `{name}(\"table\", \"column\")`, and optionally `filter = col(\"active\").eq(true)`"
            ),
            Self::UniqueLookup => format!(
                "expected `{name}(Model::column)`, `{name}(\"table\")`, or `{name}(\"table\", \"column\")`, and optionally `ignore = user`, `ignore = user(\"column\")`, `ignore = route::<Model>(\"parameter\")`, or `filter = col(\"active\").eq(true)`"
            ),
        }
    }

    pub(super) fn parse(
        self,
        ident: &syn::Ident,
        input: ParseStream<'_>,
        target: Target<'_>,
    ) -> syn::Result<TokenStream> {
        let rule = quote!(::laravel::validation::Rule);
        let usage = |span| syn::Error::new(span, self.usage(&ident.to_string()));
        let fix = |error: syn::Error| usage(error.span());
        let span = input
            .cursor()
            .group(proc_macro2::Delimiter::Parenthesis)
            .map_or_else(|| input.span(), |(_, group, _)| group.join());
        let tokens = match (self, Shape::parse(input)?) {
            (Self::Bare, Shape::Bare) => quote!(#rule::#ident()),
            (Self::Bare, _) => return Err(usage(span)),
            (Self::Uuid, Shape::Bare) => quote!(#rule::uuid(::core::option::Option::None)),
            (Self::Uuid, Shape::Listed(content)) => {
                let version: LitInt = content.parse().map_err(fix)?;
                content.parse::<Option<Token![,]>>()?;
                if !content.is_empty() {
                    return Err(usage(span));
                }
                let version: u8 = version.base10_parse().map_err(fix)?;
                if version > 8 {
                    return Err(syn::Error::new(ident.span(), "expected UUID version 0 through 8"));
                }
                quote!(#rule::uuid(#version))
            }
            (Self::Pattern, Shape::Listed(content)) => {
                let pattern: LitStr = content.parse().map_err(fix)?;
                content.parse::<Option<Token![,]>>()?;
                if !content.is_empty() {
                    return Err(usage(span));
                }
                regex::Regex::new(&pattern.value())
                    .map_err(|error| syn::Error::new_spanned(&pattern, error.to_string()))?;
                quote!({
                    static RULE: ::std::sync::LazyLock<::laravel::validation::Rule> =
                        ::std::sync::LazyLock::new(|| {
                            #rule::#ident(#pattern).expect("validation pattern checked at compile time")
                        });
                    RULE.clone()
                })
            }
            (Self::Count, Shape::Listed(content)) => {
                let count: LitInt = content.parse().map_err(fix)?;
                content.parse::<Option<Token![,]>>()?;
                if !content.is_empty() {
                    return Err(usage(span));
                }
                let count: usize = count.base10_parse().map_err(fix)?;
                quote!(#rule::#ident(#count))
            }
            (Self::Number, Shape::Listed(content)) => {
                let value = numeric_literal(&content)?;
                content.parse::<Option<Token![,]>>()?;
                if !content.is_empty() {
                    return Err(usage(span));
                }
                quote!(#rule::#ident(#value))
            }
            (Self::Schemes, Shape::Bare) => quote!(#rule::url(["http", "https"])),
            (Self::Schemes, Shape::Listed(content)) => {
                let schemes = strings(&content).map_err(fix)?;
                if schemes.is_empty() {
                    return Err(usage(span));
                }
                schemes.iter().try_for_each(check_scheme)?;
                quote!(#rule::url([#(#schemes),*]))
            }
            (Self::DateFormats, Shape::Listed(content)) => {
                let formats = strings(&content).map_err(fix)?;
                if formats.is_empty() {
                    return Err(usage(span));
                }
                formats.iter().try_for_each(check_date_format)?;
                quote!({
                    static RULE: ::std::sync::LazyLock<::laravel::validation::Rule> =
                        ::std::sync::LazyLock::new(|| {
                            #rule::date_format([#(#formats),*]).expect("date formats checked at compile time")
                        });
                    RULE.clone()
                })
            }
            (Self::Reference, Shape::Listed(content)) => {
                if content.is_empty() {
                    return Err(usage(span));
                }
                let other = parse_field_ref(&content, &usage)?;
                content.parse::<Option<Token![,]>>()?;
                if !content.is_empty() {
                    return Err(usage(span));
                }
                let resolved = reference(&other, target.fields)?;
                quote!(#rule::#ident(#resolved))
            }
            (Self::References, Shape::Listed(content)) => {
                let mut others = Vec::new();
                while !content.is_empty() {
                    others.push(parse_field_ref(&content, &usage)?);
                    if content.parse::<Option<Token![,]>>()?.is_none() {
                        break;
                    }
                }
                if others.is_empty() || !content.is_empty() {
                    return Err(usage(span));
                }
                let resolved = others
                    .iter()
                    .map(|other| reference(other, target.fields))
                    .collect::<syn::Result<Vec<_>>>()?;
                quote!(#rule::#ident([#(#resolved),*]))
            }
            (Self::ItemReference, Shape::Listed(content)) => {
                if content.is_empty() {
                    return Err(usage(span));
                }
                let segments = parse_field_ref(&content, &usage)?;
                content.parse::<Option<Token![,]>>()?;
                if !content.is_empty() {
                    return Err(syn::Error::new(
                        span,
                        format!(
                            "`{ident}` compares one field; to compare several, repeat the rule, as in `{ident}(email), {ident}(phone)`"
                        ),
                    ));
                }
                let (_, item) = super::collection_item(target.ty).ok_or_else(|| {
                    syn::Error::new(
                        span,
                        format!("`{ident}(..)` compares a field of each item, so it requires a `Vec` or map field"),
                    )
                })?;
                let resolved = navigate(&quote!(#item), &segments)?;
                quote!(#rule::distinct_by(#resolved))
            }
            (Self::Choices, Shape::Listed(content)) => {
                let choices = strings(&content).map_err(fix)?;
                if choices.is_empty() {
                    return Err(usage(span));
                }
                quote!(#rule::#ident([#(#choices),*]))
            }
            (Self::Conditional, Shape::Listed(content)) => {
                let whole = |_| usage(span);
                if content.is_empty() {
                    return Err(usage(span));
                }
                let other = parse_field_ref(&content, &usage)?;
                content.parse::<Token![,]>().map_err(whole)?;
                let value: Expr = content.parse().map_err(whole)?;
                content.parse::<Option<Token![,]>>()?;
                if !content.is_empty() {
                    return Err(usage(span));
                }
                let resolved = reference(&other, target.fields)?;
                quote!(#rule::#ident(#resolved, #value))
            }
            (Self::ChoiceList, Shape::Listed(content)) if !content.peek(syn::token::Bracket) => {
                let constant: syn::ExprPath = content.parse().map_err(fix)?;
                content.parse::<Option<Token![,]>>()?;
                if !content.is_empty() {
                    return Err(usage(span));
                }
                quote!(#rule::#ident(#constant))
            }
            (Self::ChoiceList | Self::Values, Shape::Listed(content)) => {
                let values: syn::ExprArray = content.parse().map_err(fix)?;
                content.parse::<Option<Token![,]>>()?;
                if values.elems.is_empty() || !content.is_empty() {
                    return Err(usage(span));
                }
                if matches!(self, Self::ChoiceList) {
                    quote!(#rule::#ident(#values))
                } else {
                    let values = values.elems.iter();
                    quote!(#rule::#ident([#(::laravel::validation::__private::value(#values)),*]))
                }
            }
            (Self::Lookup | Self::UniqueLookup, Shape::Listed(content)) => {
                let (table, typed) = if content.peek(LitStr) {
                    let table: LitStr = content.parse()?;
                    check_identifier(&table)?;
                    (Some(table), None)
                } else {
                    let column: syn::ExprPath = content.parse().map_err(|_| usage(span))?;
                    (None, Some(column))
                };
                let mut column = None;
                let mut ignore = None;
                let mut filter = None;
                while content.parse::<Option<Token![,]>>()?.is_some() && !content.is_empty() {
                    if table.is_some()
                        && column.is_none()
                        && ignore.is_none()
                        && filter.is_none()
                        && content.peek(LitStr)
                    {
                        let name: LitStr = content.parse()?;
                        check_identifier(&name)?;
                        column = Some(quote!(#name));
                    } else if matches!(self, Self::UniqueLookup) && ignore.is_none() && content.peek(kw::ignore) {
                        ignore = Some(parse_ignore(&content, typed.as_ref())?);
                    } else if filter.is_none() && content.peek(kw::filter) {
                        content.parse::<kw::filter>()?;
                        content.parse::<Token![=]>()?;
                        filter = Some(parse_filter(&content)?);
                    } else {
                        return Err(usage(span));
                    }
                }
                if !content.is_empty() {
                    return Err(usage(span));
                }
                let ty = target.ty;
                // The constructors record their caller, so spanning them with the rule's name points...
                // database errors at the field's attribute rather than the derive...
                let at = ident.span();
                let lookup = match (table, typed) {
                    (Some(table), _) => {
                        let column = match column {
                            Some(column) => column,
                            None => {
                                let column = target.column()?;
                                quote!(#column)
                            }
                        };
                        match self {
                            Self::UniqueLookup => {
                                quote_spanned!(at=> <::laravel::validation::Rule as ::laravel::validation::DatabaseRules>::unique_in::<#ty>(#table, #column))
                            }
                            _ => {
                                quote_spanned!(at=> <::laravel::validation::Rule as ::laravel::validation::DatabaseRules>::exists_in::<#ty>(#table, #column))
                            }
                        }
                    }
                    (None, Some(column)) => match self {
                        Self::UniqueLookup => {
                            quote_spanned!(at=> ::laravel::validation::__unique_field::<#ty, _, _>(#column))
                        }
                        _ => quote_spanned!(at=> ::laravel::validation::__exists_field::<#ty, _, _>(#column)),
                    },
                    (None, None) => unreachable!("the rule names a table or a column"),
                };
                quote!(#rule::from(#lookup #ignore #filter))
            }
            (Self::PasswordOptions, Shape::Bare) => quote!(#rule::password()),
            (Self::PasswordOptions, Shape::Listed(content)) => {
                let mut min = None;
                let mut calls = Vec::new();
                let mut seen = Vec::new();
                while !content.is_empty() {
                    let option: syn::Ident = content.parse().map_err(fix)?;
                    let name = option.to_string();
                    if seen.contains(&name) {
                        return Err(syn::Error::new(option.span(), format!("`{name}` is set twice")));
                    }
                    match name.as_str() {
                        "min" | "max" => {
                            content.parse::<Token![=]>().map_err(fix)?;
                            let count: LitInt = content.parse().map_err(fix)?;
                            let count: usize = count.base10_parse().map_err(fix)?;
                            if name == "min" {
                                min = Some(count);
                            } else {
                                calls.push(quote!(.max(#count)));
                            }
                        }
                        "letters" | "mixed_case" | "numbers" | "symbols" => calls.push(quote!(.#option())),
                        _ => return Err(usage(option.span())),
                    }
                    seen.push(name);
                    if content.parse::<Option<Token![,]>>()?.is_none() {
                        break;
                    }
                }
                if !content.is_empty() || seen.is_empty() {
                    return Err(usage(span));
                }
                let min = min.unwrap_or(8);
                quote!(#rule::from(::laravel::validation::PasswordRule::min(#min) #(#calls)*))
            }
            (Self::Bounds, Shape::Listed(content)) => {
                let bounds: Vec<Expr> = content
                    .parse_terminated(numeric_literal, Token![,])?
                    .into_iter()
                    .collect();
                let [min, max] = bounds.as_slice() else {
                    return Err(usage(span));
                };
                quote!(#rule::between(#min, #max))
            }
            (Self::Range, Shape::Listed(content)) => match counts(&content).map_err(fix)?.as_slice() {
                [min, max] if min <= max => quote!(#rule::#ident(#min, #max)),
                [_, _] => return Err(syn::Error::new(span, "expected inclusive digit bounds with min <= max")),
                _ => return Err(usage(span)),
            },
            (Self::Places, Shape::Listed(content)) => match counts(&content).map_err(fix)?.as_slice() {
                [places] => quote!(#rule::decimal(#places)),
                [min, max] if min <= max => quote!(#rule::decimal_between(#min, #max)),
                [_, _] => {
                    return Err(syn::Error::new(
                        span,
                        "expected inclusive decimal bounds with min <= max",
                    ));
                }
                _ => return Err(usage(span)),
            },
            _ => return Err(usage(ident.span())),
        };
        Ok(tokens)
    }
}

/// How a rule's arguments are written: not at all, as `(a, b)`, or (invalidly) as `= value`.
enum Shape<'a> {
    Bare,
    Assigned,
    Listed(syn::parse::ParseBuffer<'a>),
}

impl<'a> Shape<'a> {
    fn parse(input: ParseStream<'a>) -> syn::Result<Self> {
        if input.peek(Token![=]) {
            input.parse::<Token![=]>()?;
            return Ok(Self::Assigned);
        }
        if input.peek(syn::token::Paren) {
            let content;
            syn::parenthesized!(content in input);
            return Ok(Self::Listed(content));
        }
        Ok(Self::Bare)
    }
}

fn strings(input: ParseStream<'_>) -> syn::Result<Vec<LitStr>> {
    Ok(input
        .parse_terminated(<LitStr as Parse>::parse, Token![,])?
        .into_iter()
        .collect())
}

fn counts(input: ParseStream<'_>) -> syn::Result<Vec<usize>> {
    let counts = input.parse_terminated(|input| input.parse::<LitInt>()?.base10_parse::<usize>(), Token![,])?;
    Ok(counts.into_iter().collect())
}

mod kw {
    syn::custom_keyword!(filter);
    syn::custom_keyword!(ignore);
}

/// Parse a `filter = ..` condition into a `.filter(..)` call, or, when it reads route models with
/// `route::<Project>("project")`, a call that builds the condition for each request.
fn parse_filter(input: ParseStream<'_>) -> syn::Result<TokenStream> {
    let mut condition: Expr = input.parse()?;
    let mut routes = RouteModels::default();
    routes.visit_expr_mut(&mut condition);
    if let Some(error) = routes.error {
        return Err(error);
    }
    if routes.models.is_empty() {
        return Ok(quote!(.filter(#condition)));
    }
    let keys = routes.models.iter().enumerate().map(|(index, (model, parameter))| {
        let key = route_key(index);
        quote!(let #key = ::laravel::validation::__private::route_key::<#model>(__laravel_request, #parameter).await?;)
    });

    Ok(quote! {
        .__filter_route(|__laravel_request| ::std::boxed::Box::pin(async move {
            #(#keys)*
            ::core::result::Result::Ok(::laravel::db::IntoCondition::into_condition(#condition))
        }))
    })
}

fn route_key(index: usize) -> syn::Ident {
    quote::format_ident!("__laravel_route_{index}", span = proc_macro2::Span::mixed_site())
}

/// The `route::<Project>("project")` calls in a condition, each replaced by the model's key.
#[derive(Default)]
struct RouteModels {
    models: Vec<(TokenStream, TokenStream)>,
    error: Option<syn::Error>,
}

impl VisitMut for RouteModels {
    fn visit_expr_mut(&mut self, expr: &mut Expr) {
        let Expr::Call(call) = expr else {
            return syn::visit_mut::visit_expr_mut(self, expr);
        };
        let Expr::Path(function) = call.func.as_ref() else {
            return syn::visit_mut::visit_expr_mut(self, expr);
        };
        let [segment] = function.path.segments.iter().collect::<Vec<_>>()[..] else {
            return syn::visit_mut::visit_expr_mut(self, expr);
        };
        if segment.ident != "route" || function.qself.is_some() {
            return syn::visit_mut::visit_expr_mut(self, expr);
        }
        let usage = "name the model that the route parameter binds, as in `route::<Project>(\"project\")`, which is \
                     the model's key";
        let model = match &segment.arguments {
            syn::PathArguments::AngleBracketed(arguments) if arguments.args.len() == 1 => match &arguments.args[0] {
                syn::GenericArgument::Type(model) => Some(quote!(#model)),
                _ => None,
            },
            _ => None,
        };
        let parameter = match call.args.iter().collect::<Vec<_>>()[..] {
            [] => model
                .as_ref()
                .map(|ty| quote!(<#ty as ::laravel::routing::RouteModel>::PARAMETER)),
            [
                Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(parameter),
                    ..
                }),
            ] if !parameter.value().is_empty() => Some(quote!(#parameter)),
            _ => None,
        };
        let (Some(model), Some(parameter)) = (model, parameter) else {
            self.error.get_or_insert_with(|| syn::Error::new_spanned(&*expr, usage));
            return;
        };
        let key = route_key(self.models.len());
        self.models.push((model, parameter));
        *expr = syn::parse_quote!(#key);
    }
}

/// Parse `ignore = user`, `ignore = user("column")`, or `ignore = route::<Team>("parameter")` into
/// `Unique` builder calls.
fn parse_ignore(input: ParseStream<'_>, typed: Option<&syn::ExprPath>) -> syn::Result<TokenStream> {
    let expected = |span| syn::Error::new(span, "expected `user` or `route::<Model>(\"parameter\")`");
    input.parse::<kw::ignore>()?;
    input.parse::<Token![=]>()?;
    let source = input
        .call(syn::Ident::parse_any)
        .map_err(|error| expected(error.span()))?;
    let model = if input.peek(Token![::]) {
        input.parse::<Token![::]>()?;
        input.parse::<Token![<]>()?;
        let model: syn::Type = input.parse()?;
        input.parse::<Token![>]>()?;
        Some(model)
    } else {
        None
    };
    let mut arguments = Vec::new();
    if input.peek(syn::token::Paren) {
        let content;
        syn::parenthesized!(content in input);
        arguments = strings(&content)?;
    }
    let (ignore, column) = match (source.to_string().as_str(), &model, typed, arguments.as_slice()) {
        ("user", None, _, []) => (quote!(.ignore_user()), None),
        ("user", None, _, [column]) => (quote!(.ignore_user()), Some(column)),
        ("route", None, Some(typed), []) => (quote!(.__ignore_route_of(#typed, ::core::option::Option::None)), None),
        ("route", None, Some(typed), [parameter]) if !parameter.value().is_empty() => (
            quote!(.__ignore_route_of(#typed, ::core::option::Option::Some(#parameter))),
            None,
        ),
        ("route", None, None, _) => {
            return Err(syn::Error::new(
                source.span(),
                "name the model that the route parameter binds, as in `route::<Team>(\"team\")`",
            ));
        }
        ("route", Some(model), _, []) => (
            quote!(.ignore_route::<#model>(<#model as ::laravel::routing::RouteModel>::PARAMETER)),
            None,
        ),
        ("route", Some(model), _, [parameter]) if !parameter.value().is_empty() => {
            (quote!(.ignore_route::<#model>(#parameter)), None)
        }
        _ => return Err(expected(source.span())),
    };
    let column = column
        .map(|column| {
            check_identifier(column)?;
            Ok::<_, syn::Error>(quote!(.ignore_column(#column)))
        })
        .transpose()?;
    Ok(quote!(#ignore #column))
}

fn numeric_literal(input: ParseStream<'_>) -> syn::Result<Expr> {
    let expression: Expr = input.parse()?;
    let value = match &expression {
        Expr::Unary(unary) if matches!(unary.op, syn::UnOp::Neg(_)) => unary.expr.as_ref(),
        value => value,
    };
    if let Expr::Lit(literal) = value {
        match &literal.lit {
            syn::Lit::Int(value) => {
                if value.suffix().is_empty() {
                    let negative = matches!(expression, Expr::Unary(_));
                    let suffix = if negative { "i128" } else { "u128" };
                    let value = LitInt::new(&format!("{}{suffix}", value.base10_digits()), value.span());
                    return syn::parse2(if negative { quote!(-#value) } else { quote!(#value) });
                }
                return Ok(expression);
            }
            syn::Lit::Float(value) if value.base10_parse::<f64>()?.is_finite() => return Ok(expression),
            _ => {}
        }
    }
    Err(syn::Error::new_spanned(expression, "expected a finite numeric literal"))
}

/// Check a table or column name, optionally qualified, as the framework does before querying.
pub(super) fn check_identifier(name: &LitStr) -> syn::Result<()> {
    let value = name.value();
    let is_identifier = |part: &str| {
        part.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    if value.split('.').count() > 2 || !value.split('.').all(is_identifier) {
        return Err(syn::Error::new_spanned(
            name,
            "expected a table or column name, optionally qualified, such as `users` or `app.users`",
        ));
    }
    Ok(())
}

fn check_scheme(scheme: &LitStr) -> syn::Result<()> {
    let value = scheme.value();
    if !value.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        || !value.bytes().all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(&b))
    {
        return Err(syn::Error::new_spanned(
            scheme,
            "expected a scheme such as `https`, without `://`",
        ));
    }
    Ok(())
}

fn check_date_format(format: &LitStr) -> syn::Result<()> {
    let value = format.value();
    let check = || -> Result<(), jiff::Error> {
        let sample = jiff::fmt::strtime::format(&value, jiff::Timestamp::UNIX_EPOCH)?;
        let parsed = jiff::fmt::strtime::BrokenDownTime::parse(&value, &sample)?;
        let has_date = parsed.year().is_some()
            || parsed.iso_week_year().is_some()
            || parsed.month().is_some()
            || parsed.day().is_some()
            || parsed.day_of_year().is_some()
            || parsed.iso_week().is_some()
            || parsed.weekday().is_some();
        if !has_date && parsed.hour().is_none() {
            return Err(jiff::Error::from_args(format_args!(
                "expected a complete date or a time with an hour"
            )));
        }
        let time = parsed.to_time()?;
        let mut normalized = if has_date {
            jiff::fmt::strtime::BrokenDownTime::from(jiff::civil::DateTime::from_parts(parsed.to_date()?, time))
        } else {
            jiff::fmt::strtime::BrokenDownTime::from(time)
        };
        normalized.set_offset(parsed.offset());
        if has_date && parsed.offset().is_some() {
            parsed.to_timestamp()?;
        }
        if normalized.to_string(&value)? != sample {
            return Err(jiff::Error::from_args(format_args!(
                "date format cannot reproduce its parsed text"
            )));
        }
        Ok(())
    };
    check().map_err(|error| syn::Error::new_spanned(format, error.to_string()))
}

/// A dot-separated path of Rust field identifiers, such as `country` or `shipping.country`.
fn parse_field_ref(
    input: ParseStream<'_>,
    usage: &impl Fn(proc_macro2::Span) -> syn::Error,
) -> syn::Result<Vec<syn::Ident>> {
    if input.peek(LitStr) {
        let literal: LitStr = input.parse()?;
        return Err(syn::Error::new_spanned(
            literal,
            "name the field without quotes, as in `country` or `shipping.country`",
        ));
    }
    let mut segments = vec![input.call(syn::Ident::parse_any).map_err(|error| usage(error.span()))?];
    while input.peek(Token![.]) {
        input.parse::<Token![.]>()?;
        segments.push(input.call(syn::Ident::parse_any).map_err(|error| usage(error.span()))?);
    }
    Ok(segments)
}

/// The method identifier on the generated field navigator for a struct field name.
pub(super) fn field_method_ident(ident: &syn::Ident) -> syn::Result<syn::Ident> {
    let name = ident.to_string();
    let raw = name.trim_start_matches("r#");
    if matches!(raw, "self" | "Self" | "super" | "crate") {
        return Err(syn::Error::new(
            ident.span(),
            format!("`{raw}` isn't a valid field name"),
        ));
    }
    Ok(if syn::parse_str::<syn::Ident>(raw).is_ok() {
        syn::Ident::new(raw, ident.span())
    } else {
        syn::Ident::new_raw(raw, ident.span())
    })
}

/// A rule's reference to another field: a path of Rust field names, starting with a field of this
/// struct. Every segment is verified at compile time through the generated field navigators and
/// resolves to the field's input path after any serde renames.
fn reference(segments: &[syn::Ident], fields: &[String]) -> syn::Result<TokenStream> {
    let first_ident = &segments[0];
    let first = first_ident.to_string();
    let first = first.trim_start_matches("r#");
    if !fields.iter().any(|field| field == first) {
        let help = closest(first, fields.iter().map(String::as_str))
            .map_or_else(String::new, |field| format!("; did you mean `{field}`?"));
        return Err(syn::Error::new(
            first_ident.span(),
            format!("`{first}` isn't a field of this struct; name the Rust field{help}"),
        ));
    }
    navigate(&quote!(Self), segments)
}

/// The input path of the field that `segments` reach from the struct `root`, checked at compile time.
fn navigate(root: &TokenStream, segments: &[syn::Ident]) -> syn::Result<TokenStream> {
    let steps = segments
        .iter()
        .map(|segment| {
            let method = field_method_ident(segment)?;
            Ok(quote_spanned! {segment.span()=>
                let __laravel_field = __laravel_field.next().#method(&mut __laravel_path);
            })
        })
        .collect::<syn::Result<Vec<_>>>()?;

    Ok(quote!({
        let mut __laravel_path = ::laravel::validation::__private::FieldPath::new();
        let __laravel_field = ::laravel::validation::__private::FieldNav::<#root>::NEW;
        #(#steps)*
        let _ = __laravel_field;
        __laravel_path.finish()
    }))
}
