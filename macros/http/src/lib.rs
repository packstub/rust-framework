//! Laravel for Rust's procedural macros for requests, authentication, and routing.
//!
//! Use these macros through the `laravel` crate, which re-exports and documents them:
//!
//! - `#[laravel::auth::page]` and `laravel::auth::{Authenticatable, MustVerifyEmail, policy}`
//! - `#[laravel::input]` and `#[laravel::query]`
//! - `#[laravel::http::middleware]`
//! - `laravel::routing::{resource!, debug_handler}`

mod auth_page;
mod authenticatable;
mod debug_handler;
mod input;
mod middleware;
mod policy;
mod query;
mod resource;

use laravel_rust_macro_support::{self as syntax, NoArguments, attribute, expand};
use proc_macro::TokenStream;

#[proc_macro_derive(Authenticatable, attributes(auth))]
pub fn authenticatable(input: TokenStream) -> TokenStream {
    expand(input, authenticatable::expand)
}

#[proc_macro_derive(MustVerifyEmail, attributes(auth))]
pub fn must_verify_email(input: TokenStream) -> TokenStream {
    expand(input, authenticatable::expand_must_verify_email)
}

#[proc_macro_attribute]
pub fn auth_page(args: TokenStream, input: TokenStream) -> TokenStream {
    attribute(
        args,
        input,
        "`#[laravel::auth::page]` goes on the async handler of the page",
        auth_page::expand,
    )
}

#[proc_macro_attribute]
pub fn input(args: TokenStream, input: TokenStream) -> TokenStream {
    attribute(
        args,
        input,
        "`#[laravel::input]` goes on a struct with named fields",
        input::expand,
    )
}

#[proc_macro_attribute]
pub fn query(args: TokenStream, input: TokenStream) -> TokenStream {
    attribute(
        args,
        input,
        "`#[laravel::query]` goes on a struct with named fields",
        query::expand,
    )
}

#[proc_macro]
pub fn resource(input: TokenStream) -> TokenStream {
    expand(input, resource::expand)
}

#[proc_macro_attribute]
pub fn debug_handler(args: TokenStream, input: TokenStream) -> TokenStream {
    attribute(
        args,
        input,
        "`#[debug_handler]` goes on a handler function",
        |NoArguments, function| debug_handler::expand(function),
    )
}

#[proc_macro_attribute]
pub fn middleware(args: TokenStream, input: TokenStream) -> TokenStream {
    attribute(
        args,
        input,
        "`#[middleware]` goes on an async function",
        |NoArguments, function| middleware::expand(function),
    )
}

#[proc_macro_attribute]
pub fn policy(args: TokenStream, input: TokenStream) -> TokenStream {
    attribute(
        args,
        input,
        "`#[policy]` goes on the impl of a policy struct, as in `#[policy] impl PostPolicy { .. }`",
        |NoArguments, implementation| policy::expand(implementation),
    )
}

fn argument_types<'a>(signature: &'a syn::Signature, receiver_error: &str) -> syn::Result<Vec<&'a syn::Type>> {
    signature
        .inputs
        .iter()
        .map(|input| match input {
            syn::FnArg::Typed(argument) => Ok(argument.ty.as_ref()),
            syn::FnArg::Receiver(_) => Err(syn::Error::new_spanned(input, receiver_error)),
        })
        .collect()
}
