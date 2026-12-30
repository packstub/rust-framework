//! The syntax checks and entry points that Laravel for Rust's procedural macro crates share.
//!
//! This crate is internal, and its API changes without notice.

extern crate proc_macro;

use std::fmt::Display;

use proc_macro2::{Span, TokenStream};
use quote::{ToTokens, quote};
use syn::parse::{Parse, ParseStream};
use syn::spanned::Spanned;
use syn::{
    Attribute, Expr, ExprLit, FnArg, GenericArgument, Ident, ImplItem, ImplItemFn, Item, ItemFn, ItemImpl, Lit, LitStr,
    PathArguments, ReturnType, Signature, Type, Visibility,
};

/// Parse a macro's input and expand it, turning either step's error into a compile error.
pub fn expand<T: Parse>(
    input: proc_macro::TokenStream,
    expand: impl FnOnce(T) -> syn::Result<proc_macro2::TokenStream>,
) -> proc_macro::TokenStream {
    syn::parse(input)
        .and_then(expand)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Parse an attribute macro's arguments and the item it's on, then expand them. An item of
/// another kind fails with `placement`, which says where the attribute goes.
pub fn attribute<A: Parse, T: Parse>(
    args: proc_macro::TokenStream,
    input: proc_macro::TokenStream,
    placement: &str,
    expand_item: impl FnOnce(A, T) -> syn::Result<proc_macro2::TokenStream>,
) -> proc_macro::TokenStream {
    item(input.into(), placement)
        .and_then(|item| expand_item(syn::parse(args)?, item))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// The arguments of an attribute that takes none.
#[derive(Debug)]
pub struct NoArguments;

impl Parse for NoArguments {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let args: proc_macro2::TokenStream = input.parse()?;
        if args.is_empty() {
            return Ok(Self);
        }

        Err(syn::Error::new_spanned(args, "this attribute takes no arguments"))
    }
}

/// Parse the item an attribute is on. An item of another kind fails at its name with `placement`,
/// which says where the attribute goes.
pub fn item<T: Parse>(input: TokenStream, placement: &str) -> syn::Result<T> {
    syn::parse2(input.clone()).map_err(|error| {
        // Keep `syn`'s syntax error when the input isn't a valid Rust item at all...
        let span = match syn::parse2::<Item>(input) {
            Ok(Item::Struct(item)) => item.ident.span(),
            Ok(Item::Enum(item)) => item.ident.span(),
            Ok(Item::Fn(item)) => item.sig.ident.span(),
            Ok(Item::Impl(item)) => item.self_ty.span(),
            Ok(_) => error.span(),
            Err(_) => return error,
        };
        syn::Error::new(span, placement)
    })
}

/// The function or impl that an attribute taking either is on.
pub enum FnOrImpl {
    Fn(ItemFn),
    Impl(ItemImpl),
}

impl Parse for FnOrImpl {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        match input.parse()? {
            Item::Fn(function) => Ok(Self::Fn(function)),
            Item::Impl(implementation) => Ok(Self::Impl(implementation)),
            item => Err(syn::Error::new_spanned(item, "expected a function or an impl")),
        }
    }
}

/// Fail with `message` at the signature unless the function is async, safe, not `const`, and has
/// no ABI, generic parameters or variadic arguments.
pub fn require_async(signature: &Signature, message: impl Display) -> syn::Result<()> {
    if signature.asyncness.is_none() || !is_plain(signature) {
        return Err(syn::Error::new_spanned(signature, message));
    }

    Ok(())
}

/// Whether the function is safe, not `const`, and has no ABI, generic parameters or variadic arguments.
pub fn is_plain(signature: &Signature) -> bool {
    signature.unsafety.is_none()
        && signature.constness.is_none()
        && signature.abi.is_none()
        && signature.generics.params.is_empty()
        && signature.generics.where_clause.is_none()
        && signature.variadic.is_none()
}

