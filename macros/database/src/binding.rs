//! Derives that let `query!` bind an application type as a value.

use proc_macro2::{Ident, TokenStream};
use quote::{format_ident, quote};
use syn::{Data, DeriveInput, Fields, Generics, parse_quote};

pub(crate) fn expand_json(input: DeriveInput) -> TokenStream {
    let name = &input.ident;
    let named = matches!(&input.data, Data::Struct(data) if matches!(data.fields, Fields::Named(_)));
    let (implementation, types, constraints) = input.generics.split_for_impl();
    let predicates: Vec<_> = constraints
        .into_iter()
        .flat_map(|clause| clause.predicates.iter())
        .collect();
    // A type that only serializes, such as one that borrows its fields, still binds. The bound is...
    // higher-ranked so that it isn't a trivially false bound on a type without generics...
    let decode = quote! {
        impl #implementation ::laravel::db::Decode for #name #types
        where
            #(#predicates,)*
            for<'__decode> #name #types: ::laravel::db::__DeserializeOwned,
        {
            fn decode(__laravel_row: &::laravel::db::Row, __laravel_index: usize) -> ::laravel::Result<Self> {
                <::laravel::db::Json<Self> as ::laravel::db::Decode>::decode(__laravel_row, __laravel_index).map(|__laravel_json| __laravel_json.0)
            }
        }
    };
    // An `Encrypted` column of the type encrypts its JSON. The bounds are higher-ranked for the...
    // same reason as `decode`'s...
    let encryptable = quote! {
        impl #implementation ::laravel::crypt::Encryptable for #name #types
        where
            #(#predicates,)*
            for<'__encrypt> #name #types: ::laravel::db::__Serialize
                + ::laravel::db::__DeserializeOwned
                + ::core::clone::Clone
                + ::core::marker::Send
                + ::core::marker::Sync
                + 'static,
        {
            fn __encrypt(&self, encrypter: &::laravel::crypt::Encrypter) -> ::laravel::Result<::std::string::String> {
                ::laravel::crypt::__encrypt_json(self, encrypter)
            }

            fn __decrypt(
                payload: &str,
                encrypter: &::laravel::crypt::Encrypter,
            ) -> ::laravel::Result<(Self, bool)> {
                ::laravel::crypt::__decrypt_json(payload, encrypter)
            }

            fn __same(&self, other: &Self) -> bool {
                ::laravel::crypt::__same_json(self, other)
            }
        }
    };
    // A form field of the type validates as the JSON it serializes to. A struct with named fields...
    // validates field by field instead, through `#[laravel::input]` or `Validate`...
    let project = (!named).then(|| {
        quote! {
            impl #implementation ::laravel::validation::__private::Project for #name #types
            where
                #(#predicates,)*
                for<'__project> #name #types: ::laravel::db::__Serialize,
            {
                fn project<'__laravel_a>(
                    &'__laravel_a self,
                    _: ::core::option::Option<&'__laravel_a ::laravel::validation::InputValue>,
                    _: &::laravel::validation::__private::ProjectContext,
                ) -> ::laravel::validation::__private::Decoded<'__laravel_a> {
                    ::laravel::validation::__private::project_json(self)
                }
            }
        }
    });
    let json_column = quote! {
        impl #implementation ::laravel::model::__Json for #name #types #constraints {}
    };
    let binding = binding(name, input.generics, format_ident!("json"), format_ident!("Json"));

    quote!(#binding #decode #encryptable #project #json_column)
}

