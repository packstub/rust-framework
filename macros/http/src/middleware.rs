use proc_macro2::TokenStream;
use quote::{format_ident, quote, quote_spanned};
use syn::spanned::Spanned;
use syn::{ItemFn, ReturnType};

use crate::syntax::{self, is_named};

pub(crate) fn expand(mut function: ItemFn) -> syn::Result<TokenStream> {
    let (visibility, documentation) = syntax::take_visibility_and_docs(&mut function);
    let signature = &function.sig;
    syntax::require_async(
        signature,
        "`middleware` requires a safe async function without generic parameters",
    )?;

    let types = crate::argument_types(signature, "a middleware function can't take `self`")?;
    let Some(position) = types
        .windows(2)
        .position(|pair| is_named(pair[0], "Request") && is_named(pair[1], "Next"))
    else {
        return Err(syn::Error::new_spanned(
            &signature.inputs,
            "a middleware function takes `request: Request, next: Next`, with extracted arguments \
             before them and parameters after",
        ));
    };
    let (extracted, parameters) = (&types[..position], &types[position + 2..]);

    let output = match &signature.output {
        ReturnType::Type(_, output) => output.span(),
        ReturnType::Default => {
            return Err(syn::Error::new_spanned(
                signature,
                "a middleware function returns `Response` or `laravel::Result<Response>`",
            ));
        }
    };

    let name = signature.ident.clone();

    let bindings: Vec<_> = (0..extracted.len())
        .map(|index| format_ident!("__laravel_argument_{index}"))
        .collect();
    let extractions = extracted.iter().zip(&bindings).map(|(ty, binding)| {
        quote_spanned! {ty.span()=>
            let #binding = match ::laravel::http::__extract::<#ty>(&mut __laravel_request).await {
                ::std::result::Result::Ok(__laravel_value) => __laravel_value,
                ::std::result::Result::Err(__laravel_rejection) => return ::std::result::Result::Ok(*__laravel_rejection),
            };
        }
    });
    let parameter_bindings: Vec<_> = (0..parameters.len())
        .map(|index| format_ident!("__laravel_parameter_{index}"))
        .collect();
    let call = quote_spanned! {output=>
        ::laravel::http::__MiddlewareResult::into_result(
            #name(#(#bindings,)* __laravel_request, __laravel_next, #(#parameter_bindings),*).await
        )
    };
    let (definition, destructure) = if parameters.is_empty() {
        (
            quote! {
                #[derive(Debug, Clone, Copy, Default)]
                #visibility struct #name;
            },
            quote!(),
        )
    } else {
        (
            quote! {
                #[derive(Clone)]
                #visibility struct #name(#(#visibility #parameters),*);
            },
            quote!(let Self(#(#parameter_bindings),*) = ::std::clone::Clone::clone(self);),
        )
    };

    Ok(quote! {
        #(#documentation)*
        #[allow(non_camel_case_types)]
        #definition

        impl ::laravel::http::Middleware for #name {
            async fn handle(
                &self,
                __laravel_request: ::laravel::http::Request,
                __laravel_next: ::laravel::http::Next,
            ) -> ::laravel::Result<::laravel::http::Response> {
                #function

                #destructure
                let mut __laravel_request = __laravel_request;
                #(#extractions)*
                #call
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_functions_have_actionable_errors() {
        for (input, message) in [
            (
                "fn check(request: Request, next: Next) -> Result<Response> {}",
                "safe async function",
            ),
            (
                "async fn check<T>(request: Request, next: Next) -> Result<Response> {}",
                "without generic",
            ),
            (
                "async fn check(request: Request) -> Result<Response> {}",
                "takes `request: Request, next: Next`",
            ),
            (
                "async fn check(next: Next, request: Request) -> Result<Response> {}",
                "takes `request: Request, next: Next`",
            ),
            (
                "async fn check(request: Request, next: Next) {}",
                "returns `Response` or",
            ),
        ] {
            let error = expand(syn::parse_str(input).unwrap()).unwrap_err();
            assert!(error.to_string().contains(message), "{input}: {error}");
        }
    }
}
