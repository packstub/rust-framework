use laravel_inflector::plural;
use proc_macro2::TokenStream;
use quote::{ToTokens, format_ident, quote, quote_spanned};
use syn::ext::IdentExt;
use syn::parse::{Parse, ParseStream, Parser};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{Attribute, Field, Fields, Ident, ItemStruct, LitStr, Meta, Path, Token};

use crate::relation::{Marker, Relation, Rename, Serde};
use crate::syntax;

/// `#[model(table = "..", connection = "..", route_key = "..", morph = "..", hooks)]`.
#[derive(Default)]
pub(crate) struct Options {
    table: Option<LitStr>,
    connection: Option<LitStr>,
    route_key: Option<LitStr>,
    /// The name that a polymorphic relation's type column stores for the model.
    morph: Option<LitStr>,
    /// The application implements `Hooks` for the model.
    hooks: bool,
    /// The model is searchable, and the application implements `Searchable` for it.
    searchable: Option<crate::search::Searchable>,
}

impl Parse for Options {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut options = Self::default();
        for option in Punctuated::<Meta, Token![,]>::parse_terminated(input)? {
            let option = match option {
                Meta::NameValue(option) => option,
                option if option.path().is_ident("searchable") => {
                    if options.searchable.is_some() {
                        return Err(syn::Error::new_spanned(option, "`searchable` is given twice"));
                    }
                    options.searchable = Some(crate::search::Searchable::parse(&option)?);
                    continue;
                }
                Meta::Path(path) if path.is_ident("hooks") => {
                    if options.hooks {
                        return Err(syn::Error::new_spanned(path, "`hooks` is given twice"));
                    }
                    options.hooks = true;
                    continue;
                }
                option => {
                    return Err(syn::Error::new_spanned(
                        option,
                        "expected an option such as `table = \"people\"`: `table`, `connection`, `route_key`, `morph`, `hooks` or `searchable`",
                    ));
                }
            };
            let key = option.path.get_ident().map(ToString::to_string).unwrap_or_default();
            let slot = match key.as_str() {
                "table" => &mut options.table,
                "connection" => &mut options.connection,
                "route_key" => &mut options.route_key,
                "morph" => &mut options.morph,
                _ => {
                    return Err(syn::Error::new_spanned(
                        &option.path,
                        "`#[model]` takes `table`, `connection`, `route_key`, `morph`, `hooks` and `searchable`",
                    ));
                }
            };
            if slot.is_some() {
                return Err(syn::Error::new_spanned(&option.path, format!("`{key}` is given twice")));
            }
            *slot = Some(syntax::string(&option.value, &key)?);
        }

        Ok(options)
    }
}

/// The methods `#[model]` adds to the struct, the methods of its builders besides the setters, and
/// the `factory` that `#[factory]` adds.
/// A field can't share their names.
const GENERATED: &[&str] = &[
    "query",
    "all",
    "find",
    "find_or_fail",
    "find_many",
    "first_where",
    "create",
    "destroy",
    "first_or_create",
    "update_or_create",
    "insert",
    "upsert",
    "update",
    "increment",
    "decrement",
    "delete",
    "fresh",
    "refresh",
    "is",
    "is_not",
    "load",
    "load_where",
    "load_missing",
    "load_count",
    "load_exists",
    "load_sum",
    "load_max",
    "load_min",
    "load_avg",
    "without_relations",
    "replicate",
    "delete_quietly",
    "fill",
    "quietly",
    "factory",
];

/// A field that's a column of the model's table.
pub(crate) struct Column {
    pub(crate) ident: Ident,
    pub(crate) ty: TokenStream,
    pub(crate) name: LitStr,
    /// Whether the field's type is an `Option`.
    pub(crate) optional: bool,
    pub(crate) is_key: bool,
    /// Whether the field is marked `#[default]`, so the database has a value for it.
    pub(crate) default: bool,
    /// Whether the field's type is an `Encrypted`, or an `Option` of one.
    pub(crate) encrypted: bool,
}

