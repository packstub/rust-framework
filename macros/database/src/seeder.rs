use proc_macro2::TokenStream;
use quote::quote;
use syn::ext::IdentExt;
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::{GenericArgument, Ident, ItemFn, PathArguments, ReturnType, Token, Type};

use crate::syntax;

#[derive(Default)]
pub(crate) struct Args {
    default: bool,
    without_events: bool,
}

impl Parse for Args {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut args = Self::default();
        for option in Punctuated::<Ident, Token![,]>::parse_terminated(input)? {
            let given = match option.to_string().as_str() {
                "default" => std::mem::replace(&mut args.default, true),
                "without_events" => std::mem::replace(&mut args.without_events, true),
                _ => {
                    return Err(syn::Error::new_spanned(
                        option,
                        "unknown `#[seeder]` option: expected `default` or `without_events`",
                    ));
                }
            };
            if given {
                return Err(syn::Error::new_spanned(&option, format!("`{option}` is given twice")));
            }
        }

        Ok(args)
    }
}

/// Wrap the seeder's body so it runs once per seeding run, and register it for discovery.
pub(crate) fn expand(args: Args, function: ItemFn) -> syn::Result<TokenStream> {
    let signature = &function.sig;
    syntax::require_async(
        signature,
        "a seeder is a safe async function without generic parameters, such as `async fn users() -> laravel::Result<()>`",
    )?;
    if !signature.inputs.is_empty() {
        return Err(syn::Error::new_spanned(
            &signature.inputs,
            "a seeder takes no parameters; resolve services with `laravel::resolve`",
        ));
    }

    if !returns_unit_result(&signature.output) {
        let message = "a seeder returns `laravel::Result<()>`";
        return Err(match &signature.output {
            ReturnType::Default => syn::Error::new_spanned(&signature.ident, message),
            ReturnType::Type(_, ty) => syn::Error::new_spanned(ty, message),
        });
    }

    let ItemFn { attrs, vis, sig, block } = function;
    let name = &sig.ident;
    let seeder = name.unraw().to_string();
    let output = &sig.output;
    let Args {
        default,
        without_events,
    } = args;

    let body = quote!(::std::boxed::Box::pin(__laravel_seeder()));
    let body = if without_events {
        quote!(::laravel::model::without_events(#body))
    } else {
        body
    };

    Ok(quote! {
        #(#attrs)*
        #vis #sig {
            async fn __laravel_seeder() #output #block

            // Boxed, so a seeder's future stays small however much its body awaits...
            ::laravel::db::__seed(#seeder, #body).await
        }

        ::laravel::__inventory::submit! {
            ::laravel::db::__Seeder {
                crate_name: ::core::env!("CARGO_CRATE_NAME"),
                name: #seeder,
                path: || ::std::any::type_name_of_val(&#name),
                default: #default,
                run: || ::std::boxed::Box::pin(#name()),
            }
        }
    })
}

/// Whether the return type is a `Result<()>`, such as `laravel::Result<()>`.
fn returns_unit_result(output: &ReturnType) -> bool {
    let ReturnType::Type(_, ty) = output else {
        return false;
    };
    let Type::Path(path) = &**ty else {
        return false;
    };
    let Some(last) = path.path.segments.last() else {
        return false;
    };
    let PathArguments::AngleBracketed(arguments) = &last.arguments else {
        return false;
    };
    last.ident == "Result"
        && arguments.args.len() == 1
        && matches!(arguments.args.first(), Some(GenericArgument::Type(Type::Tuple(tuple))) if tuple.elems.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expand_str(input: &str) -> syn::Result<TokenStream> {
        expand(Args::default(), syn::parse_str(input).unwrap())
    }

    #[test]
    fn seeders_return_a_unit_result() {
        for input in [
            "async fn users() {}",
            "async fn users() -> laravel::Result<u64> { Ok(1) }",
            "async fn users() -> Result<(), MyError> { Ok(()) }",
        ] {
            assert_eq!(
                expand_str(input).unwrap_err().to_string(),
                "a seeder returns `laravel::Result<()>`",
                "{input}"
            );
        }
        assert!(expand_str("async fn users() -> laravel::Result<()> { Ok(()) }").is_ok());
    }
}