/// Take the function's visibility and doc comments for the struct a macro generates in its place,
/// leaving the function private so it can nest inside the struct's impl.
pub fn take_visibility_and_docs(function: &mut ItemFn) -> (Visibility, Vec<Attribute>) {
    let visibility = std::mem::replace(&mut function.vis, Visibility::Inherited);
    let (documentation, attributes) = std::mem::take(&mut function.attrs)
        .into_iter()
        .partition(|attribute| attribute.path().is_ident("doc"));
    function.attrs = attributes;

    (visibility, documentation)
}

/// Whether the attributes include serde's `default`, as `#[serde(default)]` or `#[serde(default = "..")]`.
pub fn serde_default(attrs: &[Attribute]) -> bool {
    attrs.iter().filter(|attr| attr.path().is_ident("serde")).any(|attr| {
        attr.parse_args_with(syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated)
            .is_ok_and(|metas| metas.iter().any(|meta| meta.path().is_ident("default")))
    })
}

/// The `T` in `Option<T>`.
pub fn option_inner(ty: &Type) -> Option<&Type> {
    type_argument(ty, "Option")
}

/// The `T` in `Sometimes<T>`.
pub fn sometimes_inner(ty: &Type) -> Option<&Type> {
    type_argument(ty, "Sometimes")
}

/// The `T` in `Wrapper<T>`, when the type's path ends in `wrapper`, such as `Vec` for `Vec<String>`.
pub fn type_argument<'a>(ty: &'a Type, wrapper: &str) -> Option<&'a Type> {
    let Type::Path(path) = ty else {
        return None;
    };
    let segment = path.path.segments.last()?;
    if segment.ident != wrapper {
        return None;
    }
    let PathArguments::AngleBracketed(arguments) = &segment.arguments else {
        return None;
    };

    match arguments.args.first()? {
        GenericArgument::Type(inner) => Some(inner),
        _ => None,
    }
}

/// Whether the type's path ends in `name`, such as `laravel::http::Next` for `Next`.
pub fn is_named(ty: &Type, name: &str) -> bool {
    matches!(ty, Type::Path(path) if path.path.segments.last().is_some_and(|segment| segment.ident == name))
}

/// Whether the type is a shared reference to a type named `name`.
pub fn is_reference_to(ty: &Type, name: &str) -> bool {
    matches!(ty, Type::Reference(reference) if reference.mutability.is_none() && is_named(&reference.elem, name))
}

/// Whether the type is a mutable reference to a type named `name`.
pub fn is_mut_reference_to(ty: &Type, name: &str) -> bool {
    matches!(ty, Type::Reference(reference) if reference.mutability.is_some() && is_named(&reference.elem, name))
}

/// Whether the argument is resolved from the container: `Inject<T>` or `Section<T>`.
pub fn is_dependency(ty: &Type) -> bool {
    is_named(ty, "Inject") || is_named(ty, "Section")
}

/// Where errors about the function's result belong: its return type, or its name when it has none.
pub fn output_span(signature: &Signature) -> Span {
    match &signature.output {
        ReturnType::Type(_, output) => output.span(),
        ReturnType::Default => signature.ident.span(),
    }
}

/// The name of the type an inherent impl without generic parameters is for, or an error naming
/// the `attribute` that requires one.
pub fn inherent_impl<'a>(implementation: &'a ItemImpl, attribute: &str) -> syn::Result<&'a Ident> {
    let generics = &implementation.generics;
    let offending: Option<&dyn ToTokens> = if let Some((_, path, _)) = &implementation.trait_ {
        Some(path)
    } else if !generics.params.is_empty() {
        Some(generics)
    } else {
        generics.where_clause.as_ref().map(|clause| clause as &dyn ToTokens)
    };
    if let Some(offending) = offending {
        return Err(syn::Error::new_spanned(
            offending,
            format!("`{attribute}` requires an inherent impl without generic parameters"),
        ));
    }
    match &*implementation.self_ty {
        Type::Path(path) => Ok(&path.path.segments.last().expect("a type path has a segment").ident),
        ty => Err(syn::Error::new_spanned(
            ty,
            format!("`{attribute}` goes on the impl of a named struct or enum"),
        )),
    }
}