pub(crate) fn expand(options: Options, mut item: ItemStruct) -> syn::Result<TokenStream> {
    crate::without_generics(&item.generics, "`#[model]` requires a struct")?;
    let Fields::Named(fields) = &mut item.fields else {
        return Err(syn::Error::new_spanned(
            &item.ident,
            "`#[model]` requires a struct with named fields",
        ));
    };
    let serde = derives_serde(&item.attrs)?;
    let mut columns = Vec::new();
    let mut embeds = Vec::new();
    let mut relations = Vec::new();
    // The model's columns in field order, as each column field's or `#[embed]` field's index...
    let mut order = Vec::new();
    let mut marks = Vec::new();
    for field in &mut fields.named {
        check_name(field)?;
        let mark = crate::search::Mark::take(field)?;
        if let Some(mark) = &mark {
            if options.searchable.is_none() {
                return Err(syn::Error::new(
                    mark.span(),
                    "`#[search(..)]` marks a field of a searchable model: add `searchable` to `#[model(..)]`",
                ));
            }
            if field.ident.as_ref().is_some_and(|ident| ident == "search") {
                return Err(syn::Error::new_spanned(
                    &field.ident,
                    "`search` is the name of the method that `#[model(searchable)]` generates; rename the field and \
                     keep its column with `#[column(\"search\")]`",
                ));
            }
        }
        let not_a_column = |mark: Option<crate::search::Mark>| match mark {
            Some(mark) => Err(syn::Error::new(
                mark.span(),
                "`#[search(..)]` marks a column, not an embed or a relation",
            )),
            None => Ok(()),
        };
        if let Some(embed) = Embed::of(field, embeds.len())? {
            not_a_column(mark)?;
            order.push(Part::Embed(embeds.len()));
            embeds.push(embed);
            continue;
        }
        if let Some(relation) = Relation::of(field, &item.ident, serde)? {
            not_a_column(mark)?;
            relations.push(relation);
            continue;
        }

        if let Some(mark) = mark {
            marks.push((columns.len(), mark));
        }
        order.push(Part::Column(columns.len()));
        columns.push(Column::of(field)?);
    }
    fields.named.push(Field::parse_named.parse2(quote! {
        #[doc(hidden)]
        #[serde(skip)]
        pub __connection: ::laravel::model::__Connection
    })?);
    let key = key(&columns, &item.ident)?;

    let name = &item.ident;
    let vis = &item.vis;
    let name_text = name.to_string();
    let snake = snake_case(&name_text);
    let table = options
        .table
        .unwrap_or_else(|| LitStr::new(&plural(&snake), name.span()));
    let morph = options.morph.unwrap_or_else(|| LitStr::new(&snake, name.span()));
    let connection = match &options.connection {
        Some(connection) => quote!(::core::option::Option::Some(#connection)),
        None => quote!(::core::option::Option::None),
    };
    let route_key = match &options.route_key {
        Some(route_key) => columns
            .iter()
            .find(|column| column.ident.unraw() == route_key.value())
            .ok_or_else(|| syn::Error::new_spanned(route_key, format!("no field is named `{}`", route_key.value())))?,
        None => key,
    };
    let parameter = LitStr::new(&snake, name.span());
    let hooks = (!options.hooks).then(|| quote!(impl ::laravel::model::Hooks for #name {}));
    let search = match &options.searchable {
        None => None,
        Some(_) if !cfg!(feature = "search") => Some(crate::search::disabled(name.span())),
        Some(searchable) => {
            let marked: Vec<_> = marks
                .into_iter()
                .map(|(index, mark)| {
                    let column = &columns[index];
                    crate::search::Marked {
                        ident: &column.ident,
                        ty: &column.ty,
                        name: &column.name,
                        mark,
                    }
                })
                .collect();
            // A mark's error leaves the model declared, so the code that uses it reports nothing more...
            Some(
                crate::search::expand(name, vis, &table, searchable, &marked, key)
                    .unwrap_or_else(syn::Error::into_compile_error),
            )
        }
    };

    let key_ident = &key.ident;
    let key_ty = &key.ty;
    let route_key_ident = &route_key.ident;
    let route_key_name = &route_key.name;
    let route_key_ty = &route_key.ty;
    let fields_meta: Vec<TokenStream> = columns
        .iter()
        .map(|column| {
            let Column { ident, ty, name, .. } = column;
            let required = column.required(key);
            let relations = setters(column, &columns, &relations);
            let field = ident.unraw().to_string();
            quote_spanned!(ty.span()=> ::laravel::model::Field::<Self> {
                name: #name,
                field: #field,
                value: |__laravel_model| ::laravel::model::__value::<#ty>(&__laravel_model.#ident),
                required: #required,
                relations: &[#(#relations),*],
            })
        })
        .collect();
    let fields_meta = if embeds.is_empty() {
        quote!(&[#(#fields_meta),*])
    } else {
        let parts = order.iter().map(|part| match *part {
            Part::Column(index) => {
                let field = &fields_meta[index];
                quote!(&[#field])
            }
            Part::Embed(index) => {
                let Embed { ident, ty, .. } = &embeds[index];
                let names = embeds[index].names();
                let embedded = embeds[index].embedded();
                let field = ident.unraw().to_string();
                quote_spanned!(ty.span()=> &<#ty>::__fields::<Self, #embedded>(Self::#names, #field, &[]))
            }
        });
        let own = columns.len();
        let counts = embeds
            .iter()
            .map(|Embed { ty, .. }| quote!(<#ty as ::laravel::model::Embed>::__NAMES.len()));
        quote!(&::laravel::model::__concat_fields::<Self, { #own #(+ #counts)* }>(&[#(#parts),*]))
    };
    let created_at = stamp(&columns, "created_at");
    let updated_at = stamp(&columns, "updated_at");
    let encrypted = columns
        .iter()
        .filter(|column| column.encrypted)
        .map(|column| &column.ident);
    let decoded = columns
        .iter()
        .map(|Column { ident, ty, name, .. }| quote_spanned!(ty.span()=> #ident: __laravel_row.try_get::<#ty>(#name)?))
        .chain(embeds.iter().map(|embed| {
            let Embed { ident, ty, .. } = embed;
            let names = embed.names();
            quote_spanned!(ty.span()=> #ident: <#ty as ::laravel::model::Embed>::__decode(__laravel_row, Self::#names)?)
        }))
        .chain(relations.iter().map(|relation| relation.unloaded(name)))
        .chain([quote!(__connection: ::core::default::Default::default())]);
    let mut definitions = Vec::new();
    let mut methods = Vec::new();
    let mut lookups = Vec::new();
    let mut inverse_lookups = Vec::new();
    let mut markers: Vec<Marker> = Vec::new();
    let mut create_setters = Vec::new();
    let mut update_setters = Vec::new();
    for relation in &relations {
        let (definition, method, lookup) = relation.expand(name, &columns, key, &relations)?;
        definitions.push(definition);
        methods.push(method);
        methods.push(relation.serde(name));
        lookups.push(lookup);
        inverse_lookups.extend(relation.inverse_lookup(name, &columns)?);
        for marker in relation.markers(name) {
            if !markers.iter().any(|known| known.repeats(&marker)) {
                markers.push(marker);
            }
        }
        let (create, update) = relation.setters(name, &columns)?;
        create_setters.push(create);
        update_setters.extend(update);
    }
    for Column {
        ident,
        ty,
        name: column,
        ..
    } in &columns
    {
        let doc = format!("Set `{}`.", column.value());
        create_setters.push(quote_spanned! {ty.span()=>
            #[doc = #doc]
            #vis fn #ident(self, value: impl ::laravel::model::FillValue<#ty>) -> Self {
                Self(self.0.set(#name::#ident, value))
            }
        });
        update_setters.push(quote_spanned! {ty.span()=>
            #[doc = #doc]
            #vis fn #ident(self, value: impl ::laravel::model::UpdateValue<#ty>) -> Self {
                Self(::laravel::model::UpdateValue::__update(value, #name::#ident, self.0))
            }
        });
    }
    for Embed { ident, ty, .. } in &embeds {
        let doc = format!("Set each column of `{}`.", ident.unraw());
        create_setters.push(quote_spanned! {ty.span()=>
            #[doc = #doc]
            #vis fn #ident(self, value: impl ::laravel::model::FillValue<#ty>) -> Self {
                Self(self.0.set(#name::#ident, value))
            }
        });
        update_setters.push(quote_spanned! {ty.span()=>
            #[doc = #doc]
            #vis fn #ident(self, value: impl ::laravel::model::FillValue<#ty>) -> Self {
                Self(::laravel::model::Updates::__set(self.0, #name::#ident, value))
            }
        });
    }
    let required = required(&columns, &embeds, &relations, key);
    // A `creating` hook may set the columns that a create leaves out, so `create!` checks none...
    let create_required = if options.hooks {
        quote!(::core::option::Option::None)
    } else {
        quote!(::core::option::Option::Some(Self::__ROW_REQUIRED))
    };
    let builders = builders(name, vis, &create_setters, &update_setters);
    let create_builder = format_ident!("{name}Create");
    let row = format_ident!("{name}Row");
    let update_builder = format_ident!("{name}Update");
    let mass_update_builder = format_ident!("{name}MassUpdate");
    let lookup = (!relations.is_empty()).then(|| {
        quote! {
            fn __relation(
                __laravel_method: ::core::any::TypeId,
            ) -> ::core::option::Option<&'static dyn ::core::any::Any> {
                #(#lookups)*
                ::core::option::Option::None
            }
        }
    });
    let inverse = (!inverse_lookups.is_empty()).then(|| {
        quote! {
            fn __inverse(
                __laravel_parent: ::core::any::TypeId,
                __laravel_column: &str,
            ) -> ::core::option::Option<&'static dyn ::core::any::Any> {
                #(#inverse_lookups)*
                ::core::option::Option::None
            }
        }
    });
    let markers = markers.into_iter().map(|marker| marker.tokens);

    let relation_idents: Vec<&Ident> = relations.iter().map(Relation::ident).collect();
    let column_idents: Vec<&Ident> = columns
        .iter()
        .map(|column| &column.ident)
        .chain(embeds.iter().map(|embed| &embed.ident))
        .collect();
    let (replicated, replicated_names): (Vec<&Ident>, Vec<TokenStream>) = columns
        .iter()
        .filter(|column| column.ident != key.ident && !column.is_timestamp())
        .map(|column| {
            let name = &column.name;
            (&column.ident, quote!(#name))
        })
        .chain(embeds.iter().map(|embed| {
            let names = embed.names();
            (&embed.ident, quote!(Self::#names[0]))
        }))
        .unzip();
    let unloaded: Vec<TokenStream> = relations.iter().map(|relation| relation.unloaded(name)).collect();
    let result = quote!(::laravel::Result);
    let future = quote!(impl ::core::future::Future);
    let send = quote!(::core::marker::Send);
    let loading =
        quote!(::core::pin::Pin<::std::boxed::Box<dyn ::core::future::Future<Output = #result<()>> + #send + '_>>);
    let aggregates = [
        (
            "load_sum",
            "Add up `column` over this model's related rows, as `with_sum` does.",
            "Numeric",
        ),
        (
            "load_max",
            "Find the largest value of `column` among this model's related rows, as `with_max` does.",
            "Ordered",
        ),
        (
            "load_min",
            "Find the smallest value of `column` among this model's related rows, as `with_min` does.",
            "Ordered",
        ),
        (
            "load_avg",
            "Average `column` over this model's related rows, as `with_avg` does.",
            "Numeric",
        ),
    ]
    .map(|(method, doc, bound)| {
        let (method, bound) = (format_ident!("{method}"), format_ident!("{bound}"));
        quote! {
            #[doc = #doc]
            #[track_caller]
            #vis fn #method<__LaravelRelation, __LaravelTable, __LaravelValue>(
                &mut self,
                relation: __LaravelRelation,
                column: ::laravel::model::Column<__LaravelTable, __LaravelValue>,
            ) -> #loading
            where
                __LaravelRelation: ::laravel::model::IntoAggregate<Self>,
                __LaravelTable: ::laravel::model::QueryTable<__LaravelRelation::Related>,
                __LaravelValue: ::laravel::model::#bound,
            {
                ::laravel::model::ModelList::#method(::core::slice::from_mut(self), relation, column)
            }
        }
    });

    let mut route_scopes = Vec::new();
    for relation in &relations {
        methods.push(relation.hop());
        if let Some((method, registration)) = relation.route_scope(name, &columns)? {
            methods.push(method);
            route_scopes.push(registration);
        }
    }
    let clone_key = quote!(::core::clone::Clone::clone(&self.#key_ident));
    let into_keys = [
        (quote!(#name), &clone_key),
        (quote!(&#name), &clone_key),
        (quote!(#key_ty), &quote!(self)),
        (quote!(&#key_ty), &quote!(::core::clone::Clone::clone(self))),
    ]
    .map(|(ty, key)| {
        quote! {
            impl<__LaravelValues> ::laravel::model::IntoKeys<#name, __LaravelValues> for #ty {
                fn __push_keys(self, __laravel_keys: &mut ::laravel::model::JoinRows<#name>) {
                    __laravel_keys.push(#key);
                }
            }
        }
    });
    let route_field = quote!(::laravel::model::__route_field);
    let field_names: Vec<String> = columns.iter().map(|column| column.ident.unraw().to_string()).collect();
    let field_conditions = columns
        .iter()
        .zip(&field_names)
        .map(|(Column { ident, ty, .. }, field)| {
            quote_spanned! {ty.span()=>
                ::core::option::Option::Some(#field) => (&#route_field::Field(Self::#ident)).condition(#field, __laravel_param),
            }
        });
    let route_key_field = route_key_ident.unraw().to_string();
    let field_params = columns
        .iter()
        .zip(&field_names)
        .map(|(Column { ident, ty, .. }, field)| {
            quote_spanned! {ty.span()=>
                #field => (&#route_field::Field(Self::#ident)).param(#field, self),
            }
        });
    let constants = columns
        .iter()
        .map(|column| column.constant(vis, &table, format!("The `{}` column.", column.name.value())));

    let embedded = embeds.iter().map(|embed| {
        let Embed { ident, ty, .. } = embed;
        let names = embed.names();
        let embedded = embed.embedded();
        let prefix = &embed.prefix;
        let doc = format!("The columns of `{}`.", ident.unraw());
        let constant = quote_spanned! {ty.span()=>
            #[doc(hidden)]
            const #names: &'static [&'static str] = ::laravel::__column_names!(#prefix, #ty);
            #[doc = #doc]
            #[expect(non_upper_case_globals, reason = "a column's constant is named after its field")]
            #vis const #ident: <#ty as ::laravel::model::Embed>::Of<Self> =
                <#ty>::__columns::<Self, #embedded>(#table, Self::#names);
        };
        let access = quote_spanned! {ty.span()=>
            impl ::laravel::model::__Embed<#name> for #embedded {
                type Value = #ty;

                fn get(__laravel_model: &#name) -> &#ty {
                    &__laravel_model.#ident
                }

                fn get_mut(__laravel_model: &mut #name) -> &mut #ty {
                    &mut __laravel_model.#ident
                }
            }
        };
        (constant, access)
    });
    let (embedded_constants, embedded_access): (Vec<_>, Vec<_>) = embedded.unzip();

    let derives = derives();

    Ok(quote! {
        #derives
        #item

        #(#definitions)*

        #builders

        impl ::laravel::model::FillTarget for #name {
            type Values = ::laravel::model::Assignments<Self>;
        }

        impl ::laravel::model::__Related for #name {}

        impl ::laravel::model::Model for #name {
            type Key = #key_ty;
            type Create = #create_builder;
            type MassUpdate = #mass_update_builder;

            const META: ::laravel::model::Meta<Self> = ::laravel::model::Meta {
                name: #name_text,
                table: #table,
                morph: #morph,
                connection: #connection,
                key: Self::#key_ident,
                route_key: #route_key_name,
                columns: #fields_meta,
                created_at: #created_at,
                updated_at: #updated_at,
                keep_ciphertexts: |__laravel_model, __laravel_before| {
                    #(::laravel::crypt::__KeepCiphertext::__keep(
                        &mut __laravel_model.#encrypted,
                        &__laravel_before.#encrypted,
                    );)*
                },
            };

            #lookup

            #inverse

            fn __connection(&self) -> &::laravel::model::__Connection {
                &self.__connection
            }

            fn __connection_mut(&mut self) -> &mut ::laravel::model::__Connection {
                &mut self.__connection
            }

            fn __refresh(&mut self) -> #future<Output = #result<()>> + #send {
                Self::refresh(self)
            }

            fn __without_relations(&self) -> Self {
                Self::without_relations(self)
            }

            fn __replicate(
                &self,
                __laravel_values: &mut ::laravel::model::Assignments<Self>,
                __laravel_except: &[&str],
            ) {
                #(
                    if !__laravel_except.contains(&#replicated_names) {
                        __laravel_values.__set(Self::#replicated, ::core::clone::Clone::clone(&self.#replicated));
                    }
                )*
            }
        }

        #hooks

        #search

        #(#markers)*

        #(#into_keys)*

        impl ::laravel::db::FromRow for #name {
            fn from_row(__laravel_row: &::laravel::db::Row) -> #result<Self> {
                ::core::result::Result::Ok(Self { #(#decoded),* })
            }

            fn __read_from(&mut self, __laravel_connection: &::std::sync::Arc<str>) {
                self.__connection = ::laravel::model::__Connection::__read_from(__laravel_connection);
            }
        }

        #(#embedded_access)*

        impl #name {
            #(#constants)*
            #(#embedded_constants)*

            #[doc(hidden)]
            #vis const __REQUIRED: ::core::option::Option<&'static [(&'static str, &'static [&'static str])]> = #create_required;
            #[doc(hidden)]
            #vis const __ROW_REQUIRED: &'static [(&'static str, &'static [&'static str])] = #required;

            #(#methods)*

            /// Start a query on the model's table.
            #vis fn query() -> ::laravel::db::Builder<Self> {
                ::laravel::model::__query()
            }

            /// Load every row of the table.
            #[track_caller]
            #vis fn all() -> #future<Output = #result<::std::vec::Vec<Self>>> + #send {
                Self::query().get()
            }

            /// Find the row whose key is `key`, or return `None` when there's no such row.
            #[track_caller]
            #vis fn find(
                key: impl ::laravel::model::ComparableTo<#key_ty>,
            ) -> #future<Output = #result<::core::option::Option<Self>>> + #send {
                Self::query().find(key)
            }

            /// Find the row whose key is `key`, or fail with a `ModelNotFound` error.
            ///
            /// A `ModelNotFound` error renders as a `404` response.
            #[track_caller]
            #vis fn find_or_fail(
                key: impl ::laravel::model::ComparableTo<#key_ty>,
            ) -> #future<Output = #result<Self>> + #send {
                Self::query().find_or_fail(key)
            }

            /// Find the rows whose keys are in `keys`.
            #[track_caller]
            #vis fn find_many(
                keys: impl ::core::iter::IntoIterator<Item: ::core::borrow::Borrow<#key_ty> + ::laravel::db::IntoExpr>,
            ) -> #future<Output = #result<::std::vec::Vec<Self>>> + #send {
                Self::query().find_many(keys)
            }

            /// Find the first row that meets `condition`, or return `None` when no row does.
            #[track_caller]
            #vis fn first_where(
                condition: impl ::laravel::db::IntoCondition,
            ) -> #future<Output = #result<::core::option::Option<Self>>> + #send {
                Self::query().filter(condition).first()
            }

            /// Start creating a row.
            ///
            /// Set the row's columns on the returned builder, then await the builder to insert the row and
            /// return the model as the database stored it.
            #[track_caller]
            #vis fn create() -> #create_builder {
                #create_builder(::laravel::model::CreateBuilder::new())
            }

            #[doc(hidden)]
            #vis fn __row(create: #create_builder) -> #row {
                #row(create.0)
            }

            /// Find the models whose keys are in `keys`, then delete each one as `delete` does.
            ///
            /// Each deletion runs the model's `deleting` hook and dispatches its `Deleted` event. Returns
            /// how many rows were deleted.
            #[track_caller]
            #vis fn destroy(
                keys: impl ::core::iter::IntoIterator<Item: ::core::borrow::Borrow<#key_ty> + ::laravel::db::IntoExpr>,
            ) -> #future<Output = #result<u64>> + #send {
                ::laravel::model::__destroy::<Self>(keys)
            }

            /// Find the first row that meets `condition`, or create a new row when no row does.
            ///
            /// The new row takes its columns from the `column = value` comparisons that `condition` joins
            /// with `&`, and `values` replaces those columns. `eq(None)` and `is_null()` give the column
            /// NULL.
            ///
            /// If another request inserts the row after the lookup, the insert violates a unique index, and
            /// this method returns the other request's row. Without a unique index, both requests insert a
            /// row. Inside a transaction, the insert runs in a savepoint, so the violation doesn't end the
            /// transaction. `found_or_created()` reports whether this call inserted the row.
            #[track_caller]
            #vis fn first_or_create(
                condition: impl ::core::convert::Into<::laravel::db::Condition>,
                values: impl ::laravel::model::IntoCreate<Self>,
            ) -> ::laravel::model::FindOrCreate<Self> {
                ::laravel::model::__first_or_create(condition, values)
            }

            /// Update the first row that meets `condition` with the columns of `values`, or create a new
            /// row when no row does.
            ///
            /// The new row takes its columns from the `column = value` comparisons that `condition` joins
            /// with `&`, and `values` replaces those columns. If the insert violates a unique index, this
            /// method updates the first row that meets `condition` instead. When the create also creates
            /// related models, it returns the database error rather than update the row.
            /// `found_or_created()` reports whether this call inserted the row.
            #[track_caller]
            #vis fn update_or_create(
                condition: impl ::core::convert::Into<::laravel::db::Condition>,
                values: impl ::laravel::model::IntoCreate<Self>,
            ) -> ::laravel::model::FindOrCreate<Self> {
                ::laravel::model::__update_or_create(condition, values)
            }

            /// Insert `rows` and return how many rows were inserted.
            ///
            /// The rows are written with one statement per run of consecutive rows that set the same
            /// columns, all in one transaction. Each row is a `row!` or a `Fill` struct, and gets both
            /// timestamps. The insert runs no hooks,
            /// dispatches no events, and doesn't read the rows back. Inserting no rows runs no query.
            #[track_caller]
            #vis fn insert<V: ::laravel::model::IntoRow<Self>>(
                rows: impl ::core::iter::IntoIterator<Item = V>,
            ) -> #future<Output = #result<u64>> + #send {
                ::laravel::model::__insert(rows)
            }

            /// Insert `rows` as `insert` does, with one statement per run of consecutive rows that set the
            /// same columns, all in one transaction, and update the rows that conflict on the `unique_by`
            /// columns instead.
            ///
            /// A conflicting row gets the `updates` columns and a new `updated_at`. Returns the number of
            /// affected rows. MySQL counts an updated row twice.
            #[track_caller]
            #vis fn upsert<V: ::laravel::model::IntoRow<Self>>(
                rows: impl ::core::iter::IntoIterator<Item = V>,
                unique_by: impl ::laravel::model::Columns<Self>,
                updates: impl ::laravel::model::Columns<Self>,
            ) -> #future<Output = #result<u64>> + #send {
                ::laravel::model::__upsert(rows, unique_by, updates)
            }

            /// Start updating the model.
            ///
            /// Set the columns on the returned builder, then await the builder to write the columns that
            /// changed. If the `updating` hook or the write fails, the model keeps its previous values.
            /// After the write succeeds, it holds the new values even if an `Updated` listener fails.
            #[track_caller]
            #vis fn update(&mut self) -> #update_builder<'_> {
                #update_builder(::laravel::model::UpdateBuilder::new(self))
            }

            /// Start an update that adds `amount` to `column`, as `column = column + amount`, in both the
            /// database and this model.
            #[track_caller]
            #vis fn increment<T>(&mut self, column: ::laravel::model::Column<Self, T>, amount: T) -> #update_builder<'_>
            where
                T: ::core::ops::Add<Output = T> + ::laravel::db::IntoExpr + ::core::clone::Clone + #send
                    + ::core::marker::Sync + 'static,
            {
                self.update().increment(column, amount)
            }

            /// Start an update that subtracts `amount` from `column`, as `column = column - amount`, in
            /// both the database and this model.
            #[track_caller]
            #vis fn decrement<T>(&mut self, column: ::laravel::model::Column<Self, T>, amount: T) -> #update_builder<'_>
            where
                T: ::core::ops::Sub<Output = T> + ::laravel::db::IntoExpr + ::core::clone::Clone + #send
                    + ::core::marker::Sync + 'static,
            {
                self.update().decrement(column, amount)
            }

            /// Delete the model's row.
            #[track_caller]
            #vis fn delete(self) -> #future<Output = #result<()>> + #send {
                ::laravel::model::__delete(self)
            }

            /// Delete the model's row without dispatching `Deleted`.
            #[track_caller]
            #vis fn delete_quietly(self) -> #future<Output = #result<()>> + #send {
                ::laravel::model::without_events(::laravel::model::__delete(self))
            }

            /// Load the model's row as the database has it now, or return `None` when the row is gone.
            #[track_caller]
            #vis fn fresh(&self) -> #future<Output = #result<::core::option::Option<Self>>> + #send + use<> {
                ::laravel::model::__fresh(self)
            }

            /// Reload the model and its loaded relations from the database.
            ///
            /// If the row is gone, this fails with `ModelNotFound` and leaves the model as it was.
            #[track_caller]
            #vis fn refresh(&mut self) -> #future<Output = #result<()>> + #send + '_ {
                let __laravel_fresh = ::laravel::model::__refresh(self, &|__laravel_query| {
                    #(
                        let __laravel_query = if self.#relation_idents.is_loaded() {
                            __laravel_query.with(Self::#relation_idents)
                        } else {
                            __laravel_query
                        };
                    )*
                    __laravel_query
                });
                async move {
                    *self = __laravel_fresh.await?;
                    ::core::result::Result::Ok(())
                }
            }

            /// Update the model's row with `values`, as a query's `update_values` does, then reload the
            /// model as `refresh` does.
            ///
            /// The update runs no hooks and dispatches no events.
            #[track_caller]
            #vis fn update_values(
                &mut self,
                values: ::laravel::db::Values,
            ) -> #future<Output = #result<()>> + #send + '_ {
                let __laravel_write = ::laravel::model::__update_values(self, values);
                let __laravel_refresh = self.refresh();
                async move {
                    __laravel_write.await?;
                    __laravel_refresh.await
                }
            }

            /// Whether `other` is the same row, with the same key and read from the same connection.
            ///
            /// A model that a cache or a request deserialized counts as read from the default connection.
            /// `PartialEq`, when the model derives it, compares every column instead.
            #[must_use]
            #vis fn is(&self, other: &Self) -> bool {
                ::laravel::model::__is(self, other)
            }

            /// Whether `other` is a different row, the same as `!self.is(other)`.
            #[must_use]
            #vis fn is_not(&self, other: &Self) -> bool {
                !::laravel::model::__is(self, other)
            }

            /// Copy the model's columns, without any loaded or counted relationships.
            #[must_use]
            #vis fn without_relations(&self) -> Self {
                Self {
                    #(#column_idents: ::core::clone::Clone::clone(&self.#column_idents),)*
                    #(#unloaded,)*
                    __connection: ::core::clone::Clone::clone(&self.__connection),
                }
            }

            /// The model's columns for a new row, without its key and timestamps.
            ///
            /// Use it to copy a row, as in `create!(Post { title: "Copy", ..post.replicate() })`.
            #vis fn replicate(&self) -> ::laravel::model::Replica<'_, Self> {
                ::laravel::model::Replica::__new(self)
            }

            /// Load `relations` into this model. Pass one relation or a tuple of relations.
            #[track_caller]
            #vis fn load(
                &mut self,
                relations: impl ::laravel::model::IntoEager<Self>,
            ) -> #loading {
                ::laravel::model::__load(::core::slice::from_mut(self), relations)
            }

            /// Loads only related rows that meet `condition` into this model.
            ///
            /// # Errors
            ///
            /// Returns the same errors as `load`, including when no row matches a required relation.
            ///
            /// # Panics
            ///
            /// Panics when `relation` isn't a relation method that `#[model]` generated.
            #[track_caller]
            #vis fn load_where(
                &mut self,
                relation: impl ::laravel::model::Relation<Self>,
                condition: impl ::laravel::db::IntoCondition,
            ) -> #loading {
                ::laravel::model::ModelList::load_where(::core::slice::from_mut(self), relation, condition)
            }

            /// Load `relations` into this model when it doesn't hold them yet, as
            /// `ModelList::load_missing` does.
            #[track_caller]
            #vis fn load_missing(
                &mut self,
                relations: impl ::laravel::model::IntoEager<Self>,
            ) -> #loading {
                ::laravel::model::ModelList::load_missing(::core::slice::from_mut(self), relations)
            }

            /// Count the related rows of `relations` for this model, as `with_count` does.
            #[track_caller]
            #vis fn load_count(
                &mut self,
                relations: impl ::laravel::model::IntoCount<Self>,
            ) -> #loading {
                ::laravel::model::ModelList::load_count(::core::slice::from_mut(self), relations)
            }

            /// Check whether this model has related rows of `relations`, as `with_exists` does.
            #[track_caller]
            #vis fn load_exists(
                &mut self,
                relations: impl ::laravel::model::IntoCount<Self>,
            ) -> #loading {
                ::laravel::model::ModelList::load_exists(::core::slice::from_mut(self), relations)
            }

            #(#aggregates)*
        }

        impl ::laravel::url::RouteParam for #name {
            fn to_route_param(&self) -> ::std::string::String {
                ::laravel::url::RouteParam::to_route_param(&self.#route_key_ident)
            }

            fn __to_route_field(
                &self,
                __laravel_field: ::core::option::Option<&str>,
            ) -> ::core::result::Result<::std::string::String, ::std::string::String> {
                use #route_field::{Routable as _, Unroutable as _};

                let ::core::option::Option::Some(__laravel_field) = __laravel_field else {
                    return ::core::result::Result::Ok(::laravel::url::RouteParam::to_route_param(self));
                };
                match __laravel_field {
                    #(#field_params)*
                    _ => ::core::result::Result::Err(#route_field::unknown::<Self>(__laravel_field)),
                }
            }
        }

        impl ::laravel::routing::RouteModel for #name {
            const PARAMETER: &'static str = #parameter;
            type Key = #route_key_ty;

            fn find(__laravel_key: #route_key_ty) -> #future<Output = #result<::core::option::Option<Self>>> + #send {
                ::laravel::model::__find_by_route_key(__laravel_key)
            }

            fn __find_in_route<'a>(
                __laravel_param: &'a ::laravel::routing::__Parameter,
                __laravel_parents: &'a [::laravel::routing::__Parameter],
            ) -> #future<Output = #result<::core::option::Option<Self>>> + #send + 'a {
                use #route_field::{Routable as _, Unroutable as _};

                let __laravel_condition = match __laravel_param.field.as_deref() {
                    ::core::option::Option::None => {
                        (&#route_field::Field(Self::#route_key_ident)).condition(#route_key_field, __laravel_param)
                    }
                    #(#field_conditions)*
                    ::core::option::Option::Some(__laravel_field) => ::core::result::Result::Err(::laravel::abort_with(
                        500,
                        #route_field::unknown::<Self>(__laravel_field),
                    )),
                };

                ::laravel::model::__find_in_route::<Self>(__laravel_condition, __laravel_param, __laravel_parents)
            }
        }

        #(#route_scopes)*

        ::laravel::__inventory::submit! {
            ::laravel::model::__RouteBinding {
                parameter: #parameter,
                model: ::core::stringify!(#name),
                matches_extractor: ::laravel::model::__matches_extractor::<#name>,
            }
        }

        impl<S: #send + ::core::marker::Sync> ::laravel::axum::extract::FromRequestParts<S> for #name {
            type Rejection = ::laravel::Error;

            fn from_request_parts(
                __laravel_parts: &mut ::laravel::axum::http::request::Parts,
                _: &S,
            ) -> #future<Output = #result<Self>> + #send {
                ::laravel::model::__bind::<Self>(__laravel_parts)
            }
        }
    })
}

