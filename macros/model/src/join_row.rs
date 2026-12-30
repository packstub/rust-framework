use proc_macro2::TokenStream;
use quote::{ToTokens, format_ident, quote, quote_spanned};
use syn::ext::IdentExt;
use syn::parse::{Parse, ParseStream};
use syn::spanned::Spanned;
use syn::{Fields, ItemStruct, LitStr, Meta, Token};

use crate::model::{Column, column_lint, derives, derives_deserialize, snake_case};
use crate::syntax;

/// The prefix of the names that a query selects a join row's columns under, so they can't take
/// the related model's columns of the same names.
const PREFIX: &str = "laravel_join_";

/// `#[join_row(table = "..")]`.
pub(crate) struct Options {
    table: Option<LitStr>,
}

impl Parse for Options {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut table = None;
        for option in syn::punctuated::Punctuated::<Meta, Token![,]>::parse_terminated(input)? {
            let Meta::NameValue(option) = option else {
                return Err(syn::Error::new_spanned(option, "`#[join_row]` takes `table`"));
            };
            if !option.path.is_ident("table") {
                return Err(syn::Error::new_spanned(&option.path, "`#[join_row]` takes `table`"));
            }
            if table.is_some() {
                return Err(syn::Error::new_spanned(&option.path, "`table` is given twice"));
            }
            table = Some(syntax::string(&option.value, "table")?);
        }

        Ok(Self { table })
    }
}

