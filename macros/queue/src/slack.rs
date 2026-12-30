use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};
use syn::parse::{Parse, ParseStream};
use syn::spanned::Spanned;
use syn::{Expr, ItemImpl, LitStr, Token};

use crate::job::Options;
use crate::queue::{self, Provided};
use crate::syntax;

/// `slack::markdown!`'s format string and arguments.
pub(crate) struct Markdown {
    format: LitStr,
    positional: Vec<Expr>,
    named: Vec<(syn::Ident, Expr)>,
}

impl Parse for Markdown {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let format: LitStr = input.parse()?;
        let mut positional = Vec::new();
        let mut named = Vec::new();
        while !input.is_empty() {
            input.parse::<Token![,]>()?;
            if input.is_empty() {
                break;
            }
            if input.peek(syn::Ident) && input.peek2(Token![=]) && !input.peek2(Token![==]) {
                let name: syn::Ident = input.parse()?;
                input.parse::<Token![=]>()?;
                named.push((name, input.parse()?));
            } else {
                positional.push(input.parse()?);
            }
        }

        Ok(Self {
            format,
            positional,
            named,
        })
    }
}

/// Format like `format!`, but format each argument with its placeholder's spec first, then escape
/// it unless it's `Markdown`. Stable Rust can't hand one formatter's spec to another, so the
/// format string is split here and each placeholder becomes its own `format!`.
pub(crate) fn expand_markdown(markdown: Markdown) -> syn::Result<TokenStream> {
    let Markdown {
        format,
        positional,
        named,
    } = markdown;
    let pieces = pieces(&format)?;
    let positional_count = positional.len();
    let (mut names, named): (Vec<String>, Vec<Expr>) =
        named.into_iter().map(|(name, expr)| (name.to_string(), expr)).unzip();
    let mut arguments: Vec<Expr> = positional.into_iter().chain(named).collect();
    let mut used = vec![false; arguments.len()];
    let mut next = 0;
    let binding = |index| syn::Ident::new(&format!("__laravel_argument_{index}"), proc_macro2::Span::mixed_site());
    let markdown = syn::Ident::new("__laravel_markdown", proc_macro2::Span::mixed_site());
    let value = syn::Ident::new("__laravel_value", proc_macro2::Span::mixed_site());
    let mut pushes = Vec::new();
    for piece in &pieces {
        let (argument, spec) = match piece {
            Piece::Literal(text) => {
                pushes.push(quote!(#markdown.push_str(#text);));
                continue;
            }
            Piece::Argument { argument, spec } => (argument, spec),
        };
        let index = match argument {
            Argument::Name(name) => match names.iter().position(|named| named == name) {
                Some(position) => positional_count + position,
                None => {
                    names.push(name.clone());
                    arguments.push(syn::parse_str(name)?);
                    used.push(false);

                    arguments.len() - 1
                }
            },
            Argument::Index(index) if *index < positional_count => *index,
            Argument::Next if next < positional_count => {
                next += 1;
                next - 1
            }
            Argument::Index(_) | Argument::Next => {
                return Err(syn::Error::new(
                    format.span(),
                    "the format string names more positional arguments than it was given",
                ));
            }
        };
        used[index] = true;
        let (argument_binding, span) = (binding(index), arguments[index].span());
        let spec = LitStr::new(&format!("{{:{spec}}}"), format.span());
        pushes.push(quote_spanned! {span=>
            #markdown.push_str(
                ::laravel::slack::IntoMarkdown::__format(#argument_binding, |#value| ::std::format!(#spec, #value)).as_str(),
            );
        });
    }
    if let Some(unused) = used.iter().position(|used| !used) {
        return Err(syn::Error::new(arguments[unused].span(), "argument never used"));
    }

    let bindings = (0..arguments.len()).map(binding);
    let arguments = arguments.iter().map(|expr| quote_spanned!(expr.span()=> &(#expr)));

    Ok(quote! {
        match (#(#arguments,)*) {
            (#(#bindings,)*) => {
                let mut #markdown = ::std::string::String::new();
                #(#pushes)*
                ::laravel::slack::Markdown::__formatted(#markdown)
            }
        }
    })
}

/// A run of literal markdown, or a placeholder with what it names and its spec, as in `{total:.2}`.
#[derive(Debug, PartialEq)]
enum Piece {
    Literal(String),
    Argument { argument: Argument, spec: String },
}

#[derive(Debug, PartialEq)]
enum Argument {
    Next,
    Index(usize),
    Name(String),
}

/// Split a format string into literal markdown, with `{{` and `}}` unescaped, and placeholders.
fn pieces(format: &LitStr) -> syn::Result<Vec<Piece>> {
    let error = |message: &str| syn::Error::new(format.span(), message);
    let value = format.value();
    let mut pieces = Vec::new();
    let mut literal = String::new();
    let mut characters = value.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '{' | '}' if characters.peek() == Some(&character) => {
                characters.next();
                literal.push(character);
            }
            '}' => return Err(error("unmatched `}` in format string; write `}}` for a literal brace")),
            '{' => {
                let mut placeholder = String::new();
                loop {
                    match characters.next() {
                        Some('}') => break,
                        Some(character) => placeholder.push(character),
                        None => return Err(error("unclosed `{` in format string; write `{{` for a literal brace")),
                    }
                }
                let (name, spec) = placeholder.split_once(':').unwrap_or((&placeholder, ""));
                let argument = if name.is_empty() {
                    Argument::Next
                } else if let Ok(index) = name.parse() {
                    Argument::Index(index)
                } else if name.trim() == name && syn::parse_str::<syn::Ident>(name).is_ok() {
                    Argument::Name(name.to_owned())
                } else {
                    return Err(error(&format!("invalid format argument `{name}`")));
                };
                if !literal.is_empty() {
                    pieces.push(Piece::Literal(std::mem::take(&mut literal)));
                }
                pieces.push(Piece::Argument {
                    argument,
                    spec: spec.to_owned(),
                });
            }
            character => literal.push(character),
        }
    }
    if !literal.is_empty() {
        pieces.push(Piece::Literal(literal));
    }

    Ok(pieces)
}

pub(crate) fn expand_action(options: Options, implementation: ItemImpl) -> syn::Result<TokenStream> {
    let ident = syntax::inherent_impl(&implementation, "action")?;
    let ty = &implementation.self_ty;
    if options.debounce_for {
        return Err(syn::Error::new(
            proc_macro2::Span::call_site(),
            "a Slack action can't be debounced: Slack sends each click once",
        ));
    }
    if options.unique {
        return Err(syn::Error::new(
            proc_macro2::Span::call_site(),
            "a Slack action can't be unique: Slack sends each click with its own interaction",
        ));
    }
    if let Some(name) = options.name().filter(|name| name.value().contains('#')) {
        return Err(syn::Error::new_spanned(name, "an action's name can't contain `#`"));
    }
    let handler = syntax::consuming_method(&implementation, "handle")?
        .ok_or_else(|| syn::Error::new_spanned(ty, "a Slack action requires an async `handle` method"))?;
    let handle = queue::call(
        quote!(<#ty>::handle),
        quote!(self),
        &handler.sig,
        &[Provided::Interaction],
        quote!(<Self as ::laravel::slack::Action>::NAME),
        "`handle` takes an `&Interaction`, `Inject<T>` services and `Section<T>` config sections: an action's data belongs in its fields",
    )?;
    let items = options.items(ident);

    Ok(quote! {
        #implementation

        impl ::laravel::slack::Action for #ty {
            #items

            async fn handle(self, __laravel_interaction: &::laravel::slack::Interaction) -> ::laravel::Result<()> {
                #handle
            }
        }

        ::laravel::__inventory::submit! {
            ::laravel::queue::__Registration::new::<::laravel::slack::__Handle<#ty>>()
        }

        ::laravel::__inventory::submit! {
            ::laravel::slack::__Registration::new::<#ty>()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_strings_split_into_literals_and_placeholders() {
        let format: LitStr = syn::parse_quote!("{{*}} {name} {0}{} {total:.2}}}");

        assert_eq!(
            pieces(&format).unwrap(),
            [
                Piece::Literal("{*} ".into()),
                Piece::Argument {
                    argument: Argument::Name("name".into()),
                    spec: String::new()
                },
                Piece::Literal(" ".into()),
                Piece::Argument {
                    argument: Argument::Index(0),
                    spec: String::new()
                },
                Piece::Argument {
                    argument: Argument::Next,
                    spec: String::new()
                },
                Piece::Literal(" ".into()),
                Piece::Argument {
                    argument: Argument::Name("total".into()),
                    spec: ".2".into()
                },
                Piece::Literal("}".into()),
            ]
        );
    }

    #[test]
    fn actions_reject_unique_options() {
        for options in ["unique", "unique_for = 1.minutes()"] {
            let options = syn::parse_str::<Options>(options).unwrap();
            let input = syn::parse_str("impl Refund { async fn handle(self) {} }").unwrap();
            let error = expand_action(options, input).unwrap_err().to_string();
            assert!(error.contains("can't be unique"), "{error}");
        }
    }
}