impl Column {
    /// Read and remove the field's `#[key]`, `#[column("..")]`, and `#[default]` attributes.
    pub(crate) fn of(field: &mut Field) -> syn::Result<Self> {
        reject_serialized_secret(field)?;
        let ident = field.ident.clone().expect("named fields have names");
        let mut is_key = false;
        let mut default = false;
        let mut name = None;
        let mut error = None;
        field.attrs.retain(|attr| {
            let result = if attr.path().is_ident("key") {
                attr.meta.require_path_only().map(|_| is_key = true)
            } else if attr.path().is_ident("column") {
                attr.parse_args::<LitStr>().map(|column| name = Some(column))
            } else if attr.path().is_ident("default") {
                attr.meta.require_path_only().map(|_| default = true)
            } else {
                return true;
            };
            if let Err(cause) = result {
                error.get_or_insert(cause);
            }
            false
        });
        if let Some(error) = error {
            return Err(error);
        }

        let field_name = ident.unraw().to_string();
        Ok(Self {
            name: name.unwrap_or_else(|| LitStr::new(&field_name, ident.span())),
            ty: field.ty.to_token_stream(),
            optional: syntax::option_inner(&field.ty).is_some(),
            encrypted: secret(&field.ty).is_some_and(|secret| secret == "Encrypted"),
            ident,
            is_key,
            default,
        })
    }

