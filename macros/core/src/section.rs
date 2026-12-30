use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};
use syn::parse::ParseStream;
use syn::spanned::Spanned;
use syn::{Data, DeriveInput, Expr, Fields, ItemFn, LitStr, Path, ReturnType, Token, Type};

use crate::syntax::{is_named, option_inner};

pub(crate) fn expand(input: DeriveInput) -> syn::Result<TokenStream> {
    if !input.generics.params.is_empty() || input.generics.where_clause.is_some() {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "`Section` requires a struct without generic parameters",
        ));
    }
    let Data::Struct(data) = &input.data else {
        return Err(syn::Error::new_spanned(
            &input.ident,
            "`Section` can only be derived for a struct",
        ));
    };
    let Fields::Named(named) = &data.fields else {
        return Err(syn::Error::new_spanned(
            &input.ident,
            "`Section` requires a struct with named fields",
        ));
    };

    let fields = named.named.iter().map(Field::parse).collect::<syn::Result<Vec<_>>>()?;
    let defaults = fields.iter().map(Field::default_value);
    let reads = fields.iter().map(Field::read);
    let table = fields.iter().map(Field::row);
    let name = &input.ident;

    Ok(quote! {
        impl ::std::default::Default for #name {
            fn default() -> Self {
                Self { #(#defaults),* }
            }
        }

        impl #name {
            /// Read the section from the environment, starting from its defaults.
            ///
            /// | Field | Variable | Default |
            /// | --- | --- | --- |
            #(#[doc = #table])*
            ///
            /// `from_env` records invalid values and missing required values in `env`. Those problems
            /// stop the application from starting.
            pub fn from_env(env: &::laravel::config::Env) -> Self {
                let __laravel_default = <Self as ::std::default::Default>::default();

                Self { #(#reads),* }
            }
        }

        ::laravel::__inventory::submit! {
            ::laravel::config::__Registration {
                crate_name: ::core::env!("CARGO_CRATE_NAME"),
                name: || ::std::any::type_name::<#name>(),
                configure: |__laravel_config, __laravel_env| {
                    ::laravel::config::__configure(__laravel_config, __laravel_env, #name::from_env)
                },
            }
        }
    })
}

