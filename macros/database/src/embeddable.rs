//! `#[derive(db::Embed)]`: a struct whose fields are columns of a model's table, which a model
//! field marked `#[embed]` holds.

use proc_macro2::TokenStream;
use quote::{format_ident, quote, quote_spanned};
use syn::ext::IdentExt;
use syn::spanned::Spanned;
use syn::{Data, DataStruct, DeriveInput, Fields};

use crate::syntax;

pub(crate) fn expand(input: DeriveInput) -> syn::Result<TokenStream> {
    if !input.generics.params.is_empty() || input.generics.where_clause.is_some() {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "`db::Embed` requires a struct without generic parameters",
        ));
    }
    let Data::Struct(DataStruct {
        fields: Fields::Named(fields),
        ..
    }) = &input.data
    else {
        return Err(syn::Error::new_spanned(
            &input.ident,
            "`db::Embed` requires a struct with named fields, one per column",
        ));
    };
    if fields.named.is_empty() {
        return Err(syn::Error::new_spanned(
            &input.ident,
            "`db::Embed` requires at least one field, one per column",
        ));
    }

    let name = &input.ident;
    let vis = &input.vis;
    let columns = format_ident!("{name}Columns");
    let laravel = quote!(::laravel::model);
    let idents: Vec<_> = fields
        .named
        .iter()
        .map(|field| field.ident.as_ref().expect("named fields have names"))
        .collect();
    let types: Vec<_> = fields.named.iter().map(|field| &field.ty).collect();
    let names: Vec<String> = idents.iter().map(|ident| ident.unraw().to_string()).collect();
    let indexes: Vec<usize> = (0..idents.len()).collect();
    let count = idents.len();
    let first = idents[0];
    let getters: Vec<_> = idents
        .iter()
        .map(|ident| format_ident!("__laravel_get_{}", ident.unraw()))
        .collect();
    let setters: Vec<_> = idents
        .iter()
        .map(|ident| format_ident!("__laravel_get_mut_{}", ident.unraw()))
        .collect();
    let values: Vec<_> = idents
        .iter()
        .map(|ident| format_ident!("__laravel_value_{}", ident.unraw()))
        .collect();
    let required = types.iter().map(|ty| syntax::option_inner(ty).is_none());
    let column_fields = fields.named.iter().zip(&names).map(|(field, column)| {
        let ident = &field.ident;
        let ty = &field.ty;
        let field_vis = &field.vis;
        let doc = format!("The column of `{column}`.");
        quote_spanned!(ty.span()=> #[doc = #doc] #field_vis #ident: #laravel::Column<M, #ty>)
    });
    let doc = format!(
        "The typed columns of a model field that holds a `{name}`, such as `Order::total`, with a column per field."
    );

    Ok(quote! {
        #[doc = #doc]
        #vis struct #columns<M> {
            #(#column_fields,)*
        }

        impl<M> ::core::clone::Clone for #columns<M> {
            fn clone(&self) -> Self {
                *self
            }
        }

        impl<M> ::core::marker::Copy for #columns<M> {}

        impl<M> ::core::fmt::Debug for #columns<M> {
            fn fmt(&self, __laravel_formatter: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                __laravel_formatter
                    .debug_struct(::core::stringify!(#columns))
                    #(.field(#names, &self.#idents))*
                    .finish()
            }
        }

        impl<M> #columns<M> {
            /// Build the condition that each column equals the matching field of `value`.
            #vis fn eq(self, value: &#name) -> ::laravel::db::Condition
            where
                M: 'static,
            {
                #(self.#idents.eq(::core::clone::Clone::clone(&value.#idents)))&*
            }

            /// Build the condition that some column doesn't equal the matching field of `value`.
            ///
            /// The condition matches the same rows as `!self.eq(value)`, including rows with NULL
            /// columns.
            #vis fn ne(self, value: &#name) -> ::laravel::db::Condition {
                #(self.#idents.ne(::core::clone::Clone::clone(&value.#idents)))|*
            }
        }

        impl<M: 'static> #laravel::ColumnsOf<M> for #columns<M> {
            type Value = #name;

            fn __name(&self) -> &'static str {
                self.#first.name()
            }

            fn __names(&self, names: &mut ::std::vec::Vec<&'static str>) {
                #(names.push(self.#idents.name());)*
            }

            fn __put(&self, value: #name, draft: &mut #laravel::Draft<M>) {
                #(draft.set(self.#idents, value.#idents);)*
            }

            fn __apply(&self, value: #name, model: &mut M) {
                #(*self.#idents.__get_mut(model) = value.#idents;)*
            }
        }

        impl ::laravel::model::Embed for #name {
            type Of<M: 'static> = #columns<M>;

            const __NAMES: &'static [&'static str] = &[#(#names),*];

            fn __decode(
                __laravel_row: &::laravel::db::Row,
                __laravel_names: &'static [&'static str],
            ) -> ::laravel::Result<Self> {
                ::core::result::Result::Ok(Self {
                    #(#idents: __laravel_row.try_get::<#types>(__laravel_names[#indexes])?,)*
                })
            }
        }

        impl #name {
            #[doc(hidden)]
            #vis const fn __columns<M, P: #laravel::__Embed<M, Value = Self>>(
                table: &'static str,
                names: &'static [&'static str],
            ) -> #columns<M> {
                #columns {
                    #(#idents: #laravel::Column::__new(
                        table,
                        names[#indexes],
                        Self::#getters::<M, P>,
                        Self::#setters::<M, P>,
                    ),)*
                }
            }

            #[doc(hidden)]
            #vis const fn __fields<M, P: #laravel::__Embed<M, Value = Self>>(
                names: &'static [&'static str],
                field: &'static str,
                setters: &'static [&'static str],
            ) -> [#laravel::Field<M>; #count] {
                [#(#laravel::Field {
                    name: names[#indexes],
                    field,
                    value: Self::#values::<M, P>,
                    required: #required,
                    relations: setters,
                }),*]
            }

            #(
                fn #getters<M, P: #laravel::__Embed<M, Value = Self>>(model: &M) -> &#types {
                    &P::get(model).#idents
                }

                fn #setters<M, P: #laravel::__Embed<M, Value = Self>>(model: &mut M) -> &mut #types {
                    &mut P::get_mut(model).#idents
                }

                fn #values<M, P: #laravel::__Embed<M, Value = Self>>(model: &M) -> ::laravel::db::Value<'_> {
                    #laravel::__value::<#types>(&P::get(model).#idents)
                }
            )*
        }
    })
}