    pub(crate) fn constant(&self, vis: &syn::Visibility, table: &LitStr, doc: String) -> TokenStream {
        let Self { ident, ty, name, .. } = self;
        let lint = column_lint(ident);
        quote_spanned! {ty.span()=>
            #[doc = #doc]
            #lint
            #vis const #ident: ::laravel::model::Column<Self, #ty> = ::laravel::model::Column::__new(
                #table,
                #name,
                |__laravel_row| &__laravel_row.#ident,
                |__laravel_row| &mut __laravel_row.#ident,
            );
        }
    }

    pub(crate) fn is_timestamp(&self) -> bool {
        self.ident == "created_at" || self.ident == "updated_at"
    }

    fn required(&self, key: &Self) -> bool {
        !self.optional && !self.default && self.ident != key.ident && !self.is_timestamp()
    }
}

pub(crate) fn column_lint(ident: &Ident) -> Option<TokenStream> {
    ident
        .unraw()
        .to_string()
        .chars()
        .any(char::is_lowercase)
        .then(|| quote!(#[expect(non_upper_case_globals, reason = "a column's constant is named after its field")]))
}

/// For `create!`'s compile-time check, each required column with the fields that set it: its own,
/// and a `#[belongs_to]` relation's. `None` for a model with `hooks`, whose `creating` hook can set
/// columns, and the key unless it's a `String`, which the database or Rust doesn't generate.
fn required(columns: &[Column], embeds: &[Embed], relations: &[Relation], key: &Column) -> TokenStream {
    let required = columns
        .iter()
        .filter(|column| column.required(key) || (column.ident == key.ident && column.ty.to_string() == "String"))
        .map(|column| {
            let field = column.ident.unraw().to_string();
            let setters = setters(column, columns, relations);
            let name = &column.name;
            quote!((#name, &[#field, #(#setters),*]))
        })
        .chain(embeds.iter().map(|embed| {
            let field = embed.ident.unraw().to_string();
            quote!((#field, &[#field]))
        }));

    quote!(&[#(#required),*])
}

/// The names of the `#[belongs_to]` and `#[morph_to]` relations that set `column`.
fn setters(column: &Column, columns: &[Column], relations: &[Relation]) -> Vec<String> {
    relations
        .iter()
        .filter(|relation| {
            relation
                .sets_columns(columns)
                .iter()
                .any(|set| set.ident == column.ident)
        })
        .map(|relation| relation.ident().unraw().to_string())
        .collect()
}

/// The model's create and update builders and its row, such as `PostCreate`, `PostRow`,
/// `PostUpdate`, and `PostMassUpdate`.
fn builders(
    name: &Ident,
    vis: &syn::Visibility,
    create_setters: &[TokenStream],
    update_setters: &[TokenStream],
) -> TokenStream {
    let create = format_ident!("{name}Create");
    let update = format_ident!("{name}Update");
    let mass_update = format_ident!("{name}MassUpdate");
    let create_doc = format!(
        "A create of a `{name}`, which `{name}::create()` and `create!` return, with a setter per column. Await it \
         to insert the row and return the model."
    );
    let row = format_ident!("{name}Row");
    let row_doc = format!(
        "A row of a `{name}`, which `row!` returns, for `{name}::insert` and `{name}::upsert`, which run no hooks."
    );
    let update_doc = format!(
        "An update of a `{name}`, which `update` and `update!` return, with a setter per column. Await it to write \
         the columns that changed."
    );
    let mass_update_doc = format!(
        "An update of every row that a `{name}` query matches, which the query's `update` and `update!` return, \
         with a setter per column. Await it to write the rows and return how many changed."
    );
    let model = quote!(::laravel::model);
    let result = quote!(::laravel::Result);
    let debug = |builder: TokenStream| {
        quote! {
            impl ::core::fmt::Debug for #builder {
                fn fmt(&self, __laravel_formatter: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                    ::core::fmt::Debug::fmt(&self.0, __laravel_formatter)
                }
            }
        }
    };
    let debug_create = debug(quote!(#create));
    let debug_row = debug(quote!(#row));
    let debug_update = debug(quote!(#update<'_>));
    let debug_mass_update = debug(quote!(#mass_update));

    quote! {
        #[doc = #create_doc]
        #[must_use = "a create does nothing until it's awaited"]
        #vis struct #create(#model::CreateBuilder<#name>);

        #[allow(clippy::wrong_self_convention, reason = "each setter is named after its field")]
        impl #create {
            #(#create_setters)*

            /// Set the columns that `input` fills. A later setter replaces its values.
            #vis fn fill(self, input: impl #model::Fill<#name>) -> Self {
                Self(self.0.fill(input))
            }

            /// Create without dispatching model events. Hooks still run.
            #vis fn quietly(self) -> Self {
                Self(self.0.quietly())
            }

            /// Create `children` along with the row, through `relation`, as a factory's `has` does.
            ///
            /// # Panics
            /// Panics in the same cases as `Factory::has`.
            #[track_caller]
            #vis fn has<R, Q, C>(self, relation: R, children: C) -> Self
            where
                R: ::core::ops::Fn(&#name) -> Q + ::core::marker::Copy + ::core::marker::Send + ::core::marker::Sync + 'static,
                Q: #model::ChildrenQuery<#name>,
                C: #model::IntoChildren<#name, Q>,
            {
                Self(self.0.has(relation, children))
            }

            /// Reuse `models` instead of letting the create's factories make a new parent of their type,
            /// as a factory's `recycle` does.
            ///
            /// # Panics
            /// Panics when the create doesn't come from a factory.
            #[track_caller]
            #vis fn recycle<__N: #model::Model>(self, models: impl #model::IntoModels<__N>) -> Self {
                Self(self.0.recycle(models))
            }
        }

        impl ::core::convert::From<#model::CreateBuilder<#name>> for #create {
            fn from(__laravel_create: #model::CreateBuilder<#name>) -> Self {
                Self(__laravel_create)
            }
        }

        impl ::core::convert::From<#create> for #model::CreateBuilder<#name> {
            fn from(__laravel_create: #create) -> Self {
                __laravel_create.0
            }
        }

        impl ::core::future::IntoFuture for #create {
            type Output = #result<#name>;
            type IntoFuture = <#model::CreateBuilder<#name> as ::core::future::IntoFuture>::IntoFuture;

            fn into_future(self) -> Self::IntoFuture {
                ::core::future::IntoFuture::into_future(self.0)
            }
        }

        #debug_create

        impl #model::IntoCreate<#name> for #create {
            fn __into_create(
                self,
                _location: &'static ::core::panic::Location<'static>,
            ) -> #model::CreateBuilder<#name> {
                self.0
            }
        }

        #[doc = #row_doc]
        #[must_use = "a row does nothing until `insert` or `upsert` takes it"]
        #vis struct #row(#model::CreateBuilder<#name>);

        impl #model::IntoRow<#name> for #row {
            fn __into_row(
                self,
                _location: &'static ::core::panic::Location<'static>,
            ) -> #model::CreateBuilder<#name> {
                self.0
            }
        }

        #debug_row

        impl #model::IntoParent<#name> for #create {
            fn __parent(self) -> #model::Parent<#name> {
                #model::Parent::__create(self.0)
            }
        }

        impl<__E> #model::IntoMorphParent<__E> for #create
        where
            __E: #model::Morph + #model::Variant<#name> + ::core::convert::From<#name>,
        {
            fn __morph_parent(self) -> #model::MorphParent<__E> {
                #model::MorphParent::__of(#model::Parent::__create(self.0))
            }
        }

        #[doc = #update_doc]
        #[must_use = "an update does nothing until it's awaited"]
        #vis struct #update<'a>(#model::UpdateBuilder<'a, #name>);

        #[allow(clippy::wrong_self_convention, reason = "each setter is named after its field")]
        impl #update<'_> {
            #(#update_setters)*

            /// Set the columns that `input` fills. A later setter replaces its values.
            #vis fn fill(self, input: impl #model::Fill<#name>) -> Self {
                Self(self.0.fill(input))
            }

            /// Add `amount` to `column`, as `column = column + amount` in the database, and to the
            /// model, after the other columns are set.
            #vis fn increment<T>(self, column: #model::Column<#name, T>, amount: T) -> Self
            where
                T: ::core::ops::Add<Output = T> + ::laravel::db::IntoExpr + ::core::clone::Clone
                    + ::core::marker::Send + ::core::marker::Sync + 'static,
            {
                Self(self.0.increment(column, amount))
            }

            /// Subtract `amount` from `column`, as `column = column - amount` in the database, and
            /// from the model, after the other columns are set.
            #vis fn decrement<T>(self, column: #model::Column<#name, T>, amount: T) -> Self
            where
                T: ::core::ops::Sub<Output = T> + ::laravel::db::IntoExpr + ::core::clone::Clone
                    + ::core::marker::Send + ::core::marker::Sync + 'static,
            {
                Self(self.0.decrement(column, amount))
            }

            /// Update without dispatching `Updated`. The `updating` hook still runs.
            #vis fn quietly(self) -> Self {
                Self(self.0.quietly())
            }
        }

        impl<'a> ::core::future::IntoFuture for #update<'a> {
            type Output = #result<()>;
            type IntoFuture = <#model::UpdateBuilder<'a, #name> as ::core::future::IntoFuture>::IntoFuture;

            fn into_future(self) -> Self::IntoFuture {
                ::core::future::IntoFuture::into_future(self.0)
            }
        }

        #debug_update

        #[doc = #mass_update_doc]
        #[must_use = "an update does nothing until it's awaited"]
        #vis struct #mass_update(#model::MassUpdateBuilder<#name>);

        #[allow(clippy::wrong_self_convention, reason = "each setter is named after its field")]
        impl #mass_update {
            #(#update_setters)*

            /// Set the columns that `input` fills. A later setter replaces its values.
            #vis fn fill(self, input: impl #model::Fill<#name>) -> Self {
                Self(self.0.fill(input))
            }

            /// Add `amount` to `column`, as `column = column + amount`, unless a setter sets it.
            #vis fn increment<T>(self, column: #model::Column<#name, T>, amount: T) -> Self
            where
                T: ::core::ops::Add<Output = T> + ::laravel::db::IntoExpr,
            {
                Self(self.0.increment(column, amount))
            }

            /// Subtract `amount` from `column`, as `column = column - amount`, unless a setter sets it.
            #vis fn decrement<T>(self, column: #model::Column<#name, T>, amount: T) -> Self
            where
                T: ::core::ops::Sub<Output = T> + ::laravel::db::IntoExpr,
            {
                Self(self.0.decrement(column, amount))
            }
        }

        impl ::core::convert::From<#model::MassUpdateBuilder<#name>> for #mass_update {
            fn from(__laravel_update: #model::MassUpdateBuilder<#name>) -> Self {
                Self(__laravel_update)
            }
        }

        impl ::core::future::IntoFuture for #mass_update {
            type Output = #result<u64>;
            type IntoFuture = <#model::MassUpdateBuilder<#name> as ::core::future::IntoFuture>::IntoFuture;

            fn into_future(self) -> Self::IntoFuture {
                ::core::future::IntoFuture::into_future(self.0)
            }
        }

        #debug_mass_update
    }
}