/// The non-empty string literal an `option = ".."` names.
pub fn string(value: &Expr, option: &str) -> syn::Result<LitStr> {
    match value {
        Expr::Lit(ExprLit {
            lit: Lit::Str(value), ..
        }) if !value.value().is_empty() => Ok(LitStr::new(&value.value(), value.span())),
        _ => Err(syn::Error::new_spanned(
            value,
            format!("`{option}` is a string, such as `{option} = \"podcasts\"`"),
        )),
    }
}

/// The stable name a type is registered under: its `name = ".."` option, or else its path.
pub fn registered_name(name: Option<&LitStr>, ident: &Ident) -> TokenStream {
    name.map_or_else(
        || quote!(::std::concat!(::std::module_path!(), "::", ::std::stringify!(#ident))),
        ToTokens::to_token_stream,
    )
}

/// The impl's method or associated function `name`.
pub fn method<'a>(implementation: &'a ItemImpl, name: &str) -> Option<&'a ImplItemFn> {
    implementation.items.iter().find_map(|item| match item {
        ImplItem::Fn(method) if method.sig.ident == name => Some(method),
        _ => None,
    })
}

/// The impl's async method `name`, which must consume `self`.
pub fn consuming_method<'a>(implementation: &'a ItemImpl, name: &str) -> syn::Result<Option<&'a ImplItemFn>> {
    let Some(method) = method(implementation, name) else {
        return Ok(None);
    };

    let signature = &method.sig;
    require_async(
        signature,
        format!("`{name}` must be a safe async method without generic parameters"),
    )?;
    if !matches!(signature.inputs.first(), Some(FnArg::Receiver(receiver)) if receiver.reference.is_none() && receiver.colon_token.is_none())
    {
        return Err(syn::Error::new_spanned(
            &signature.inputs,
            format!("`{name}` must consume `self`"),
        ));
    }

    Ok(Some(method))
}

/// The field that an option such as `foreign_key = "author_id"` names.
pub fn field_ident(name: &LitStr) -> syn::Result<Ident> {
    let value = name.value();
    if syn::parse_str::<Ident>(&value).is_ok() {
        return Ok(Ident::new(&value, name.span()));
    }
    if syn::parse_str::<Ident>(&format!("r#{value}")).is_ok() {
        return Ok(Ident::new_raw(&value, name.span()));
    }

    Err(syn::Error::new(
        name.span(),
        "name a field of the model, such as `\"author_id\"`",
    ))
}

/// The column each `ident` in the expansion is spanned at, which is where the compiler points when
/// the code around it doesn't type-check. An ident the macro spans at its own call site is at `0`.
#[cfg(feature = "span-locations")]
pub fn columns(expansion: TokenStream, ident: &str) -> Vec<usize> {
    expansion
        .into_iter()
        .flat_map(|token| match token {
            proc_macro2::TokenTree::Group(group) => columns(group.stream(), ident),
            proc_macro2::TokenTree::Ident(found) if found == ident => vec![found.span().start().column],
            _ => Vec::new(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLACEMENT: &str = "`#[job]` goes on the impl of a job struct";

    fn error_at<T: Parse>(input: &str) -> (String, usize) {
        let Err(error) = item::<T>(input.parse().unwrap(), PLACEMENT) else {
            panic!("`{input}` parsed");
        };

        (error.to_string(), error.span().start().column)
    }

    #[test]
    fn an_item_of_another_kind_fails_at_its_name_with_the_placement() {
        for (input, column) in [
            ("pub struct SendEmail { to: String }", 11),
            ("pub enum SendEmail { A }", 9),
            ("pub fn send_email() {}", 7),
        ] {
            assert_eq!(error_at::<ItemImpl>(input), (PLACEMENT.to_owned(), column), "{input}");
        }
        assert_eq!(error_at::<ItemFn>("impl SendEmail {}"), (PLACEMENT.to_owned(), 5));
        assert_eq!(error_at::<FnOrImpl>("struct SendEmail;").0, PLACEMENT);
    }
}