pub(crate) fn expand_enum(input: DeriveInput) -> syn::Result<TokenStream> {
    let Data::Enum(data) = &input.data else {
        return Err(syn::Error::new_spanned(
            &input.ident,
            "`Enum` requires a fieldless enum",
        ));
    };
    for variant in &data.variants {
        if !matches!(variant.fields, Fields::Unit) {
            return Err(syn::Error::new_spanned(
                variant,
                "`Enum` requires fieldless variants; use `db::Json` to store an enum with data",
            ));
        }
    }

    let name = input.ident;
    let (implementation, types, constraints) = input.generics.split_for_impl();
    let decode = quote! {
        impl #implementation ::laravel::db::Decode for #name #types #constraints {
            fn decode(__laravel_row: &::laravel::db::Row, __laravel_index: usize) -> ::laravel::Result<Self> {
                ::laravel::db::__decode_enum(__laravel_row, __laravel_index)
            }
        }
    };
    // A form field reads the variant's serde name, so rules see one spelling whichever alias the...
    // request used...
    let project = quote! {
        impl #implementation ::laravel::validation::__private::Project for #name #types #constraints {
            fn project<'__laravel_a>(
                &'__laravel_a self,
                _: ::core::option::Option<&'__laravel_a ::laravel::validation::InputValue>,
                _: &::laravel::validation::__private::ProjectContext,
            ) -> ::laravel::validation::__private::Decoded<'__laravel_a> {
                ::laravel::validation::__private::project_enum(self)
            }
        }

        impl #implementation ::laravel::validation::IntoRuleChoice for #name #types #constraints {
            fn into_rule_choice(self) -> ::std::string::String {
                let ::laravel::validation::__private::Decoded::String(name) =
                    ::laravel::validation::__private::project_enum(&self)
                else {
                    ::core::panic!("{} must serialize to a string to use it in a validation rule", ::core::stringify!(#name));
                };
                name.into_string()
            }
        }

        impl #implementation ::core::convert::From<#name #types> for ::laravel::validation::RuleValue #constraints {
            fn from(variant: #name #types) -> Self {
                Self::from(::laravel::validation::IntoRuleChoice::into_rule_choice(variant))
            }
        }
    };
    let variants = data.variants.iter().map(|variant| &variant.ident);
    let list = quote! {
        impl #implementation ::laravel::Enum for #name #types #constraints {
            const VARIANTS: &'static [Self] = &[#(Self::#variants),*];
        }
    };
    let binding = binding(&name, input.generics, format_ident!("__enum"), format_ident!("Text"));

    Ok(quote! {
        ::laravel::__database! { #binding #decode }
        #project
        #list
    })
}

pub(crate) fn expand_newtype(input: DeriveInput) -> syn::Result<TokenStream> {
    let name = &input.ident;
    if !input.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "`Newtype` doesn't support generic types",
        ));
    }
    let field = match &input.data {
        Data::Struct(data) if data.fields.len() == 1 => data.fields.iter().next(),
        _ => None,
    };
    let Some(field) = field else {
        return Err(syn::Error::new_spanned(
            name,
            "`Newtype` requires a struct with one field, such as `struct Email(String);`",
        ));
    };
    let inner = &field.ty;
    let (member, construct) = match &field.ident {
        Some(ident) => (
            quote!(#ident),
            quote!(|__laravel_value| Self { #ident: __laravel_value }),
        ),
        None => (quote!(0), quote!(Self)),
    };

    // The bounds that depend on the application's types are higher-ranked, so an impl whose bound...
    // doesn't hold is left out instead of failing to compile on a trivially false bound: a newtype...
    // over a number has no `like`, one over text has no `with_sum`, one without `Add` has no `+=`,...
    // and one without `Display` isn't a key...
    Ok(quote! {
        ::laravel::__database! {
        impl ::laravel::db::Nullable for #name {
            fn null() -> ::laravel::db::Value<'static> {
                <#inner as ::laravel::db::Nullable>::null()
            }
        }
        impl ::core::convert::From<#name> for ::laravel::db::Value<'_> {
            fn from(__laravel_value: #name) -> Self {
                <Self as ::core::convert::From<#inner>>::from(__laravel_value.#member)
            }
        }
        impl<'__laravel> ::core::convert::From<&'__laravel #name> for ::laravel::db::Value<'__laravel> {
            fn from(__laravel_value: &'__laravel #name) -> Self {
                <Self as ::core::convert::From<&'__laravel #inner>>::from(&__laravel_value.#member)
            }
        }
        impl<'__laravel> ::core::convert::From<&&'__laravel #name> for ::laravel::db::Value<'__laravel> {
            fn from(__laravel_value: &&'__laravel #name) -> Self {
                <Self as ::core::convert::From<&'__laravel #name>>::from(*__laravel_value)
            }
        }
        impl ::laravel::db::Decode for #name {
            fn decode(__laravel_row: &::laravel::db::Row, __laravel_index: usize) -> ::laravel::Result<Self> {
                <#inner as ::laravel::db::Decode>::decode(__laravel_row, __laravel_index).map(#construct)
            }
        }
        impl ::laravel::model::__Text for #name where for<'__laravel> #inner: ::laravel::model::__Text {}
        impl ::laravel::model::Numeric for #name where for<'__laravel> #inner: ::laravel::model::Numeric {
            type Sum = <#inner as ::laravel::model::Numeric>::Sum;
        }
        impl ::laravel::model::Ordered for #name
        where
            for<'__laravel> #inner: ::laravel::model::Ordered,
            for<'__laravel> #name: ::laravel::db::__Serialize
                + ::laravel::db::__DeserializeOwned
                + ::core::marker::Send,
        {
            type Value = #name;
        }
        impl ::laravel::model::UpdateValue<#name> for ::laravel::model::Increment<#name>
        where
            for<'__laravel> #name: ::core::ops::Add<Output = #name>
                + ::core::clone::Clone
                + ::core::marker::Send
                + ::core::marker::Sync
                + 'static,
        {
            fn __update<__M: ::laravel::model::Model, __U: ::laravel::model::Updates<__M>>(
                self,
                column: ::laravel::model::Column<__M, #name>,
                update: __U,
            ) -> __U {
                update.__increment(column, self.0)
            }
        }
        impl ::laravel::model::UpdateValue<#name> for ::laravel::model::Decrement<#name>
        where
            for<'__laravel> #name: ::core::ops::Sub<Output = #name>
                + ::core::clone::Clone
                + ::core::marker::Send
                + ::core::marker::Sync
                + 'static,
        {
            fn __update<__M: ::laravel::model::Model, __U: ::laravel::model::Updates<__M>>(
                self,
                column: ::laravel::model::Column<__M, #name>,
                update: __U,
            ) -> __U {
                update.__decrement(column, self.0)
            }
        }
        impl ::laravel::model::ModelKey for #name
        where
            for<'__laravel> #inner: ::laravel::model::ModelKey,
            for<'__laravel> #name: ::core::clone::Clone
                + ::core::cmp::Eq
                + ::core::hash::Hash
                + ::core::fmt::Debug
                + ::core::fmt::Display
                + ::laravel::db::__Serialize
                + ::laravel::db::__DeserializeOwned
                + ::core::marker::Send
                + ::core::marker::Sync
                + 'static,
        {
            const AGGREGATES: bool = <#inner as ::laravel::model::ModelKey>::AGGREGATES;

            fn source() -> ::laravel::model::KeySource<Self> {
                match <#inner as ::laravel::model::ModelKey>::source() {
                    ::laravel::model::KeySource::Database => ::laravel::model::KeySource::Database,
                    ::laravel::model::KeySource::Generated(__laravel_key) => {
                        ::laravel::model::KeySource::Generated((#construct)(__laravel_key))
                    }
                    ::laravel::model::KeySource::Input => ::laravel::model::KeySource::Input,
                }
            }
        }
        }
        impl ::laravel::validation::__private::Project for #name
        where
            for<'__laravel> #inner: ::laravel::validation::__private::Project,
        {
            const HAS_TRANSFORM: bool = <#inner as ::laravel::validation::__private::Project>::HAS_TRANSFORM;

            fn project<'__laravel_a>(
                &'__laravel_a self,
                raw: ::core::option::Option<&'__laravel_a ::laravel::validation::InputValue>,
                ctx: &::laravel::validation::__private::ProjectContext,
            ) -> ::laravel::validation::__private::Decoded<'__laravel_a> {
                ::laravel::validation::__private::Project::project(&self.#member, raw, ctx)
            }

            fn transform(&mut self) {
                ::laravel::validation::__private::Project::transform(&mut self.#member);
            }
        }
        impl ::laravel::validation::__private::TransformText for #name
        where
            for<'__laravel> #inner: ::laravel::validation::__private::TransformText,
        {
            fn transform_text(&mut self, transform: ::laravel::validation::__private::TextTransform) {
                ::laravel::validation::__private::TransformText::transform_text(&mut self.#member, transform);
            }
        }
        impl ::laravel::url::RouteParam for #name where for<'__laravel> #inner: ::laravel::url::RouteParam {
            fn to_route_param(&self) -> ::std::string::String {
                ::laravel::url::RouteParam::to_route_param(&self.#member)
            }
        }
    })
}