/// Fail when a field has the name of a method that `#[model]` generates.
fn check_name(field: &Field) -> syn::Result<()> {
    let ident = field.ident.as_ref().expect("named fields have names");
    let field_name = ident.unraw().to_string();
    if GENERATED.contains(&field_name.as_str()) {
        return Err(syn::Error::new_spanned(
            ident,
            format!(
                "`{field_name}` is the name of a method that `#[model]` generates; rename the field and keep \
                 its column with `#[column(\"{field_name}\")]`"
            ),
        ));
    }

    Ok(())
}

/// The `PasswordHash`, `RememberToken`, or `Encrypted` that a field's type names, alone or in an
/// `Option`.
fn secret(ty: &syn::Type) -> Option<&Ident> {
    let ty = syntax::option_inner(ty).unwrap_or(ty);
    let syn::Type::Path(path) = ty else {
        return None;
    };

    path.path.segments.last().map(|segment| &segment.ident).filter(|ident| {
        ["PasswordHash", "RememberToken", "Encrypted"]
            .iter()
            .any(|name| ident == name)
    })
}

/// Fail for a `PasswordHash`, `RememberToken`, or `Encrypted` field that the struct's `Serialize`
/// would write. None of them implements `Serialize`, and serde's own error suggests deriving it.
fn reject_serialized_secret(field: &Field) -> syn::Result<()> {
    let Some(secret) = secret(&field.ty) else {
        return Ok(());
    };
    let skipped = field
        .attrs
        .iter()
        .filter(|attr| attr.path().is_ident("serde"))
        .any(|attr| {
            attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                .is_ok_and(|metas| {
                    metas
                        .iter()
                        .any(|meta| meta.path().is_ident("skip") || meta.path().is_ident("skip_serializing"))
                })
        });
    if skipped {
        return Ok(());
    }

    let ident = field.ident.as_ref().expect("named fields have names").unraw();
    let message = if secret == "Encrypted" {
        format!(
            "`{ident}` is encrypted, so its value stays on the server: mark the field `#[serde(skip)]`, and send \
             the value yourself where a page needs it"
        )
    } else {
        format!("`{ident}` holds a `{secret}`, which never leaves the server: mark the field `#[serde(skip)]`")
    };

    Err(syn::Error::new_spanned(&field.ty, message))
}

