use proc_macro2::{Group, Ident, TokenStream, TokenTree};
use quote::{format_ident, quote, quote_spanned};
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{Attribute, FnArg, ItemFn, ItemImpl, LitStr, Meta, Pat, PatType, Token, Type};

use crate::syntax::{self, FnOrImpl, is_dependency, is_mut_reference_to, is_named, is_reference_to};

pub(crate) fn expand(options: Options, item: FnOrImpl) -> syn::Result<TokenStream> {
    match item {
        FnOrImpl::Fn(function) => expand_function(options, function),
        FnOrImpl::Impl(implementation) if options.name.is_none() && options.rest.is_empty() => {
            expand_impl(implementation, options)
        }
        FnOrImpl::Impl(implementation) => Err(syn::Error::new_spanned(
            implementation.impl_token,
            "`command` on an impl takes only `long_running`, `with_ticks`, `isolatable`, `isolated`, `isolated_exit_code`, and `isolated_for`: name the command with clap's `#[command(name = ..)]` on its struct",
        )),
    }
}

fn expand_impl(implementation: ItemImpl, options: Options) -> syn::Result<TokenStream> {
    syntax::inherent_impl(&implementation, "command")?;
    let long_running = options.long_running;
    let ticks = options.ticks;
    let isolation = options.isolation();
    let has_hook = |name| isolation.is_some() && syntax::method(&implementation, name).is_some();
    let id = has_hook("isolatable_id").then(|| {
        quote! {
            fn isolatable_id(&self) -> ::core::option::Option<::std::string::String> {
                ::core::option::Option::Some(self.isolatable_id().to_string())
            }
        }
    });
    let expiry = match (has_hook("isolated_for"), &options.isolated_for) {
        (true, Some(expires)) => {
            return Err(syn::Error::new_spanned(
                expires,
                "choose either the `isolated_for` option or an `isolated_for` method",
            ));
        }
        (true, None) => Some(lock_expiry(quote!(self.isolated_for()))),
        (false, expires) => expires.as_ref().map(|expires| lock_expiry(quote!(#expires))),
    };

    let handler = syntax::consuming_method(&implementation, "handle")?
        .ok_or_else(|| syn::Error::new_spanned(&implementation, "a command requires an async `handle` method"))?;
    let signature = &handler.sig;

    let mut passed = Vec::new();
    let mut resolve = Vec::new();
    let mut arguments = Vec::new();
    for (index, argument) in signature.inputs.iter().skip(1).enumerate() {
        let FnArg::Typed(argument) = argument else {
            unreachable!("only the first argument can be a receiver")
        };
        let ty = &argument.ty;
        if let Some(binding) = provided(argument, &mut passed)? {
            arguments.push(binding);
        } else {
            let name = format_ident!("__laravel_dependency_{index}");
            resolve.push(quote_spanned! {ty.span()=>
                let #name: #ty = <#ty as ::laravel::container::__Injectable>::resolve(::core::any::type_name::<Self>()).await?;
            });
            arguments.push(quote! { #name });
        }
    }

    let ty = &implementation.self_ty;
    let conditions = handler
        .attrs
        .iter()
        .filter(|attribute| attribute.path().is_ident("cfg"));

    let output = syntax::output_span(signature);
    let result = quote_spanned! {output=> ::laravel::console::CommandResult::__into_result(__laravel_output)};

    Ok(quote! {
        #implementation

        #(#conditions)*
        impl ::laravel::console::Command for #ty {
            const LONG_RUNNING: bool = #long_running;
            const TICKS: bool = #ticks;
            #isolation
            #id
            #expiry

            async fn handle(
                self,
                __laravel_console: &mut ::laravel::console::Console,
            ) -> ::laravel::Result<u8> {
                #(#resolve)*
                let __laravel_output = <#ty>::handle(self, #(#arguments),*).await;
                #result
            }
        }
    })
}

fn lock_expiry(expires: TokenStream) -> TokenStream {
    quote! {
        fn isolated_for(&self) -> ::laravel::time::Span {
            #[allow(unused_imports)]
            use ::laravel::time::ToSpan as _;

            #expires
        }
    }
}

enum Isolation {
    Optional,
    Always,
}

#[derive(Default)]
pub(crate) struct Options {
    name: Option<LitStr>,
    long_running: bool,
    isolation: Option<Isolation>,
    isolated_exit_code: Option<syn::Expr>,
    isolated_for: Option<syn::Expr>,
    /// Whether the command runs the application's ticks, which makes it long-running too.
    ticks: bool,
    /// Clap's `#[command(..)]` options.
    rest: Vec<Meta>,
}

impl Parse for Options {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let name = if input.peek(LitStr) {
            let name = input.parse()?;
            if !input.is_empty() {
                input.parse::<Token![,]>()?;
            }
            Some(name)
        } else {
            None
        };

        let mut long_running = false;
        let mut ticks = false;
        let mut isolation = None;
        let mut isolated_exit_code = None;
        let mut isolated_for = None;
        let mut rest = Vec::new();
        for option in Punctuated::<Meta, Token![,]>::parse_terminated(input)? {
            match option {
                Meta::Path(path) if path.is_ident("long_running") => long_running = true,
                Meta::Path(path) if path.is_ident("with_ticks") => ticks = true,
                Meta::Path(path) if path.is_ident("isolatable") || path.is_ident("isolated") => {
                    if isolation.is_some() {
                        return Err(syn::Error::new_spanned(
                            path,
                            "choose either `isolatable` or `isolated`",
                        ));
                    }
                    isolation = Some(if path.is_ident("isolated") {
                        Isolation::Always
                    } else {
                        Isolation::Optional
                    });
                }
                Meta::NameValue(value) if value.path.is_ident("isolated_exit_code") => {
                    set_once(&mut isolated_exit_code, value)?;
                }
                Meta::NameValue(value) if value.path.is_ident("isolated_for") => {
                    set_once(&mut isolated_for, value)?;
                }
                _ => rest.push(option),
            }
        }
        for (name, value) in [
            ("isolated_exit_code", &isolated_exit_code),
            ("isolated_for", &isolated_for),
        ] {
            if let Some(value) = value
                && isolation.is_none()
            {
                return Err(syn::Error::new_spanned(
                    value,
                    format!("`{name}` requires `isolatable` or `isolated`"),
                ));
            }
        }

        Ok(Self {
            name,
            isolation,
            isolated_exit_code,
            isolated_for,
            long_running: long_running || ticks,
            ticks,
            rest,
        })
    }
}

fn set_once(option: &mut Option<syn::Expr>, given: syn::MetaNameValue) -> syn::Result<()> {
    let name = given.path.require_ident()?;
    if option.replace(given.value).is_some() {
        return Err(syn::Error::new_spanned(name, format!("specify `{name}` only once")));
    }

    Ok(())
}

impl Options {
    fn isolation(&self) -> Option<TokenStream> {
        let by_default = match self.isolation.as_ref()? {
            Isolation::Optional => false,
            Isolation::Always => true,
        };
        let code = self
            .isolated_exit_code
            .as_ref()
            .map_or_else(|| quote!(0), |code| quote!(#code));
        Some(quote! {
            const ISOLATION: ::core::option::Option<::laravel::console::Isolation> = ::core::option::Option::Some(::laravel::console::Isolation {
                by_default: #by_default,
                exit_code: #code,
            });
        })
    }

    fn names_command(&self) -> bool {
        self.name.is_some()
            || self
                .rest
                .iter()
                .any(|option| matches!(option, Meta::NameValue(value) if value.path.is_ident("name")))
    }
}

enum Parameter<'a> {
    Provided(TokenStream),
    Dependency(&'a Type),
    Argument(&'a syn::Ident),
}

fn expand_function(options: Options, mut function: ItemFn) -> syn::Result<TokenStream> {
    let signature = &function.sig;
    syntax::require_async(
        signature,
        "a command function must be a safe async function without generic parameters",
    )?;
    if !options.names_command() {
        return Err(syn::Error::new_spanned(
            &signature.ident,
            "a command needs a name, such as `#[command(\"mail:send\")]`",
        ));
    }

    let name = function.sig.ident.clone();
    let module = format_ident!("__laravel_command_{name}");

    let mut passed = Vec::new();
    let mut fields = Vec::new();
    let mut parameters = Vec::new();
    for input in &mut function.sig.inputs {
        let FnArg::Typed(argument) = input else {
            return Err(syn::Error::new_spanned(input, "a command function can't take `self`"));
        };
        let (field_attributes, parameter_attributes): (Vec<Attribute>, Vec<Attribute>) =
            std::mem::take(&mut argument.attrs).into_iter().partition(|attribute| {
                ["doc", "arg", "command", "clap", "value"]
                    .iter()
                    .any(|name| attribute.path().is_ident(name))
            });
        if let Some(condition) = parameter_attributes
            .iter()
            .find(|attribute| attribute.path().is_ident("cfg"))
        {
            return Err(syn::Error::new_spanned(
                condition,
                "a command's parameters can't be conditional; put `#[cfg(..)]` on the command instead",
            ));
        }
        argument.attrs = parameter_attributes;
        let ty = &*argument.ty;

        let parameter = if let Some(binding) = provided(argument, &mut passed)? {
            Parameter::Provided(binding)
        } else if is_dependency(ty) {
            Parameter::Dependency(ty)
        } else {
            let Pat::Ident(pattern) = &*argument.pat else {
                return Err(syn::Error::new_spanned(
                    &argument.pat,
                    "a command's argument is named by a plain identifier, which becomes its name on the command line",
                ));
            };
            let ident = &pattern.ident;
            let field = in_module(quote! { #(#field_attributes)* pub #ident: #ty });
            fields.push(field);
            Parameter::Argument(ident)
        };
        if !field_attributes.is_empty() && !matches!(parameter, Parameter::Argument(_)) {
            return Err(syn::Error::new_spanned(
                &field_attributes[0],
                "only the command's own arguments take documentation and `#[arg(..)]`",
            ));
        }
        parameters.push(parameter);
    }

    let mut resolve = Vec::new();
    let arguments: Vec<_> = parameters
        .iter()
        .enumerate()
        .map(|(index, parameter)| match parameter {
            Parameter::Provided(binding) => binding.clone(),
            Parameter::Dependency(ty) => {
                let binding = format_ident!("__laravel_dependency_{index}");
                let span = ty.span();
                let ty = in_module(quote!(#ty));
                resolve.push(quote_spanned! {span=>
                    let #binding: #ty = <#ty as ::laravel::container::__Injectable>::resolve(::core::any::type_name_of_val(&super::#name)).await?;
                });
                quote!(#binding)
            }
            Parameter::Argument(ident) => quote!(__laravel_arguments.#ident),
        })
        .collect();

    let output = syntax::output_span(&function.sig);
    let result = quote_spanned! {output=> ::laravel::console::CommandResult::__into_result(__laravel_output)};

    let command_name = options.name.iter().map(|name| quote!(name = #name));
    let rest = options.rest.iter();
    let long_running = options.long_running;
    let ticks = options.ticks;
    let isolation = options.isolation();
    let expiry = options
        .isolated_for
        .as_ref()
        .map(|expires| lock_expiry(in_module(quote!(#expires))));
    let path = quote!(#module::#name);

    function
        .attrs
        .push(syn::parse_quote!(#[allow(clippy::too_many_arguments)]));

    let visibility = &function.vis;
    let documentation: Vec<_> = function
        .attrs
        .iter()
        .filter(|attribute| attribute.path().is_ident("doc"))
        .collect();

    Ok(quote! {
        #function

        #[allow(unused_imports)]
        #visibility use #module::#name;

        #[doc(hidden)]
        mod #module {
            #[allow(unused_imports)]
            use super::*;
            use ::laravel::console::clap;

            #(#documentation)*
            #[derive(clap::Parser)]
            #[command(#(#command_name,)* #(#rest),*)]
            // Skip clap's struct-named argument group so it can't clash with a parameter of the same name...
            #[group(skip)]
            #[allow(non_camel_case_types)]
            pub struct #name {
                #(#fields,)*
            }

            impl ::laravel::console::Command for #name {
                const LONG_RUNNING: bool = #long_running;
                const TICKS: bool = #ticks;
                #isolation
                #expiry

                async fn handle(
                    self,
                    __laravel_console: &mut ::laravel::console::Console,
                ) -> ::laravel::Result<u8> {
                    let __laravel_arguments = self;
                    #(#resolve)*
                    let __laravel_output = super::#name(#(#arguments),*).await;
                    #result
                }
            }
        }

        ::laravel::__inventory::submit! {
            ::laravel::console::__Registration {
                crate_name: ::core::env!("CARGO_CRATE_NAME"),
                name: || ::core::any::type_name_of_val(&#name),
                definition: || <#path as ::laravel::console::clap::CommandFactory>::command(),
                register: |__laravel_commands| { __laravel_commands.add::<#path>(); },
            }
        }
    })
}

/// Rewrites the `self::` and `super::` paths in an argument or a type the user wrote beside a command function, so
/// that they name the same items from inside the command's module, one level down.
fn in_module(tokens: TokenStream) -> TokenStream {
    let mut in_path = false;
    let mut rewritten = TokenStream::new();
    for token in tokens {
        let starts_path = !in_path;
        in_path = matches!(&token, TokenTree::Punct(punct) if punct.as_char() == ':');
        match token {
            TokenTree::Ident(ident) if starts_path && ident == "self" => {
                rewritten.extend([TokenTree::Ident(Ident::new("super", ident.span()))]);
            }
            TokenTree::Ident(ident) if starts_path && ident == "super" => {
                rewritten.extend(quote_spanned!(ident.span()=> super::));
                rewritten.extend([TokenTree::Ident(ident)]);
            }
            TokenTree::Group(group) => {
                let mut nested = Group::new(group.delimiter(), in_module(group.stream()));
                nested.set_span(group.span());
                rewritten.extend([TokenTree::Group(nested)]);
            }
            token => rewritten.extend([token]),
        }
    }

    rewritten
}

/// The binding for a `&mut Console` or `&Application` argument, each of which a command takes at most once.
fn provided(argument: &PatType, passed: &mut Vec<&'static str>) -> syn::Result<Option<TokenStream>> {
    let (name, binding) = if is_mut_reference_to(&argument.ty, "Console") {
        ("&mut Console", quote!(__laravel_console))
    } else if is_reference_to(&argument.ty, "Application") {
        ("&Application", quote!(&::laravel::Application::__of_command()))
    } else if is_reference_to(&argument.ty, "Console") || is_named(&argument.ty, "Console") {
        return Err(syn::Error::new_spanned(
            &argument.ty,
            "take the console as `&mut Console`",
        ));
    } else if is_named(&argument.ty, "Application") {
        return Err(syn::Error::new_spanned(
            &argument.ty,
            "take the application as `&Application`",
        ));
    } else {
        return Ok(None);
    };
    if passed.contains(&name) {
        return Err(syn::Error::new_spanned(
            argument,
            format!("a command takes at most one `{name}`"),
        ));
    }
    passed.push(name);

    Ok(Some(binding))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_handlers_have_actionable_errors() {
        for (input, expected) in [
            ("impl Example {}", "requires an async `handle`"),
            ("impl Example { fn handle(self) {} }", "safe async method"),
            ("impl Example { async fn handle(&self) {} }", "consume `self`"),
            (
                "impl<T> Example<T> { async fn handle(self) {} }",
                "without generic parameters",
            ),
            (
                "impl Example { async fn handle(self, a: &mut Console, b: &mut Console) {} }",
                "at most one",
            ),
            (
                "impl Example { async fn handle(self, a: &Application, b: &Application) {} }",
                "at most one",
            ),
            (
                "impl Example { async fn handle(self, console: &Console) {} }",
                "`&mut Console`",
            ),
            (
                "impl Example { async fn handle(self, console: Console) {} }",
                "`&mut Console`",
            ),
            (
                "impl Example { async fn handle(self, app: Application) {} }",
                "`&Application`",
            ),
        ] {
            let error = expand_impl(syn::parse_str(input).unwrap(), Options::default()).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[test]
    fn invalid_isolation_options_are_rejected() {
        for (input, expected) in [
            ("isolated, isolatable", "choose either `isolatable` or `isolated`"),
            (
                "isolated_exit_code = 1",
                "`isolated_exit_code` requires `isolatable` or `isolated`",
            ),
            (
                "isolated_for = 10.minutes()",
                "`isolated_for` requires `isolatable` or `isolated`",
            ),
            (
                "isolated, isolated_exit_code = 1, isolated_exit_code = 2",
                "specify `isolated_exit_code` only once",
            ),
        ] {
            let error = syn::parse_str::<Options>(input).err().expect("invalid options");
            assert_eq!(error.to_string(), expected);
        }
    }

    #[test]
    fn an_impl_rejects_clap_options() {
        let handler = || syn::parse_str("impl Work { async fn handle(self) {} }").unwrap();

        for options in ["\"work\"", "name = \"work\"", "long_running, hide = true"] {
            let error = expand(syn::parse_str(options).unwrap(), handler()).unwrap_err();
            assert!(
                error.to_string().contains("takes only `long_running`"),
                "{options}: {error}"
            );
        }

        expand(syn::parse_str("long_running").unwrap(), handler()).unwrap();
        expand(syn::parse_str("with_ticks").unwrap(), handler()).unwrap();
    }

    #[test]
    fn a_dependency_that_cant_be_injected_is_reported_at_its_type() {
        let input = "impl Prune { async fn handle(self, id: i64) {} }";
        let output = expand_impl(syn::parse_str(input).unwrap(), Options::default()).unwrap();

        assert_eq!(syntax::columns(output, "__Injectable"), [input.find("i64").unwrap()]);
    }

    #[test]
    fn invalid_functions_have_actionable_errors() {
        for (options, input, expected) in [
            ("\"work\"", "fn work() {}", "safe async function"),
            ("\"work\"", "async fn work<T>() {}", "without generic parameters"),
            ("", "async fn work() {}", "needs a name"),
            ("about = \"Work\"", "async fn work() {}", "needs a name"),
            ("\"work\"", "async fn work((a, b): (u8, u8)) {}", "plain identifier"),
            (
                "\"work\"",
                "async fn work(a: &mut Console, b: &mut Console) {}",
                "at most one",
            ),
            ("\"work\"", "async fn work(console: &Console) {}", "`&mut Console`"),
            ("\"work\"", "async fn work(console: Console) {}", "`&mut Console`"),
            (
                "\"work\"",
                "async fn work(/// Docs.\n mailer: Inject<Mailer>) {}",
                "only the command's own arguments",
            ),
            (
                "\"work\"",
                "async fn work(#[cfg(test)] force: bool) {}",
                "can't be conditional",
            ),
        ] {
            let options: Options = syn::parse_str(options).unwrap();
            let error = expand_function(options, syn::parse_str(input).unwrap()).unwrap_err();
            assert!(error.to_string().contains(expected), "{input}: {error}");
        }
    }

    #[test]
    fn functions_keep_their_parameters_lint_attributes() {
        let options: Options = syn::parse_str("\"work\"").unwrap();
        let input = "async fn work(/// Skip the backup.\n #[arg(long)] #[expect(unused_variables, reason = \"later\")] force: bool, #[allow(unused_variables)] mailer: Inject<Mailer>) {}";
        let output = expand_function(options, syn::parse_str(input).unwrap()).unwrap();
        let file: syn::File = syn::parse2(output).unwrap();
        let syn::Item::Fn(function) = &file.items[0] else {
            panic!("the function comes first");
        };
        let attributes: Vec<_> = function
            .sig
            .inputs
            .iter()
            .map(|input| {
                let FnArg::Typed(argument) = input else { unreachable!() };
                argument
                    .attrs
                    .iter()
                    .map(|attribute| quote!(#attribute).to_string())
                    .collect::<Vec<_>>()
            })
            .collect();

        assert_eq!(
            attributes,
            [
                vec![quote!(#[expect(unused_variables, reason = "later")]).to_string()],
                vec![quote!(#[allow(unused_variables)]).to_string()],
            ]
        );
    }
}
