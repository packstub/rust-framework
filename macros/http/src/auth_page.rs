use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};
use syn::{Ident, ItemFn};

use crate::syntax;

const PAGES: &str = "`login`, `reset_password`, `home`, `verification_notice`, `verify_email`, `confirm_password`, or `two_factor_challenge`";

pub(crate) fn expand(page: Ident, function: ItemFn) -> syn::Result<TokenStream> {
    let variant = match page.to_string().as_str() {
        "login" => quote!(Login),
        "reset_password" => quote!(ResetPassword),
        "home" => quote!(Home),
        "verification_notice" => quote!(VerificationNotice),
        "verify_email" => quote!(VerifyEmail),
        "confirm_password" => quote!(ConfirmPassword),
        "two_factor_challenge" => quote!(TwoFactorChallenge),
        _ => return Err(syn::Error::new(page.span(), format!("the page is {PAGES}"))),
    };
    syntax::require_async(
        &function.sig,
        "`laravel::auth::page` goes on a handler: a safe async function without generic parameters",
    )?;
    let name = &function.sig.ident;
    let location = quote_spanned!(page.span()=> ::core::concat!(::core::file!(), ":", ::core::line!()));

    Ok(quote! {
        #function
        ::laravel::__inventory::submit! {
            ::laravel::auth::__Page {
                crate_name: ::core::env!("CARGO_CRATE_NAME"),
                register: |__laravel_auth| { __laravel_auth.__page(::laravel::auth::__PageKind::#variant, #name, #location); },
            }
        }
    })
}