/// The derives that `#[model]` and `#[join_row]` add to their struct, with the serde crate that
/// `Serialize` and an application's own `Deserialize` read through `::laravel`.
pub(crate) fn derives() -> TokenStream {
    quote! {
        #[derive(::core::clone::Clone, ::core::fmt::Debug, ::laravel::model::__serde::Serialize)]
        #[serde(crate = "::laravel::model::__serde")]
    }
}

/// Whether the struct derives serde's `Deserialize`, which stays the application's choice. Fail
/// for a derive that `attribute` adds itself, which would conflict with its own.
pub(crate) fn derives_deserialize(attrs: &[Attribute], attribute: &str) -> syn::Result<bool> {
    let mut deserialize = false;
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("derive")) {
        let derives = attr.parse_args_with(Punctuated::<Path, Token![,]>::parse_terminated)?;
        for derive in &derives {
            let Some(segment) = derive.segments.last() else {
                continue;
            };
            if ["Clone", "Debug", "Serialize"]
                .iter()
                .any(|derived| segment.ident == derived)
            {
                return Err(syn::Error::new_spanned(
                    derive,
                    format!("`#[{attribute}]` derives `{}` itself; remove it", segment.ident),
                ));
            }
            deserialize |= segment.ident == "Deserialize";
        }
    }

    Ok(deserialize)
}

