use proc_macro2::TokenStream;
use quote::{format_ident, quote, quote_spanned};
use syn::spanned::Spanned;
use syn::{FnArg, ItemFn, Pat, Type};

use crate::syntax;

pub(crate) fn expand(function: ItemFn) -> syn::Result<TokenStream> {
    let signature = &function.sig;
    syntax::require_async(
        signature,
        "`once` requires a safe async function without generic parameters",
    )?;

    let mut parameters = Vec::new();
    let mut bindings = Vec::new();
    let mut patterns = Vec::new();
    let mut types = Vec::new();
    for (index, input) in signature.inputs.iter().enumerate() {
        let FnArg::Typed(argument) = input else {
            return Err(syn::Error::new_spanned(
                input,
                "`once` remembers results by the function's arguments, so it can't take `self`",
            ));
        };
        if has_reference(&argument.ty) {
            return Err(syn::Error::new_spanned(
                &argument.ty,
                "`once` remembers results by the function's arguments, which must be owned values, such as a `String` rather than a `&str`",
            ));
        }
        let binding = match &*argument.pat {
            Pat::Ident(pattern) if pattern.by_ref.is_none() && pattern.subpat.is_none() => pattern.ident.clone(),
            _ => format_ident!("__laravel_argument_{index}"),
        };
        let ty = &argument.ty;
        parameters.push(quote!(#binding: #ty));
        bindings.push(binding);
        patterns.push(&argument.pat);
        types.push(ty);
    }

    let attributes = &function.attrs;
    let visibility = &function.vis;
    let name = &signature.ident;
    let output = &signature.output;
    let body = &function.block;

    // rustc checks the bounds at the call and again at the `.await`, and reports them once per span...
    let span = syntax::output_span(signature);
    // A closure rather than a nested function, so the body can still name the impl's `Self`...
    let call = if bindings.is_empty() {
        quote_spanned!(span=> ::laravel::once(async || #output #body).await)
    } else {
        // A key is reported at its argument's type, and resolves where the parameter it names does...
        let keys = bindings.iter().zip(&types).map(|(binding, ty)| {
            let mut key = binding.clone();
            key.set_span(ty.span().resolved_at(binding.span()));
            key
        });
        quote_spanned!(span=> ::laravel::once_for((#(#keys,)*), async |(#(#patterns,)*): (#(#types,)*)| #output #body).await)
    };

    Ok(quote! {
        #(#attributes)*
        #visibility async fn #name(#(#parameters),*) #output {
            #call
        }
    })
}

fn has_reference(ty: &Type) -> bool {
    match ty {
        Type::Reference(reference) => {
            !reference
                .lifetime
                .as_ref()
                .is_some_and(|lifetime| lifetime.ident == "static")
                || has_reference(&reference.elem)
        }
        Type::Path(path) => path.path.segments.iter().any(|segment| match &segment.arguments {
            syn::PathArguments::AngleBracketed(arguments) => arguments.args.iter().any(|argument| match argument {
                syn::GenericArgument::Type(ty) => has_reference(ty),
                syn::GenericArgument::Lifetime(lifetime) => lifetime.ident != "static",
                _ => false,
            }),
            _ => false,
        }),
        Type::Tuple(tuple) => tuple.elems.iter().any(has_reference),
        Type::Slice(slice) => has_reference(&slice.elem),
        Type::Array(array) => has_reference(&array.elem),
        Type::Paren(inner) => has_reference(&inner.elem),
        Type::Group(inner) => has_reference(&inner.elem),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_functions_have_actionable_errors() {
        for (input, message) in [
            ("fn team() -> Team {}", "safe async function"),
            ("async fn team<T>() -> T {}", "without generic parameters"),
            ("async fn team(&self) -> Team {}", "can't take `self`"),
            ("async fn user(name: &str) -> User {}", "owned values"),
            ("async fn user(names: Vec<&str>) -> User {}", "owned values"),
            ("async fn user(name: Cow<'_, str>) -> User {}", "owned values"),
        ] {
            let error = expand(syn::parse_str(input).unwrap()).unwrap_err();
            assert!(error.to_string().contains(message), "{input}: {error}");
        }
    }

    #[test]
    fn a_result_that_cant_be_cloned_is_reported_once_at_the_return_type() {
        let input = "async fn find(id: u64) -> Team { Team }";
        let output = expand(syn::parse_str(input).unwrap()).unwrap();

        for ident in ["once_for", "await"] {
            assert_eq!(
                syntax::columns(output.clone(), ident),
                [input.find("Team").unwrap()],
                "`{ident}`"
            );
        }
    }

    #[test]
    fn an_argument_that_cant_be_hashed_is_reported_at_its_type() {
        let input = "async fn find(id: u64, filter: Filter) -> User { User }";
        let output = expand(syn::parse_str(input).unwrap()).unwrap();

        let (name, ty) = (input.find("filter").unwrap(), input.find("Filter").unwrap());
        assert_eq!(syntax::columns(output, "filter"), [name, ty, name]);
    }

    #[test]
    fn the_signature_keeps_plain_parameter_names() {
        let input = "async fn user(mut id: u64, (team, role): (u64, String)) -> User {}";
        let output = expand(syn::parse_str(input).unwrap()).unwrap();
        let function: ItemFn = syn::parse2(output).unwrap();
        let signature = &function.sig;

        assert_eq!(
            quote!(#signature).to_string(),
            quote!(async fn user(id: u64, __laravel_argument_1: (u64, String)) -> User).to_string()
        );
    }

    #[test]
    fn static_borrows_are_owned_enough() {
        for input in [
            "async fn user(name: &'static str) -> User {}",
            "async fn user(name: Cow<'static, str>) -> User {}",
        ] {
            assert!(expand(syn::parse_str(input).unwrap()).is_ok(), "{input}");
        }
    }
}
