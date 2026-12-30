//! `#[laravel::query]`: a request query string struct, with lenient fallbacks and field defaults.

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::{Fields, ItemStruct, Meta, MetaNameValue};

use crate::syntax::{NoArguments, serde_default, sometimes_inner};

pub(crate) fn expand(_: NoArguments, mut item: ItemStruct) -> syn::Result<TokenStream> {
    let Fields::Named(fields) = &mut item.fields else {
        return Err(syn::Error::new_spanned(
            &item.ident,
            "`query` requires a struct with named fields",
        ));
    };

    let struct_defaults = serde_default(&item.attrs);
    let mut default_fns = Vec::new();
    let name = &item.ident;
    let (impl_generics, ty_generics, where_clause) = item.generics.split_for_impl();
    let turbofish = ty_generics.as_turbofish();
    let type_path = format!("{name}{}", quote!(#turbofish));

    for field in fields.named.iter_mut() {
        let mut field_default = None;
        let mut kept = Vec::with_capacity(field.attrs.len());

        for attr in std::mem::take(&mut field.attrs) {
            if !attr.path().is_ident("default") {
                kept.push(attr);
                continue;
            }
            if field_default.is_some() {
                return Err(syn::Error::new_spanned(attr, "duplicate `#[default]` attribute"));
            }
            match attr.meta {
                Meta::Path(_) => field_default = Some(None),
                Meta::NameValue(MetaNameValue { value, .. }) => field_default = Some(Some(value)),
                Meta::List(list) => {
                    return Err(syn::Error::new_spanned(
                        list,
                        "use `#[default]` or `#[default = value]`",
                    ));
                }
            }
        }
        field.attrs = kept;

        let has_serde_default = serde_default(&field.attrs);
        if let Some(value) = field_default {
            if has_serde_default {
                return Err(syn::Error::new_spanned(
                    field,
                    "use either `#[default]` or `#[serde(default)]`, not both",
                ));
            }
            match value {
                None => field.attrs.push(syn::parse_quote!(#[serde(default)])),
                Some(expr) => {
                    let ident = field.ident.as_ref().expect("named field");
                    let fn_name = format_ident!("__laravel_default_{}", ident.to_string().trim_start_matches("r#"));
                    let path = format!("{type_path}::{fn_name}");
                    let ty = &field.ty;
                    default_fns.push(quote! {
                        #[doc(hidden)]
                        fn #fn_name() -> #ty {
                            #expr
                        }
                    });
                    field.attrs.push(syn::parse_quote!(#[serde(default = #path)]));
                }
            }
        } else if !struct_defaults && !has_serde_default && sometimes_inner(&field.ty).is_some() {
            field.attrs.push(syn::parse_quote!(#[serde(default)]));
        }
    }

    let defaults_impl = (!default_fns.is_empty()).then(|| {
        quote! {
            impl #impl_generics #name #ty_generics #where_clause {
                #(#default_fns)*
            }
        }
    });

    Ok(quote! {
        #[derive(
            ::laravel::validation::__private::serde::Deserialize,
            ::laravel::validation::Validate,
            ::laravel::validation::__private::QueryInput,
        )]
        #[serde(crate = "::laravel::validation::__private::serde")]
        #item
        #defaults_impl
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expand_str(args: &str, item: &str) -> syn::Result<String> {
        expand(syn::parse_str(args)?, syn::parse_str(item)?).map(|tokens| tokens.to_string())
    }

    #[test]
    fn a_query_struct_expands_defaults_and_derives_query_input() {
        let expanded = expand_str(
            "",
            "pub struct Search { #[default] pub q: String, #[default = 1] pub page: u32, pub status: Option<String> }",
        )
        .unwrap();

        assert!(expanded.contains("QueryInput"), "{expanded}");
        assert!(expanded.contains("# [serde (default)] pub q"), "{expanded}");
        assert!(
            expanded.contains("# [serde (default = \"Search::__laravel_default_page\")] pub page"),
            "{expanded}"
        );
        assert!(
            expanded.contains("fn __laravel_default_page () -> u32 { 1 }"),
            "{expanded}"
        );
    }

    #[test]
    fn invalid_query_attributes_have_clear_errors() {
        for (args, item, expected) in [
            ("strict", "struct Search { q: String }", "takes no arguments"),
            ("", "struct Search(String);", "requires a struct with named fields"),
            (
                "",
                "struct Search { #[default(1)] page: u32 }",
                "use `#[default]` or `#[default = value]`",
            ),
            (
                "",
                "struct Search { #[default] #[default] q: String }",
                "duplicate `#[default]` attribute",
            ),
            (
                "",
                "struct Search { #[default] #[serde(default)] q: String }",
                "use either `#[default]` or `#[serde(default)]`, not both",
            ),
        ] {
            let error = expand_str(args, item).unwrap_err().to_string();
            assert!(error.contains(expected), "expected `{expected}`, got `{error}`");
        }
    }
}