/// Whether the model derives `Deserialize`, and the `rename_all` rule that serde applies to its
/// fields for `Serialize` and `Deserialize`.
fn derives_serde(attrs: &[Attribute]) -> syn::Result<Serde> {
    let deserialize = derives_deserialize(attrs, "model")?;
    let (mut serialize_rule, mut deserialize_rule) = (Rename::None, Rename::None);
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("serde")) {
        attr.parse_nested_meta(|meta| {
            if !meta.path.is_ident("rename_all") {
                if meta.input.peek(Token![=]) {
                    meta.value()?.parse::<syn::Expr>()?;
                } else if !meta.input.is_empty() && !meta.input.peek(Token![,]) {
                    meta.input.parse::<proc_macro2::Group>()?;
                }
                return Ok(());
            }
            if meta.input.peek(Token![=]) {
                let rule = Rename::parse(&meta.value()?.parse()?)?;
                (serialize_rule, deserialize_rule) = (rule, rule);
                return Ok(());
            }
            meta.parse_nested_meta(|direction| {
                let rule = Rename::parse(&direction.value()?.parse()?)?;
                if direction.path.is_ident("serialize") {
                    serialize_rule = rule;
                } else if direction.path.is_ident("deserialize") {
                    deserialize_rule = rule;
                }
                Ok(())
            })
        })?;
    }

    Ok(Serde {
        serialize: serialize_rule,
        deserialize: deserialize.then_some(deserialize_rule),
    })
}

/// The field marked `#[key]`, or the `id` field.
fn key<'a>(columns: &'a [Column], name: &Ident) -> syn::Result<&'a Column> {
    let mut marked = columns.iter().filter(|column| column.is_key);
    match (marked.next(), marked.next()) {
        (Some(_), Some(second)) => Err(syn::Error::new_spanned(
            &second.ident,
            "a model has one key; mark only one field `#[key]`",
        )),
        (Some(key), None) => Ok(key),
        (None, _) => columns.iter().find(|column| column.ident == "id").ok_or_else(|| {
            syn::Error::new_spanned(
                name,
                "a model needs a key: add an `id` field, or mark the key field `#[key]`",
            )
        }),
    }
}

/// A field marked `#[embed]`, which holds a `db::Embed` struct, a column per field.
pub(crate) struct Embed {
    ident: Ident,
    ty: TokenStream,
    /// What each column's name starts with: the field's name, or the one
    /// `#[embed(prefix = "..")]` gives, and an underscore. An empty prefix adds none.
    prefix: LitStr,
    /// The field's position among the model's `#[embed]` fields.
    index: usize,
}

/// A column of the model, in field order: a column field or a `#[embed]` field, by its index.
enum Part {
    Column(usize),
    Embed(usize),
}

impl Embed {
    /// Read and remove the field's `#[embed]` attribute, or `None` when it has none.
    fn of(field: &mut Field, index: usize) -> syn::Result<Option<Self>> {
        let Some(position) = field.attrs.iter().position(|attr| attr.path().is_ident("embed")) else {
            return Ok(None);
        };
        let attr = field.attrs.remove(position);
        let ident = field.ident.clone().expect("named fields have names");
        let mut prefix = None;
        if !matches!(attr.meta, Meta::Path(_)) {
            attr.parse_nested_meta(|meta| {
                if !meta.path.is_ident("prefix") {
                    return Err(meta.error("`#[embed]` takes `prefix = \"..\"`"));
                }
                prefix = Some(meta.value()?.parse::<LitStr>()?);
                Ok(())
            })?;
        }
        // A prefix is joined to each column name with an underscore, unless it's empty...
        let prefix = match prefix {
            Some(prefix) if prefix.value().is_empty() => prefix,
            Some(prefix) => LitStr::new(&format!("{}_", prefix.value()), prefix.span()),
            None => LitStr::new(&format!("{}_", ident.unraw()), ident.span()),
        };

        Ok(Some(Self {
            ty: field.ty.to_token_stream(),
            ident,
            prefix,
            index,
        }))
    }

    /// The hidden constant that holds the field's column names.
    fn names(&self) -> Ident {
        format_ident!("__COLUMNS_{}", self.ident.unraw().to_string().to_uppercase())
    }