pub(crate) fn expand(options: Options, mut item: ItemStruct) -> syn::Result<TokenStream> {
    crate::without_generics(&item.generics, "`#[join_row]` requires a struct")?;
    let Fields::Named(fields) = &mut item.fields else {
        return Err(syn::Error::new_spanned(
            &item.ident,
            "`#[join_row]` requires a struct with named fields",
        ));
    };
    derives_deserialize(&item.attrs, "join_row")?;
    let name = &item.ident;
    let vis = &item.vis;
    let table = options
        .table
        .unwrap_or_else(|| LitStr::new(&snake_case(&name.to_string()), name.span()));
    let columns = fields
        .named
        .iter_mut()
        .map(Column::of)
        .collect::<syn::Result<Vec<_>>>()?;
    if let Some(key) = columns.iter().find(|column| column.is_key) {
        return Err(syn::Error::new_spanned(
            &key.ident,
            "a join row has no key; `#[key]` goes on a model's field",
        ));
    }

    let laravel = quote!(::laravel::model);
    let values = format_ident!("{name}Values");
    let selected = |name: &LitStr| LitStr::new(&format!("{PREFIX}{}", name.value()), name.span());
    let morphs = columns
        .iter()
        .filter_map(|column| MorphKey::of(column, name).transpose())
        .collect::<syn::Result<Vec<_>>>()?;
    let columns: Vec<&Column> = columns
        .iter()
        .filter(|column| !morphs.iter().any(|morph| morph.ident == column.ident))
        .collect();
    let entries = columns
        .iter()
        .map(|column| {
            let column_name = &column.name;
            let selected = selected(column_name);
            let required = !column.optional && !column.default && !column.is_timestamp() && column.name.value() != "id";
            quote!(#laravel::JoinColumn { name: #column_name, selected: #selected, required: #required })
        })
        .chain(morphs.iter().flat_map(|morph| {
            [&morph.type_column, &morph.id_column].map(|column_name| {
                let selected = selected(column_name);
                quote!(#laravel::JoinColumn { name: #column_name, selected: #selected, required: false })
            })
        }));
    let decoded = columns
        .iter()
        .map(|Column { ident, ty, name, .. }| {
            let selected = selected(name);
            quote_spanned!(ty.span()=> #ident: __laravel_row.try_get::<#ty>(#selected)?)
        })
        .chain(morphs.iter().map(|morph| {
            let MorphKey {
                ident,
                type_column,
                id_column,
                ..
            } = morph;
            let (type_selected, id_selected) = (selected(type_column), selected(id_column));
            quote!(#ident: #laravel::MorphKey::__decode(__laravel_row, #type_selected, #id_selected)?)
        }));
    let stamp = |field: &str| match columns.iter().find(|column| column.ident == field) {
        Some(column) => {
            let column_name = &column.name;
            quote!(::core::option::Option::Some(#column_name))
        }
        None => quote!(::core::option::Option::None),
    };
    let created_at = stamp("created_at");
    let updated_at = stamp("updated_at");
    let constants = columns.iter().map(|column| {
        let doc = format!("The `{}` column of `{}`.", column.name.value(), table.value());
        column.constant(vis, &table, doc)
    });
    let values_doc = format!(
        "Start values for a `{}` row, for the writes of a relation whose join row is `{name}`, with a setter per column.",
        table.value()
    );
    let builder_doc = format!(
        "Values for a `{}` row, which [`{name}::values`] starts, and which a relation's `attach`, `sync`, `toggle`, and `update_join_row` take.",
        table.value()
    );
    let morph_constants = morphs.iter().map(|morph| {
        let MorphKey {
            ident,
            marker,
            type_column,
            id_column,
            ..
        } = morph;
        let lint = column_lint(ident);
        let doc = format!(
            "The `{}` and `{}` columns of `{}`, which `#[morph_to_many]` and `#[morphed_by_many]` name.",
            type_column.value(),
            id_column.value(),
            table.value()
        );
        quote! {
            #[doc = #doc]
            #lint
            #vis const #ident: #laravel::JoinMorphColumns<#marker> = #laravel::JoinMorphColumns::__new();
        }
    });
    let markers = morphs.iter().map(|morph| {
        let MorphKey {
            enumeration,
            marker,
            type_column,
            id_column,
            ..
        } = morph;
        quote! {
            #[doc(hidden)]
            #[expect(non_camel_case_types, reason = "named as the join row and field are written")]
            #vis struct #marker;

            impl #laravel::JoinMorphField for #marker {
                type Row = #name;
                type Enum = #enumeration;
                const TYPE: &'static str = #type_column;
                const ID: &'static str = #id_column;
            }
        }
    });
    let setters = columns.iter().map(|Column { ident, ty, name, .. }| {
        let doc = format!("Set `{}`.", name.value());
        quote_spanned! {ty.span()=>
            #[doc = #doc]
            #vis fn #ident(self, value: impl #laravel::IntoJoinValue<#ty>) -> Self {
                Self(self.0.__with(#name, #laravel::IntoJoinValue::<#ty>::__value(value)))
            }
        }
    });

    let derives = derives();

    Ok(quote! {
        #derives
        #item

        impl #laravel::JoinRow for #name {
            const TABLE: &'static str = #table;
            const __COLUMNS: &'static [#laravel::JoinColumn] = &[#(#entries),*];
            const __CREATED_AT: ::core::option::Option<&'static str> = #created_at;
            const __UPDATED_AT: ::core::option::Option<&'static str> = #updated_at;

            fn __from_row(__laravel_row: &::laravel::db::Row) -> ::laravel::Result<Self> {
                ::core::result::Result::Ok(Self { #(#decoded),* })
            }
        }

        impl<__LaravelModel: #laravel::Model> #laravel::QueryTable<__LaravelModel> for #name {}

        impl #laravel::FillTarget for #name {
            type Values = #laravel::JoinValues<Self>;
        }

        #(#markers)*

        impl #name {
            #(#constants)*

            #(#morph_constants)*

            #[doc = #values_doc]
            #vis fn values() -> #values {
                #values(#laravel::JoinValues::__new())
            }
        }

        #[doc = #builder_doc]
        #[derive(::core::clone::Clone, ::core::fmt::Debug)]
        #[must_use = "join-row values do nothing until a write takes them"]
        #vis struct #values(#laravel::JoinValues<#name>);

        #[allow(clippy::wrong_self_convention, reason = "each setter is named after its field")]
        impl #values {
            #(#setters)*

            /// Set the columns that a fill struct fills, the same as `..input` in `joined!`.
            #vis fn fill(mut self, input: impl #laravel::Fill<#name>) -> Self {
                #laravel::Fill::__fill(input, &mut self.0);
                self
            }
        }

        impl ::core::convert::From<#values> for #laravel::JoinValues<#name> {
            fn from(values: #values) -> Self {
                values.0
            }
        }
    })
}

/// A `MorphKey<Taggable>` field, such as `taggable`, which reads the `taggable_type` and
/// `taggable_id` columns.
struct MorphKey {
    ident: syn::Ident,
    enumeration: TokenStream,
    marker: syn::Ident,
    type_column: LitStr,
    id_column: LitStr,
}

impl MorphKey {
    fn of(column: &Column, row: &syn::Ident) -> syn::Result<Option<Self>> {
        let ty: syn::Type = syn::parse2(column.ty.clone())?;
        if let Some(inner) = syntax::option_inner(&ty)
            && syntax::type_argument(inner, "MorphKey").is_some()
        {
            return Err(syn::Error::new_spanned(
                &column.ty,
                "a join row's `MorphKey` field can't be an `Option`; every row of a morph join table links a model",
            ));
        }
        let Some(enumeration) = syntax::type_argument(&ty, "MorphKey") else {
            return Ok(None);
        };
        let field = column.ident.unraw().to_string();
        if column.name.value() != field {
            return Err(syn::Error::new_spanned(
                &column.name,
                format!("a `MorphKey` field reads `{field}_type` and `{field}_id`; rename the field instead"),
            ));
        }
        Ok(Some(Self {
            ident: column.ident.clone(),
            enumeration: enumeration.to_token_stream(),
            marker: format_ident!("__laravel_join_morph_{row}_{field}"),
            type_column: LitStr::new(&format!("{field}_type"), column.ident.span()),
            id_column: LitStr::new(&format!("{field}_id"), column.ident.span()),
        }))
    }
}
