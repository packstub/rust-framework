use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};
use syn::spanned::Spanned;
use syn::{Attribute, Data, DataStruct, DeriveInput, Field, Fields, Ident, LitStr, Path};

pub(crate) fn expand(input: DeriveInput) -> syn::Result<TokenStream> {
    crate::without_generics(&input.generics, "`Fill` requires a struct")?;
    let model = model(&input.attrs, &input.ident)?;
    let Data::Struct(DataStruct {
        fields: Fields::Named(fields),
        ..
    }) = &input.data
    else {
        return Err(syn::Error::new_spanned(
            &input.ident,
            "`Fill` requires a struct with named fields",
        ));
    };

    let mut sets = Vec::new();
    let mut copies = Vec::new();
    let mut filled_types = Vec::new();
    for field in &fields.named {
        let ident = field.ident.as_ref().expect("named fields have names");
        let Some(column) = column(field)? else {
            continue;
        };
        let set = if crate::syntax::sometimes_inner(&field.ty).is_some() {
            quote!(__sometimes)
        } else {
            quote!(__set)
        };
        sets.push(quote_spanned! {field.ty.span()=>
            __laravel_values.#set(#model::#column, self.#ident);
        });
        copies.push(quote! {
            __laravel_values.#set(#model::#column, ::core::clone::Clone::clone(&self.#ident));
        });
        filled_types.push(&field.ty);
    }
    let name = &input.ident;

    // Higher-ranked bounds defer the check to by-ref fills so non-`Clone` fields fill by value...
    Ok(quote! {
        impl ::laravel::model::Fill<#model> for #name {
            fn __fill(self, __laravel_values: &mut <#model as ::laravel::model::FillTarget>::Values) {
                #(#sets)*
            }
        }

        impl ::laravel::model::FillRef<#model> for #name
        where
            #(for<'__laravel> #filled_types: ::core::clone::Clone,)*
        {
            fn __fill_ref(&self, __laravel_values: &mut <#model as ::laravel::model::FillTarget>::Values) {
                #(#copies)*
            }
        }
    })
}

/// The model that the container's `#[fills(Model)]` names.
fn model(attrs: &[Attribute], name: &Ident) -> syn::Result<Path> {
    let mut models = attrs.iter().filter(|attr| attr.path().is_ident("fills"));
    let (Some(attr), None) = (models.next(), models.next()) else {
        return Err(syn::Error::new_spanned(
            name,
            "name the model that `Fill` fills once, such as `#[fills(User)]`",
        ));
    };

    attr.parse_args()
}

/// The model column that a field fills: the field's own name, or the one `#[fill(column = "..")]`
/// names. `None` for a field marked `#[fill(skip)]`, which fills no column.
fn column(field: &Field) -> syn::Result<Option<Ident>> {
    let ident = field.ident.as_ref().expect("named fields have names");
    let mut column: Option<LitStr> = None;
    let mut skip = false;
    for attr in field.attrs.iter().filter(|attr| attr.path().is_ident("fill")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("skip") {
                skip = true;
                return Ok(());
            }
            if !meta.path.is_ident("column") {
                return Err(meta.error("`Fill` fields take `#[fill(column = \"..\")]` or `#[fill(skip)]`"));
            }
            if column.is_some() {
                return Err(meta.error("`column` is given twice"));
            }
            column = Some(meta.value()?.parse()?);
            Ok(())
        })?;
    }
    if skip {
        return match column {
            Some(column) => Err(syn::Error::new_spanned(column, "a skipped field fills no column")),
            None => Ok(None),
        };
    }

    column
        .map_or_else(|| Ok(ident.clone()), |column| crate::syntax::field_ident(&column))
        .map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_fills_have_actionable_errors() {
        for (input, message) in [
            ("struct Register { name: String }", "such as `#[fills(User)]`"),
            (
                "#[fill(User)] struct Register { name: String }",
                "such as `#[fills(User)]`",
            ),
            (
                "#[fills(User)] #[fills(Post)] struct Register { name: String }",
                "such as `#[fills(User)]`",
            ),
            (
                "#[fills(User)] struct Register(String);",
                "requires a struct with named fields",
            ),
            (
                "#[fills(User)] struct Register<T> { name: T }",
                "without generic parameters",
            ),
            (
                "#[fills(User)] struct Register { #[fill(rename = \"a\")] name: String }",
                "`#[fill(column",
            ),
            (
                "#[fills(User)] struct Register { #[fill(column = \"a\", column = \"b\")] name: String }",
                "`column` is given twice",
            ),
            (
                "#[fills(User)] struct Register { #[fill(skip, column = \"a\")] name: String }",
                "a skipped field fills no column",
            ),
            (
                "#[fills(User)] struct Register { #[fill(column = \"two words\")] name: String }",
                "name a field of the model",
            ),
        ] {
            let error = expand(syn::parse_str(input).unwrap()).unwrap_err().to_string();
            assert!(error.contains(message), "{input}: {error}");
        }
    }
}