    /// The type that reads the field from a model.
    fn embedded(&self) -> TokenStream {
        let index = self.index;
        quote!(::laravel::model::__Embedded<#index>)
    }
}

/// The `Stamp` for the field named `field`, if the model has one.
fn stamp(columns: &[Column], field: &str) -> TokenStream {
    match columns.iter().find(|column| column.ident == field) {
        Some(Column { ident, ty, name, .. }) => quote_spanned! {ty.span()=>
            ::core::option::Option::Some(::laravel::model::Stamp::<Self> {
                name: #name,
                set: |__laravel_model, __laravel_now| __laravel_model.#ident = ::laravel::model::__stamp(__laravel_now),
            })
        },
        None => quote!(::core::option::Option::None),
    }
}

/// `BlogPost` as `blog_post`.
pub(crate) fn snake_case(name: &str) -> String {
    let mut snake = String::with_capacity(name.len() + 4);
    for (index, character) in name.chars().enumerate() {
        if character.is_uppercase() && index > 0 {
            snake.push('_');
        }
        snake.extend(character.to_lowercase());
    }

    snake
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_are_plural_snake_case_names() {
        for (name, table) in [
            ("User", "users"),
            ("BlogPost", "blog_posts"),
            ("Category", "categories"),
            ("Box", "boxes"),
            ("Match", "matches"),
            ("Wish", "wishes"),
            ("Key", "keys"),
            ("Person", "people"),
            ("Medium", "media"),
            ("Feedback", "feedback"),
            ("CameraLens", "camera_lenses"),
        ] {
            assert_eq!(plural(&snake_case(name)), table, "{name}");
        }
    }

    /// A text mark on the key is an error, and the model still expands with its search, as if the
    /// key were unmarked, so code that uses the model reports nothing more.
    #[cfg(feature = "search")]
    #[test]
    fn a_text_mark_on_the_key_fails_and_keeps_the_model() {
        for (input, message) in [
            (
                "struct Post { #[search] id: i64, #[search] title: String }",
                "`id` is `Post`'s key, which a search doesn't match as text: remove its `#[search]`, `prefix`, or \
                 `full_text` mark, and look a row up by its key in your handler when a query is an ID",
            ),
            (
                "struct Post { #[key] #[search(prefix, filterable)] slug: String, #[search] title: String }",
                "`slug` is `Post`'s key, which a search doesn't match as text",
            ),
        ] {
            let options = syn::parse_str::<Options>("searchable").unwrap();
            let output = expand(options, syn::parse_str(input).unwrap()).unwrap().to_string();
            assert_eq!(output.matches("compile_error").count(), 1, "{input}");
            assert!(output.contains(message), "{input}");
            assert!(output.contains("struct Post {"), "{input}");
            assert!(output.contains("__Declared for Post"), "{input}");
        }
    }

    #[test]
    fn invalid_models_have_actionable_errors() {
        for (options, input, message) in [
            ("", "struct User(i64);", "requires a struct with named fields"),
            ("", "struct User<T> { id: T }", "without generic parameters"),
            ("", "struct User { name: String }", "a model needs a key"),
            (
                "",
                "struct User { id: i64, delete_quietly: bool }",
                "`delete_quietly` is the name of a method",
            ),
            (
                "",
                "struct User { #[key] a: i64, #[key] b: i64 }",
                "mark only one field `#[key]`",
            ),
            ("", "struct User { id: i64, find: String }", "#[column(\"find\")]"),
            (
                "",
                "struct User { id: i64, #[column] name: String }",
                "expected attribute arguments",
            ),
            ("", "struct User { #[key = 1] id: i64 }", "unexpected token"),
            (
                "",
                "#[derive(Deserialize, Clone)] struct User { id: i64 }",
                "`#[model]` derives `Clone` itself; remove it",
            ),
            (
                "",
                "#[derive(PartialEq)] #[derive(serde::Serialize)] struct User { id: i64 }",
                "`#[model]` derives `Serialize` itself; remove it",
            ),
            (
                "",
                "struct User { id: i64, password: PasswordHash }",
                "`password` holds a `PasswordHash`, which never leaves the server: mark the field `#[serde(skip)]`",
            ),
            (
                "",
                "struct User { id: i64, remember_token: Option<auth::RememberToken> }",
                "`remember_token` holds a `RememberToken`",
            ),
            (
                "",
                "struct User { id: i64, github_token: Option<crypt::Encrypted<String>> }",
                "`github_token` is encrypted, so its value stays on the server: mark the field `#[serde(skip)]`",
            ),
            ("table = 1", "struct User { id: i64 }", "`table` is a string"),
            (
                "tables = \"users\"",
                "struct User { id: i64 }",
                "takes `table`, `connection`, `route_key`, `morph`, `hooks` and `searchable`",
            ),
            (
                "table = \"a\", table = \"b\"",
                "struct User { id: i64 }",
                "`table` is given twice",
            ),
            ("hooks, hooks", "struct User { id: i64 }", "`hooks` is given twice"),
            (
                "hooks = true",
                "struct User { id: i64 }",
                "takes `table`, `connection`, `route_key`, `morph`, `hooks` and `searchable`",
            ),
            (
                "route_key = \"slug\"",
                "struct User { id: i64 }",
                "no field is named `slug`",
            ),
            (
                "",
                "struct Post { id: i64, #[belongs_to] user: BelongsTo<User> }",
                "needs its foreign key field `user_id`",
            ),
            (
                "",
                "struct Post { id: i64, user_id: Option<i64>, #[belongs_to] user: BelongsTo<User> }",
                "declare the field `BelongsTo<Option<User>>`",
            ),
            (
                "",
                "struct Post { id: i64, user_id: i64, #[belongs_to] user: BelongsTo<Option<User>> }",
                "declare the field `BelongsTo<User>`",
            ),
            (
                "",
                "struct User { id: i64, #[has_many] posts: Vec<Post> }",
                "a `#[has_many]` field's type is `HasMany<Model>`",
            ),
            (
                "",
                "struct User { id: i64, #[has_many] posts: HasMany<Option<Post>> }",
                "a `#[has_many]` field's type is `HasMany<Model>`",
            ),
            (
                "",
                "struct User { id: i64, #[has_many(owner_key = \"id\")] posts: HasMany<Post> }",
                "`#[has_many]` takes `foreign_key`, `local_key`",
            ),
            (
                "",
                "struct User { id: i64, #[has_one] #[has_many] posts: HasMany<Post> }",
                "takes one relation attribute",
            ),
            (
                "",
                "struct User { id: i64, #[has_many(local_key = \"uuid\")] posts: HasMany<Post> }",
                "no field is named `uuid`",
            ),
            (
                "",
                "struct User { id: i64, #[has_many] load: HasMany<Post> }",
                "#[column(\"load\")]",
            ),
            (
                "",
                "struct User { id: i64, #[belongs_to_many] friends: BelongsToMany<User> }",
                "`friends` gives both of its join table's columns the name `user_id`",
            ),
            (
                "",
                "struct User { id: i64, #[belongs_to_many(related_join_key = \"user_id\")] friends: BelongsToMany<User> }",
                "`friends` gives both of its join table's columns the name `user_id`",
            ),
            (
                "",
                "struct User { id: i64, #[belongs_to_many(table = \"role_user\")] roles: BelongsToMany<Role, Membership> }",
                "`roles` reads its join table from `#[join_row(table)]` on its join row; remove `table`",
            ),
            (
                "",
                "struct User { id: i64, #[has_many] posts: HasMany<Post, Membership> }",
                "only a many-to-many field takes a second type parameter",
            ),
            (
                "",
                "struct User { id: i64, #[has_many] #[serde(default, rename(serialize = \"articles\"))] posts: HasMany<Post> }",
                "a relation serializes as the entries `posts` and `posts_count` of the model's map, so \
                 `#[serde(rename)]` can't rename it: rename the field, or the model's keys with \
                 `#[serde(rename_all = \"..\")]`",
            ),
            (
                "",
                "struct Project { id: i64, #[has_many_through(Project::environments)] deployments: HasManyThrough<Deployment> }",
                "then their relation to the related ones",
            ),
            (
                "",
                "struct Project { id: i64, #[has_many_through(Environment::project, Environment::deployments)] deployments: HasManyThrough<Deployment> }",
                "names one of `Project`'s relations first, as in `Project::project`",
            ),
            (
                "",
                "struct Project { id: i64, team_id: i64, #[belongs_to] team: BelongsTo<Team>, \
                 #[has_many_through(Project::team, Team::members)] members: HasManyThrough<User> }",
                "reaches the intermediate model through a `#[has_one]`, `#[has_many]`, `#[morph_one]`, or \
                 `#[morph_many]` relation of `Project` without `of_many`, and `team` isn't one",
            ),
            (
                "",
                "struct User { id: i64, #[has_many(latest_of_many)] orders: HasMany<Order> }",
                "`#[has_many]` takes `foreign_key`, `local_key`",
            ),
            (
                "",
                "struct User { id: i64, #[has_one(latest_of_many, oldest_of_many)] order: HasOne<Order> }",
                "`latest_of_many`, `oldest_of_many`, and `of_many` each pick the row this relation holds; give one",
            ),
            (
                "",
                "struct User { id: i64, #[has_one(of_many(Order::price, sum))] order: HasOne<Order> }",
                "`of_many` takes a column of the related model and `max` or `min`, as in `of_many(Order::price, max)`",
            ),
        ] {
            let error = syn::parse_str::<Options>(options)
                .and_then(|options| expand(options, syn::parse_str(input).unwrap()))
                .unwrap_err()
                .to_string();
            assert!(error.contains(message), "{input}: {error}");
        }
    }
}