/// The impls `query!` needs to bind the type by value or through references, encoding it with the
/// `Value` constructor `encode`, and to bind `None` as the SQL NULL of the `Value` variant `null`.
fn binding(name: &Ident, mut generics: Generics, encode: Ident, null: Ident) -> TokenStream {
    let types = {
        let (_, types, _) = generics.split_for_impl();
        quote! { #types }
    };
    generics.make_where_clause().predicates.push(parse_quote! {
        #name #types: ::laravel::db::__Serialize
    });
    let (implementation, _, constraints) = generics.split_for_impl();

    quote! {
        impl #implementation ::laravel::db::JsonElement for #name #types #constraints {}
        impl #implementation ::laravel::db::Nullable for #name #types #constraints {
            fn null() -> ::laravel::db::Value<'static> {
                ::laravel::db::Value::#null(None)
            }
        }
        impl #implementation ::core::convert::From<#name #types>
            for ::laravel::db::Value<'_> #constraints
        {
            fn from(__laravel_value: #name #types) -> Self { Self::#encode(__laravel_value) }
        }
        impl #implementation ::core::convert::From<&#name #types>
            for ::laravel::db::Value<'_> #constraints
        {
            fn from(__laravel_value: &#name #types) -> Self { Self::#encode(__laravel_value) }
        }
        impl #implementation ::core::convert::From<&&#name #types>
            for ::laravel::db::Value<'_> #constraints
        {
            fn from(__laravel_value: &&#name #types) -> Self { Self::#encode(*__laravel_value) }
        }
    }
}