/// Register a function that returns one of the framework's config sections, so it replaces that
/// section when the crate's sections are discovered.
pub(crate) fn expand_function(function: ItemFn) -> syn::Result<TokenStream> {
    let signature = &function.sig;
    if signature.asyncness.is_some()
        || signature.unsafety.is_some()
        || !signature.generics.params.is_empty()
        || matches!(signature.output, ReturnType::Default)
    {
        return Err(syn::Error::new_spanned(
            signature,
            "a config section is a function such as `fn cache(env: &Env) -> Cache`",
        ));
    }

    let name = &signature.ident;
    let call = match signature.inputs.len() {
        0 => quote!(#name()),
        1 => quote!(#name(__laravel_env)),
        _ => {
            return Err(syn::Error::new_spanned(
                &signature.inputs,
                "a config section function takes at most the `&Env`",
            ));
        }
    };

    Ok(quote! {
        #function

        ::laravel::__inventory::submit! {
            ::laravel::config::__Registration {
                crate_name: ::core::env!("CARGO_CRATE_NAME"),
                name: || ::std::any::type_name_of_val(&#name),
                configure: |__laravel_config, __laravel_env| {
                    ::laravel::config::__Builtin::__assign(#call, __laravel_config);
                },
            }
        }
    })
}

struct Field<'a> {
    ident: &'a syn::Ident,
    ty: &'a Type,
    source: Option<Source>,
    default: Option<Expr>,
}

impl<'a> Field<'a> {
    fn parse(field: &'a syn::Field) -> syn::Result<Self> {
        let mut source = None;
        let mut default = None;
        for attribute in &field.attrs {
            if attribute.path().is_ident("env") {
                if source.is_some() {
                    return Err(syn::Error::new_spanned(attribute, "a field takes one `#[env(..)]`"));
                }
                let (env, env_default) = attribute.parse_args_with(parse_env)?;
                source = Some(env);
                if let Some(expression) = env_default {
                    if default.is_some() {
                        return Err(syn::Error::new_spanned(
                            expression,
                            "the field's default is given twice",
                        ));
                    }
                    default = Some(expression);
                }
            } else if attribute.path().is_ident("section") {
                attribute.parse_nested_meta(|meta| {
                    if meta.path.is_ident("default") {
                        if default.is_some() {
                            return Err(meta.error("the field's default is given twice"));
                        }
                        default = Some(meta.value()?.parse()?);
                        Ok(())
                    } else {
                        Err(meta.error("a section's field only accepts `#[section(default = ..)]`"))
                    }
                })?;
            }
        }

        if matches!(source, Some(Source::Required(_))) && (default.is_some() || option_inner(&field.ty).is_some()) {
            return Err(syn::Error::new_spanned(
                &field.ty,
                "a required field has no default and isn't an `Option`",
            ));
        }

        Ok(Self {
            ident: field.ident.as_ref().expect("named fields have names"),
            ty: &field.ty,
            source,
            default,
        })
    }

    fn format(&self) -> Option<&Format> {
        match &self.source {
            Some(Source::Variables { format, .. }) => Some(format),
            _ => None,
        }
    }

    fn unit(&self) -> Option<Unit> {
        match self.format() {
            Some(Format::Duration(unit)) => Some(*unit),
            _ => None,
        }
    }

    fn default_value(&self) -> TokenStream {
        let ident = &self.ident;
        let ty = self.ty;
        let Some(default) = &self.default else {
            return quote_spanned!(ty.span()=> #ident: ::std::default::Default::default());
        };

        let is_str_lit = matches!(
            default,
            Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(_),
                ..
            })
        );
        let value = match self.format() {
            Some(Format::Duration(unit)) => {
                let duration = unit.duration(default);
                quote!(::std::convert::Into::into(#duration))
            }
            Some(Format::List(separator)) if is_str_lit => {
                quote!(::laravel::config::__split(#default, #separator))
            }
            _ if is_str_lit => quote!(::std::convert::Into::into(#default)),
            _ => quote!(#default),
        };
        let value = if option_inner(ty).is_some() {
            quote!(::std::option::Option::Some(#value))
        } else {
            value
        };

        quote_spanned!(default.span()=> #ident: #value)
    }

    fn read(&self) -> TokenStream {
        let ident = &self.ident;
        let Some(source) = &self.source else {
            return quote!(#ident: __laravel_default.#ident);
        };

        let optional = option_inner(self.ty);
        let value_ty = optional.unwrap_or(self.ty);
        let value = match source {
            Source::Required(name) => {
                return quote_spanned!(self.ty.span()=> #ident: env.require::<#value_ty>(#name));
            }
            Source::With(with) => quote_spanned!(with.span()=> #with(env)),
            Source::Variables { names, format } => {
                let mut reads = names.iter().map(|name| format.read(name, value_ty));
                let first = reads
                    .next()
                    .expect("an `env` attribute without `with` names a variable");
                reads.fold(first, |value, fallback| quote!(#value.or_else(|| #fallback)))
            }
        };

        if optional.is_some() {
            quote!(#ident: #value.or(__laravel_default.#ident))
        } else {
            quote!(#ident: #value.unwrap_or(__laravel_default.#ident))
        }
    }

    fn row(&self) -> String {
        let variable = self.source.as_ref().map_or_else(String::new, Source::describe);
        let default = match &self.default {
            Some(default) => {
                let text = match default {
                    Expr::Lit(syn::ExprLit {
                        lit: syn::Lit::Str(text),
                        ..
                    }) => text.value(),
                    other => compact(&quote!(#other)),
                };
                match self.unit() {
                    Some(unit) => format!("`{text}` {}", unit.keyword()),
                    None => format!("`{text}`"),
                }
            }
            None if option_inner(self.ty).is_some() || is_named(self.ty, "Vec") => "none".to_owned(),
            None => "the type's default".to_owned(),
        };

        format!("| `{}` | {variable} | {default} |", self.ident)
    }
}

/// Where `#[env(..)]` reads a field from.
enum Source {
    /// The first of these variables that's set.
    Variables { names: Vec<LitStr>, format: Format },
    /// A variable that must be set, read as the field's type.
    Required(LitStr),
    /// A function that reads the field from the environment.
    With(Path),
}

/// How a variable's text becomes the field's value.
enum Format {
    FromStr,
    Duration(Unit),
    List(LitStr),
}

#[derive(Clone, Copy)]
enum Unit {
    Seconds,
    Minutes,
}

/// The contents of `#[env(..)]`: where the field comes from, and its default if the attribute gives one.
fn parse_env(input: ParseStream) -> syn::Result<(Source, Option<Expr>)> {
    let start = input.span();
    let mut names = Vec::new();
    let mut required: Option<syn::Ident> = None;
    let mut format = None;
    let mut with: Option<Path> = None;
    let mut default = None;

    let twice = |option: &syn::Ident| syn::Error::new(option.span(), format!("`{option}` is given twice"));
    while !input.is_empty() {
        if input.peek(LitStr) {
            names.push(input.parse()?);
        } else {
            let option: syn::Ident = input.parse()?;
            match option.to_string().as_str() {
                "required" => required = Some(option),
                "with" if with.is_some() => return Err(twice(&option)),
                "default" if default.is_some() => return Err(twice(&option)),
                "separator" => {
                    input.parse::<Token![=]>()?;
                    Format::List(input.parse()?).set(&mut format, &option)?;
                }
                "with" => {
                    input.parse::<Token![=]>()?;
                    with = Some(input.parse()?);
                }
                "default" => {
                    input.parse::<Token![=]>()?;
                    default = Some(input.parse()?);
                }
                keyword => {
                    let Some(unit) = Unit::from_keyword(keyword) else {
                        return Err(syn::Error::new(
                            option.span(),
                            "`env` accepts variable names, then `required`, `seconds`, `minutes`, \
                             `separator = \"..\"`, `with = function` or `default = ..`",
                        ));
                    };
                    Format::Duration(unit).set(&mut format, &option)?;
                }
            }
        }

        if !input.is_empty() {
            input.parse::<Token![,]>()?;
        }
    }

    if names.is_empty() && with.is_none() {
        return Err(syn::Error::new(
            start,
            "`env` names a variable, such as `#[env(\"APP_NAME\")]`, or a function with `with = ..`",
        ));
    }
    if let Some(with) = &with
        && (!names.is_empty() || format.is_some())
    {
        return Err(syn::Error::new_spanned(
            with,
            "`with = ..` reads the field itself, so it can't be combined with variable names, units or a separator",
        ));
    }
    let source = match (with, required) {
        (with, Some(required)) if with.is_some() || names.len() != 1 => {
            return Err(syn::Error::new(
                required.span(),
                "a required field names exactly one variable",
            ));
        }
        (_, Some(required)) if format.is_some() => {
            return Err(syn::Error::new(
                required.span(),
                "a required field is read as its type, without a unit or separator",
            ));
        }
        (_, Some(_)) => Source::Required(names.remove(0)),
        (Some(with), None) => Source::With(with),
        (None, None) => Source::Variables {
            names,
            format: format.unwrap_or(Format::FromStr),
        },
    };

    Ok((source, default))
}

impl Source {
    fn describe(&self) -> String {
        match self {
            Self::With(with) => format!("read by `{}`", compact(&quote!(#with))),
            Self::Required(name) => format!("`{}`, required", name.value()),
            Self::Variables { names, format } => {
                let names = names
                    .iter()
                    .map(|name| format!("`{}`", name.value()))
                    .collect::<Vec<_>>()
                    .join(", then ");
                match format {
                    Format::FromStr => names,
                    Format::Duration(unit) => format!("{names}, in {}", unit.keyword()),
                    Format::List(separator) if separator.value() == "," => format!("{names}, comma-separated"),
                    Format::List(separator) => format!("{names}, separated by `{}`", separator.value()),
                }
            }
        }
    }
}

impl Format {
    /// Put this format in the attribute's one format slot, which a unit and a separator share.
    fn set(self, slot: &mut Option<Self>, option: &syn::Ident) -> syn::Result<()> {
        let message = match (&*slot, &self) {
            (None, _) => {
                *slot = Some(self);
                return Ok(());
            }
            (Some(Self::Duration(_)), Self::Duration(_)) => "a field takes one unit".to_owned(),
            (Some(Self::List(_)), Self::List(_)) => format!("`{option}` is given twice"),
            _ => "a field can't have both a unit and a separator".to_owned(),
        };

        Err(syn::Error::new(option.span(), message))
    }

    fn read(&self, name: &LitStr, value_ty: &Type) -> TokenStream {
        match self {
            Self::Duration(unit) => {
                let unit = unit.parser();
                quote!(env.get::<#unit>(#name).map(|__laravel_duration| ::std::convert::Into::into(__laravel_duration.0)))
            }
            Self::List(separator) => quote!(
                env.get::<::std::string::String>(#name).map(|__laravel_list| ::laravel::config::__split(&__laravel_list, #separator))
            ),
            Self::FromStr => quote_spanned!(value_ty.span()=> env.get::<#value_ty>(#name)),
        }
    }
}

impl Unit {
    fn from_keyword(keyword: &str) -> Option<Self> {
        match keyword {
            "seconds" => Some(Self::Seconds),
            "minutes" => Some(Self::Minutes),
            _ => None,
        }
    }

    /// The option that selects the unit, which also names it in the docs table.
    fn keyword(self) -> &'static str {
        match self {
            Self::Seconds => "seconds",
            Self::Minutes => "minutes",
        }
    }

    fn parser(self) -> TokenStream {
        match self {
            Self::Seconds => quote!(::laravel::config::__Seconds),
            Self::Minutes => quote!(::laravel::config::__Minutes),
        }
    }

    fn duration(self, amount: &Expr) -> TokenStream {
        match self {
            Self::Seconds => quote!(::std::time::Duration::from_secs(#amount)),
            Self::Minutes => quote!(::std::time::Duration::from_mins(#amount)),
        }
    }
}

fn compact(tokens: &TokenStream) -> String {
    let mut text = tokens.to_string();
    for (spaced, written) in [
        (" :: ", "::"),
        (" : ", ": "),
        (" (", "("),
        ("( ", "("),
        (" )", ")"),
        (" ,", ","),
        (" . ", "."),
        ("! ", "!"),
        ("& ", "&"),
    ] {
        text = text.replace(spaced, written);
    }

    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(input: &str) -> String {
        expand(syn::parse_str(input).unwrap()).unwrap_err().to_string()
    }

    #[test]
    fn invalid_sections_have_actionable_errors() {
        for (input, message) in [
            ("struct Config<T> { value: T }", "without generic parameters"),
            ("enum Config { A }", "only be derived for a struct"),
            ("struct Config(String);", "named fields"),
            ("struct Config { #[env] key: String }", "expected attribute arguments"),
            ("struct Config { #[env(required)] key: String }", "names a variable"),
            (
                "struct Config { #[env(\"KEY\", requird)] key: String }",
                "`env` accepts variable names",
            ),
            (
                "struct Config { #[env(\"KEY\", required, default = \"\")] key: String }",
                "has no default",
            ),
            (
                "struct Config { #[env(\"KEY\", required)] key: Option<String> }",
                "isn't an `Option`",
            ),
            (
                "struct Config { #[env(\"A\", \"B\", required)] key: String }",
                "exactly one variable",
            ),
            (
                "struct Config { #[env(\"A\", with = read)] key: String }",
                "can't be combined",
            ),
            (
                "struct Config { #[env(\"A\", seconds, minutes)] wait: Duration }",
                "one unit",
            ),
            (
                "struct Config { #[env(\"A\", seconds, separator = \",\")] wait: Duration }",
                "both a unit and a separator",
            ),
            (
                "struct Config { #[env(\"A\", required, minutes)] wait: Duration }",
                "without a unit or separator",
            ),
            (
                "struct Config { #[env(\"A\", default = 1)] #[section(default = 2)] key: u8 }",
                "given twice",
            ),
            (
                "struct Config { #[env(\"A\", separator = \",\", separator = \";\")] keys: Vec<String> }",
                "`separator` is given twice",
            ),
            (
                "struct Config { #[env(\"A\", default = 1, default = 2)] key: u8 }",
                "`default` is given twice",
            ),
            (
                "struct Config { #[env(with = a, with = b)] key: u8 }",
                "`with` is given twice",
            ),
            (
                "struct Config { #[section(default = 1)] #[section(default = 2)] key: u8 }",
                "given twice",
            ),
            (
                "struct Config { #[section(default = 1, default = 2)] key: u8 }",
                "given twice",
            ),
            (
                "struct Config { #[section(skip)] key: u8 }",
                "only accepts `#[section(default = ..)]`",
            ),
        ] {
            let error = error(input);
            assert!(error.contains(message), "{input}: {error}");
        }
    }

    #[test]
    fn the_table_describes_each_field() {
        let input = r#"
            struct Server {
                #[env("SERVER_HOST", default = "127.0.0.1")]
                host: String,
                #[env("SERVER_SHUTDOWN_TIMEOUT", seconds, default = 20)]
                shutdown_timeout: Duration,
                #[env("RUST_LOG", "LOG_LEVEL")]
                level: Option<String>,
                #[env("APP_PREVIOUS_KEYS", separator = ",")]
                previous_keys: Vec<String>,
                #[env("STRIPE_KEY", required)]
                stripe_key: String,
                #[env(with = cookie_from_app_name)]
                cookie: String,
                #[section(default = PathBuf::from("storage"))]
                files: PathBuf,
            }
        "#;
        let expanded = expand(syn::parse_str(input).unwrap()).unwrap().to_string();

        for row in [
            "| `host` | `SERVER_HOST` | `127.0.0.1` |",
            "| `shutdown_timeout` | `SERVER_SHUTDOWN_TIMEOUT`, in seconds | `20` seconds |",
            "| `level` | `RUST_LOG`, then `LOG_LEVEL` | none |",
            "| `previous_keys` | `APP_PREVIOUS_KEYS`, comma-separated | none |",
            "| `stripe_key` | `STRIPE_KEY`, required | the type's default |",
            "| `cookie` | read by `cookie_from_app_name` | the type's default |",
            "| `files` |  | `PathBuf::from(\\\"storage\\\")` |",
        ] {
            assert!(expanded.contains(row), "{row}\n{expanded}");
        }
    }
}
