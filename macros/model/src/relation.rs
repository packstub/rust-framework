use proc_macro2::TokenStream;
use quote::{ToTokens, format_ident, quote, quote_spanned};
use syn::ext::IdentExt;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{Field, Ident, LitStr, Meta, Token, Type, parse_quote};

use crate::model::{Column, snake_case};
use crate::syntax;

/// The `rename_all` rule of the model's `Serialize`, and of its `Deserialize` when it derives one.
#[derive(Clone, Copy)]
pub(crate) struct Serde {
    pub(crate) serialize: Rename,
    pub(crate) deserialize: Option<Rename>,
}

/// A serde `rename_all` rule, as it renames a snake_case field.
#[derive(Clone, Copy)]
pub(crate) enum Rename {
    None,
    Upper,
    Pascal,
    Camel,
    Kebab,
    ScreamingKebab,
}

impl Rename {
    /// The rule as the framework's runtime value, which renames the keys of a relation's
    /// aggregates.
    fn tokens(self) -> TokenStream {
        let variant = match self {
            Self::None => quote!(None),
            Self::Upper => quote!(Upper),
            Self::Pascal => quote!(Pascal),
            Self::Camel => quote!(Camel),
            Self::Kebab => quote!(Kebab),
            Self::ScreamingKebab => quote!(ScreamingKebab),
        };
        quote!(::laravel::model::SerdeRename::#variant)
    }

    /// The rule that serde names `rule`, such as `camelCase`.
    pub(crate) fn parse(rule: &LitStr) -> syn::Result<Self> {
        Ok(match rule.value().as_str() {
            "lowercase" | "snake_case" => Self::None,
            "UPPERCASE" | "SCREAMING_SNAKE_CASE" => Self::Upper,
            "PascalCase" => Self::Pascal,
            "camelCase" => Self::Camel,
            "kebab-case" => Self::Kebab,
            "SCREAMING-KEBAB-CASE" => Self::ScreamingKebab,
            _ => return Err(syn::Error::new_spanned(rule, "unknown serde `rename_all` rule")),
        })
    }
}

/// What a relation attribute declares.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    BelongsTo,
    HasOne,
    HasMany,
    BelongsToMany,
    MorphTo,
    MorphOne,
    MorphMany,
    MorphToMany,
    MorphedByMany,
    HasOneThrough,
    HasManyThrough,
}

impl Kind {
    const ALL: [Self; 11] = [
        Self::BelongsTo,
        Self::HasOne,
        Self::HasMany,
        Self::HasOneThrough,
        Self::HasManyThrough,
        Self::BelongsToMany,
        Self::MorphTo,
        Self::MorphOne,
        Self::MorphMany,
        Self::MorphToMany,
        Self::MorphedByMany,
    ];

    fn of(field: &Field) -> Option<(Self, &syn::Attribute)> {
        field
            .attrs
            .iter()
            .find_map(|attr| Self::of_attr(attr).map(|kind| (kind, attr)))
    }

    fn of_attr(attr: &syn::Attribute) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| attr.path().is_ident(kind.attribute()))
    }

    const fn attribute(self) -> &'static str {
        match self {
            Self::BelongsTo => "belongs_to",
            Self::HasOne => "has_one",
            Self::HasMany => "has_many",
            Self::BelongsToMany => "belongs_to_many",
            Self::MorphTo => "morph_to",
            Self::MorphOne => "morph_one",
            Self::MorphMany => "morph_many",
            Self::MorphToMany => "morph_to_many",
            Self::MorphedByMany => "morphed_by_many",
            Self::HasOneThrough => "has_one_through",
            Self::HasManyThrough => "has_many_through",
        }
    }

    const fn field_type(self) -> &'static str {
        match self {
            Self::BelongsTo => "BelongsTo",
            Self::HasOne => "HasOne",
            Self::HasMany => "HasMany",
            Self::BelongsToMany => "BelongsToMany",
            Self::MorphTo => "MorphTo",
            Self::MorphOne => "MorphOne",
            Self::MorphMany => "MorphMany",
            Self::MorphToMany => "MorphToMany",
            Self::MorphedByMany => "MorphedByMany",
            Self::HasOneThrough => "HasOneThrough",
            Self::HasManyThrough => "HasManyThrough",
        }
    }

    const fn options(self) -> &'static [&'static str] {
        match self {
            Self::BelongsTo => &["foreign_key", "owner_key", FILTER],
            Self::HasOne => &["foreign_key", "local_key", LATEST, OLDEST, OF_MANY, FILTER],
            Self::HasMany => &["foreign_key", "local_key", FILTER],
            Self::BelongsToMany => &["table", "foreign_join_key", "related_join_key", FILTER],
            Self::MorphTo => &[],
            Self::HasManyThrough => &[FILTER],
            Self::MorphOne => &["local_key", LATEST, OLDEST, OF_MANY, FILTER],
            Self::MorphMany => &["local_key", FILTER],
            Self::MorphToMany => &["related_join_key", FILTER],
            Self::MorphedByMany => &["foreign_join_key", FILTER],
            Self::HasOneThrough => &[LATEST, OLDEST, OF_MANY, FILTER],
        }
    }

    /// How many paths the attribute names before its options: the `#[morph_to]` relation or
    /// `MorphKey` field of a morph attribute, as in `#[morph_many(Comment::commentable)]`, or
    /// the two relations of a through attribute, as in
    /// `#[has_many_through(Project::environments, Environment::deployments)]`.
    const fn paths(self) -> usize {
        match self {
            Self::MorphOne | Self::MorphMany | Self::MorphToMany | Self::MorphedByMany => 1,
            Self::HasOneThrough | Self::HasManyThrough => 2,
            Self::BelongsTo | Self::HasOne | Self::HasMany | Self::BelongsToMany | Self::MorphTo => 0,
        }
    }

    /// Whether the relation links its rows through a join table, and its method returns a
    /// `ManyToMany`.
    const fn is_many_to_many(self) -> bool {
        matches!(self, Self::BelongsToMany | Self::MorphToMany | Self::MorphedByMany)
    }
}

/// A relation field, such as `#[has_many] pub posts: HasMany<Post>`.
pub(crate) struct Relation {
    ident: Ident,
    vis: TokenStream,
    ty: TokenStream,
    kind: Kind,
    /// The related model, without the `Option` of a relation that can be empty.
    related: TokenStream,
    /// The related model's name, such as `BlogPost`.
    related_name: String,
    optional: bool,
    /// The `#[belongs_to_many]` field's join row, such as `Membership` in
    /// `BelongsToMany<Role, Membership>`.
    join: Option<TokenStream>,
    options: Options,
    /// The related model's `#[morph_to]` relation that a `#[morph_one]` or `#[morph_many]`
    /// attribute names, such as `Comment::commentable`.
    morph_to: Option<TokenStream>,
    /// The relations that a `#[has_one_through]` or `#[has_many_through]` attribute names.
    through: Option<Through>,
    /// How a relation that holds one model picks it from many related rows.
    of_many: Option<OfMany>,
    /// The condition that every related row meets, as in `filter = !Post::published_at.is_null()`.
    filter: Option<syn::Expr>,
    serde: Serde,
}

/// The relations of a through attribute: this model's relation to the intermediate model, as
/// its field, and the intermediate model's relation to the related model, as a path.
struct Through {
    first: Ident,
    second: TokenStream,
    /// The hidden function of the intermediate model that says whether `second` can be a
    /// through relation's second relation, as [`Relation::hop`] declares it.
    hop: TokenStream,
}

/// A `latest_of_many`, `oldest_of_many`, or `of_many` option: whether it picks the row with the
/// largest value, and the related model's column it compares, or else the key.
struct OfMany {
    max: bool,
    column: Option<syn::Path>,
}

const LATEST: &str = "latest_of_many";
const OLDEST: &str = "oldest_of_many";
const OF_MANY: &str = "of_many";
const FILTER: &str = "filter";

/// A marker trait's impl for a relation, such as `impl __BelongsTo<User> for Post {}`.
pub(crate) struct Marker {
    marker: &'static str,
    /// The related model's path, as its segments.
    path: Vec<String>,
    pub(crate) tokens: TokenStream,
}

impl Marker {
    /// Whether `other` implements the same trait for the same model, which may be written as a
    /// longer path, such as `User` and `crate::models::User`. Two impls of one would conflict.
    pub(crate) fn repeats(&self, other: &Self) -> bool {
        self.marker == other.marker && (self.path.ends_with(&other.path) || other.path.ends_with(&self.path))
    }
}

impl Relation {
    /// The relation that `field` declares, if it has a relation attribute, which this removes. It
    /// marks the field to flatten into the model's map through the functions that [`Self::serde`]
    /// generates.
    pub(crate) fn of(field: &mut Field, model: &Ident, serde: Serde) -> syn::Result<Option<Self>> {
        let Some((kind, attr)) = Kind::of(field) else {
            return Ok(None);
        };
        let Attribute {
            options,
            paths,
            of_many,
            filter,
        } = Attribute::parse(kind, attr)?;
        let (morph_to, through) = match &paths[..] {
            [] => (None, None),
            [morph] => (Some(morph.to_token_stream()), None),
            [first, second] => {
                let own = first.leading_colon.is_none()
                    && first.segments.len() == 2
                    && (first.segments[0].ident == "Self" || first.segments[0].ident == *model);
                if !own {
                    let field = first.segments.last().map(|segment| segment.ident.unraw().to_string());
                    return Err(syn::Error::new_spanned(
                        first,
                        format!(
                            "`#[{}]` names one of `{model}`'s relations first, as in `{model}::{}`",
                            kind.attribute(),
                            field.unwrap_or_default()
                        ),
                    ));
                }
                // The intermediate model's hidden `__laravel_hop_<field>` function, at the path of...
                // the relation it describes...
                let leading = &second.leading_colon;
                let init = second.segments.iter().take(second.segments.len().saturating_sub(1));
                let last = second
                    .segments
                    .last()
                    .map(|last| format_ident!("__laravel_hop_{}", last.ident.unraw(), span = last.ident.span()));
                let through = Through {
                    first: first.segments[1].ident.clone(),
                    second: second.to_token_stream(),
                    hop: quote!(#leading #(#init ::)* #last),
                };
                (None, Some(through))
            }
            _ => unreachable!("`Attribute::parse` reads at most two paths"),
        };
        if field.attrs.iter().filter(|attr| Kind::of_attr(attr).is_some()).count() > 1 {
            return Err(syn::Error::new_spanned(
                &field.ty,
                "a relation field takes one relation attribute",
            ));
        }
        field.attrs.retain(|attr| Kind::of_attr(attr).is_none());

        let ident = field.ident.clone().expect("named fields have names");
        let (related, related_name, optional) = related(&field.ty, kind)?;
        let join = join_row(&field.ty, kind)?;
        let field_name = ident.unraw().to_string();
        reject_rename(field, &field_name)?;
        let serialize = format!("{model}::__serialize_{field_name}");
        let deserialize = serde.deserialize.map(|_| {
            let path = format!("{model}::__deserialize_{field_name}");
            quote!(deserialize_with = #path,)
        });
        field
            .attrs
            .push(parse_quote!(#[serde(flatten, serialize_with = #serialize, #deserialize)]));

        Ok(Some(Self {
            ident,
            vis: field.vis.to_token_stream(),
            ty: field.ty.to_token_stream(),
            kind,
            related,
            related_name,
            optional,
            join,
            options,
            morph_to,
            through,
            of_many,
            filter,
            serde,
        }))
    }

    /// The functions that serialize the field as the entries `posts`, `posts_count`, and the
    /// other aggregates of the model's map, and read them back when the model derives
    /// `Deserialize`.
    pub(crate) fn serde(&self, model: &Ident) -> TokenStream {
        let Self { ident, ty, serde, .. } = self;
        let field = ident.unraw().to_string();
        let keys = |rename: Rename| {
            let rename = rename.tokens();
            quote!(&::laravel::model::RelationKeys { field: #field, rename: #rename })
        };
        let serialize_keys = keys(serde.serialize);
        let serialize_function = format_ident!("__serialize_{field}");
        let serialize = quote! {
            #[doc(hidden)]
            fn #serialize_function<S: ::laravel::model::__serde::Serializer>(
                __laravel_field: &#ty,
                __laravel_serializer: S,
            ) -> ::core::result::Result<S::Ok, S::Error> {
                __laravel_field.__serialize(#serialize_keys, __laravel_serializer)
            }
        };
        let deserialize = serde.deserialize.map(|rename| {
            let keys = keys(rename);
            let function = format_ident!("__deserialize_{field}");
            let name = self.name(model);
            quote! {
                #[doc(hidden)]
                fn #function<'de, D: ::laravel::model::__serde::Deserializer<'de>>(
                    __laravel_deserializer: D,
                ) -> ::core::result::Result<#ty, D::Error> {
                    <#ty>::__deserialize(__laravel_deserializer, #name, #keys)
                }
            }
        });

        quote!(#serialize #deserialize)
    }

    /// The field's value in a model read from a row: not loaded.
    pub(crate) fn unloaded(&self, model: &Ident) -> TokenStream {
        let Self { ident, ty, .. } = self;
        let name = self.name(model);
        quote_spanned!(ty.span()=> #ident: <#ty>::__named(#name))
    }

    /// The static that holds the relation's definition, the relation method, and the arm of
    /// `Model::__relation` that finds the definition by the method.
    pub(crate) fn expand(
        &self,
        model: &Ident,
        columns: &[Column],
        key: &Column,
        relations: &[Self],
    ) -> syn::Result<(TokenStream, TokenStream, TokenStream)> {
        let Self {
            ident,
            vis,
            ty,
            related,
            ..
        } = self;
        if self.kind == Kind::MorphTo {
            return self.expand_morph_to(model, columns);
        }
        let definition = self.definition(model, columns, key, relations)?;
        let field = ident.unraw().to_string();
        let static_name = self.static_name(model);
        let lint = static_name.to_string().chars().any(char::is_lowercase).then(|| {
            quote!(#[expect(
                non_upper_case_globals,
                reason = "named as the model and field are written, which snake-casing could make alike"
            )])
        });
        let relation = quote!(::laravel::model::AnyRelation<#model, #related>);

        let definition = quote! {
            #[doc(hidden)]
            #lint
            static #static_name: &'static dyn #relation = &#definition;
        };
        let method = if self.kind.is_many_to_many() {
            let doc =
                format!("The `{field}` relation: a query of the related models, and the writes to its join table.");
            let join = self.join.clone().unwrap_or_else(|| quote!(()));
            quote! {
                #[doc = #doc]
                #vis fn #ident(&self) -> ::laravel::model::ManyToMany<Self, #related, #join> {
                    ::laravel::model::ManyToMany::__new(#static_name, self)
                }
            }
        } else {
            let doc = format!("The `{field}` relation: a query of this model's related rows.");
            quote! {
                #[doc = #doc]
                #vis fn #ident(&self) -> ::laravel::db::Builder<#related> {
                    <dyn #relation>::query(#static_name, self)
                }
            }
        };
        let lookup = quote_spanned! {ty.span()=>
            if __laravel_method == ::laravel::model::__method_id(&Self::#ident) {
                return ::core::option::Option::Some(&#static_name);
            }
        };

        Ok((definition, method, lookup))
    }

    /// The relation's setters on the model's create builder and, for a `#[belongs_to]` relation,
    /// its update builder. A `#[belongs_to]` setter takes the related model. The others take creates
    /// of related models, which the create makes after the row.
    pub(crate) fn setters(&self, model: &Ident, columns: &[Column]) -> syn::Result<(TokenStream, Option<TokenStream>)> {
        let Self {
            ident, vis, related, ..
        } = self;
        let field = ident.unraw().to_string();
        let create = quote!(<#related as ::laravel::model::Model>::Create);
        Ok(match self.kind {
            Kind::BelongsTo => {
                let foreign = &self.foreign_key(columns)?.ident;
                let owner = self.owner()?;
                let doc = format!(
                    "Set `{}` to the key of the `{field}` model, or of the one that a create of it makes first.",
                    foreign.unraw()
                );
                let name = self.name(model);
                let setter = quote! {
                    #[doc = #doc]
                    #vis fn #ident(self, #ident: impl ::laravel::model::IntoParent<#related>) -> Self {
                        Self(self.0.belongs_to(
                            #model::#foreign,
                            #owner,
                            #ident,
                            |__laravel_model| &mut __laravel_model.#ident,
                            #name,
                        ))
                    }
                };
                let doc = format!(
                    "Set `{}` to the key of the `{field}` model, and hold the model in `{field}`.",
                    foreign.unraw()
                );
                let update = quote! {
                    #[doc = #doc]
                    #vis fn #ident(self, #ident: impl ::core::borrow::Borrow<#related>) -> Self {
                        Self(self.0.belongs_to(
                            #model::#foreign,
                            #owner,
                            ::core::borrow::Borrow::borrow(&#ident),
                            |__laravel_model| &mut __laravel_model.#ident,
                            #name,
                        ))
                    }
                };
                (setter, Some(update))
            }
            Kind::MorphTo => {
                let marker = self.marker(model);
                let doc = format!(
                    "Set the type and key columns of `{field}` to the model's, and hold the model in `{field}`."
                );
                let enumeration = &self.related;
                let setter = quote! {
                    #[doc = #doc]
                    #vis fn #ident(self, #ident: impl ::laravel::model::IntoMorphParent<#enumeration>) -> Self {
                        Self(self.0.morph_to::<#marker>(#ident))
                    }
                };
                let update = quote! {
                    #[doc = #doc]
                    #vis fn #ident(self, #ident: impl ::laravel::model::IntoMorph<#enumeration>) -> Self {
                        Self(self.0.morph_to::<#marker>(#ident))
                    }
                };
                (setter, Some(update))
            }
            Kind::HasOne | Kind::MorphOne => {
                let doc = format!("Create the `{field}` model after the row.");
                let setter = quote! {
                    #[doc = #doc]
                    #vis fn #ident(self, #ident: #create) -> Self {
                        Self(self.0.children(#model::#ident, [#ident]))
                    }
                };
                (setter, None)
            }
            Kind::HasOneThrough | Kind::HasManyThrough => (TokenStream::new(), None),
            Kind::HasMany | Kind::BelongsToMany | Kind::MorphMany | Kind::MorphToMany | Kind::MorphedByMany => {
                let doc = format!("Create the `{field}` models after the row.");
                let setter = quote! {
                    #[doc = #doc]
                    #vis fn #ident(self, #ident: impl ::core::iter::IntoIterator<Item = #create>) -> Self {
                        Self(self.0.children(#model::#ident, #ident))
                    }
                };
                (setter, None)
            }
        })
    }

    /// For a `#[belongs_to]` relation, the lookup that `Model::__inverse` runs to find it from its
    /// related model and foreign key.
    pub(crate) fn inverse_lookup(&self, model: &Ident, columns: &[Column]) -> syn::Result<Option<TokenStream>> {
        if self.kind != Kind::BelongsTo {
            return Ok(None);
        }
        let related = &self.related;
        let foreign = &self.foreign_key(columns)?.name;
        let static_name = self.static_name(model);
        Ok(Some(quote! {
            if __laravel_parent == ::core::any::TypeId::of::<#related>() && __laravel_column == #foreign {
                return ::core::option::Option::Some(&#static_name);
            }
        }))
    }

    /// The traits that mark the model as having a relation of this kind to the related model, such
    /// as `__BelongsTo<User>`, which factories' bounds check.
    pub(crate) fn markers(&self, model: &Ident) -> Vec<Marker> {
        let markers: &[&str] = match self.kind {
            Kind::BelongsTo => &["__BelongsTo"],
            Kind::HasOne | Kind::MorphOne => &["__Has"],
            Kind::HasMany | Kind::MorphMany => &["__Has", "__HasMany"],
            Kind::BelongsToMany
            | Kind::MorphTo
            | Kind::MorphToMany
            | Kind::MorphedByMany
            | Kind::HasOneThrough
            | Kind::HasManyThrough => return Vec::new(),
        };
        let related = &self.related;
        // The path's segments without its leading `crate`, `self`, and `super`, so `User` and...
        // `crate::models::User` compare alike...
        let path: Vec<String> = related
            .to_string()
            .split("::")
            .map(|segment| segment.trim().to_owned())
            .filter(|segment| !matches!(segment.as_str(), "" | "crate" | "self" | "super"))
            .map(|segment| if segment == "Self" { model.to_string() } else { segment })
            .collect();
        markers
            .iter()
            .map(|&marker| {
                let trait_name = format_ident!("{marker}");
                Marker {
                    marker,
                    path: path.clone(),
                    tokens: quote!(impl ::laravel::model::#trait_name<#related> for #model {}),
                }
            })
            .collect()
    }

    /// A `#[morph_to]` relation's marker type, which carries its columns and field, and its
    /// method, which returns a `MorphQuery` of the marker.
    fn expand_morph_to(
        &self,
        model: &Ident,
        columns: &[Column],
    ) -> syn::Result<(TokenStream, TokenStream, TokenStream)> {
        let Self {
            ident,
            vis,
            ty,
            related,
            ..
        } = self;
        let (morph, key) = self.morph_columns(columns)?;
        let marker = self.marker(model);
        let name = self.name(model);
        let (morph_ident, morph_ty) = (&morph.ident, &morph.ty);
        let (key_ident, key_ty) = (&key.ident, &key.ty);
        let field = ident.unraw().to_string();
        let definition = quote! {
            #[doc(hidden)]
            #[derive(::core::clone::Clone, ::core::marker::Copy)]
            #[expect(non_camel_case_types, reason = "named as the model and field are written")]
            #vis struct #marker;

            impl ::laravel::model::MorphField for #marker {
                type Parent = #model;
                type Enum = #related;
                type Type = #morph_ty;
                type Id = #key_ty;
                type Slot = #ty;

                const NAME: &'static str = #name;
                const TYPE: ::laravel::model::Column<#model, #morph_ty> = #model::#morph_ident;
                const ID: ::laravel::model::Column<#model, #key_ty> = #model::#key_ident;

                fn field(__laravel_parent: &mut #model) -> &mut #ty {
                    &mut __laravel_parent.#ident
                }
            }
        };
        let doc = format!("The `{field}` relation: the model it refers to.");
        let method = quote! {
            #[doc = #doc]
            #vis fn #ident(&self) -> ::laravel::model::MorphQuery<#marker> {
                ::laravel::model::MorphQuery::__new(self)
            }
        };

        Ok((definition, method, TokenStream::new()))
    }

    /// The marker type of a `#[morph_to]` relation.
    fn marker(&self, model: &Ident) -> Ident {
        format_ident!("__laravel_morph_{model}_{}", self.ident.unraw())
    }

    /// A `#[morph_to]` relation's type and key columns, such as `commentable_type` and
    /// `commentable_id`, checked against whether the relation can be empty.
    fn morph_columns<'a>(&self, columns: &'a [Column]) -> syn::Result<(&'a Column, &'a Column)> {
        let field = self.ident.unraw().to_string();
        let find = |suffix: &str| {
            let name = format!("{field}_{suffix}");
            let column = columns
                .iter()
                .find(|column| column.ident.unraw() == name)
                .ok_or_else(|| {
                    syn::Error::new(
                        self.ident.span(),
                        format!(
                            "`#[morph_to]` on `{field}` needs the fields `{field}_type` and `{field}_id`; add `{name}`"
                        ),
                    )
                })?;
            match (self.optional, column.optional) {
                (false, true) => Err(syn::Error::new_spanned(
                    &self.ty,
                    format!(
                        "`{name}` is an `Option`, so `{field}` can be empty; declare the field `MorphTo<Option<{}>>`",
                        self.related_name
                    ),
                )),
                (true, false) => Err(syn::Error::new_spanned(
                    &self.ty,
                    format!(
                        "`{name}` isn't an `Option`, so `{field}` always has a row; declare the field `MorphTo<{}>`",
                        self.related_name
                    ),
                )),
                _ => Ok(column),
            }
        };
        Ok((find("type")?, find("id")?))
    }

    fn static_name(&self, model: &Ident) -> Ident {
        format_ident!("__LARAVEL_{model}_{}", self.ident.unraw())
    }

    /// The columns that a `#[belongs_to]` or `#[morph_to]` relation's setter sets.
    pub(crate) fn sets_columns<'a>(&self, columns: &'a [Column]) -> Vec<&'a Column> {
        match self.kind {
            Kind::BelongsTo => self.foreign_key(columns).into_iter().collect(),
            Kind::MorphTo => self
                .morph_columns(columns)
                .map(|(morph, key)| vec![morph, key])
                .unwrap_or_default(),
            Kind::HasOne
            | Kind::HasMany
            | Kind::BelongsToMany
            | Kind::MorphOne
            | Kind::MorphMany
            | Kind::MorphToMany
            | Kind::MorphedByMany
            | Kind::HasOneThrough
            | Kind::HasManyThrough => Vec::new(),
        }
    }

    pub(crate) fn ident(&self) -> &Ident {
        &self.ident
    }

    /// Whether a through relation may reach rows through this relation: a `#[has_one]`,
    /// `#[has_many]`, `#[morph_one]`, or `#[morph_many]` that doesn't pick one of many rows.
    fn reaches_rows(&self) -> bool {
        matches!(
            self.kind,
            Kind::HasOne | Kind::HasMany | Kind::MorphOne | Kind::MorphMany
        ) && self.of_many.is_none()
    }

    /// The hidden function that tells a through relation of another model, at compile time,
    /// whether it may name this relation second.
    pub(crate) fn hop(&self) -> TokenStream {
        let name = format_ident!("__laravel_hop_{}", self.ident.unraw());
        let marker = if self.reaches_rows() {
            quote!(::laravel::model::__ReachesRows)
        } else {
            quote!(::laravel::model::__PicksOrOwns)
        };

        quote! {
            #[doc(hidden)]
            pub const fn #name() -> #marker {
                #marker
            }
        }
    }

    /// The relation's name in messages, such as `User::posts`.
    fn name(&self, model: &Ident) -> LitStr {
        LitStr::new(&format!("{model}::{}", self.ident.unraw()), self.ident.span())
    }

    fn option(&self, name: &str) -> Option<&LitStr> {
        self.options
            .iter()
            .find(|(option, _)| option == name)
            .map(|(_, value)| value)
    }

    /// A `Definition` constructor call for this relation, with its `filter` and how it picks one
    /// of many rows.
    fn definition(
        &self,
        model: &Ident,
        columns: &[Column],
        key: &Column,
        relations: &[Self],
    ) -> syn::Result<TokenStream> {
        let mut definition = self.constructor(model, columns, key, relations)?;
        if let Some(filter) = &self.filter {
            let condition = quote_spanned!(filter.span()=> ::laravel::db::IntoCondition::into_condition(#filter));
            definition = quote!(#definition.filter(|| #condition));
        }
        let Some(OfMany { max, column }) = &self.of_many else {
            return Ok(definition);
        };
        let related = &self.related;
        let column = match column {
            Some(column) => column.to_token_stream(),
            None => quote!(<#related as ::laravel::model::Model>::META.key),
        };
        let aggregate = if *max { quote!(max) } else { quote!(min) };
        let of_many = quote_spanned!(column.span()=> ::laravel::model::OfMany::#aggregate::<#related, _>(#column));

        Ok(quote!(#definition.of_many(#of_many)))
    }

    /// A `Definition` constructor call for this relation.
    fn constructor(
        &self,
        model: &Ident,
        columns: &[Column],
        key: &Column,
        relations: &[Self],
    ) -> syn::Result<TokenStream> {
        let Self { ident, ty, related, .. } = self;
        let name = self.name(model);
        let parent = snake_case(&model.to_string());
        let related_name = snake_case(&self.related_name);
        let definition = quote!(::laravel::model::Definition::<#model, #related, _, #ty>);
        let field = quote!(|__laravel_model| &mut __laravel_model.#ident);
        let key_of = |column: &Column| {
            let ident = &column.ident;
            quote!(|__laravel_model| ::laravel::model::ForeignKey::key(&__laravel_model.#ident))
        };

        Ok(match self.kind {
            Kind::BelongsTo => {
                let foreign = self.foreign_key(columns)?;
                let foreign_name = &foreign.name;
                let parent_key = key_of(foreign);
                let owner = self.owner()?;
                let foreign = &foreign.ident;
                quote! {
                    #definition::belongs_to(
                        #name,
                        #foreign_name,
                        #parent_key,
                        #owner,
                        #field,
                        |__laravel_create, __laravel_parent| {
                            __laravel_create.belongs_to(
                                #model::#foreign,
                                #owner,
                                __laravel_parent,
                                |__laravel_model| &mut __laravel_model.#ident,
                                #name,
                            )
                        },
                    )
                }
            }
            Kind::HasOne | Kind::HasMany | Kind::MorphOne | Kind::MorphMany => {
                let local = match self.option("local_key") {
                    Some(local) => columns
                        .iter()
                        .find(|column| column.ident.unraw() == local.value())
                        .ok_or_else(|| {
                            syn::Error::new_spanned(local, format!("no field is named `{}`", local.value()))
                        })?,
                    None => key,
                };
                let foreign = match self.option("foreign_key") {
                    Some(foreign) => syntax::field_ident(foreign)?,
                    None => Ident::new(&format!("{parent}_id"), ident.span()),
                };
                let local_name = &local.name;
                let local_ty = &local.ty;
                let parent_key = key_of(local);
                match &self.morph_to {
                    Some(morph_to) => {
                        let pair = quote_spanned! {morph_to.span()=>
                            ::laravel::model::__morph_pair::<#related, #model, _>(#morph_to)
                        };
                        quote! {
                            ::laravel::model::Definition::<#model, #related, #local_ty, #ty>::morph(
                                #name, #local_name, #parent_key, #pair, #field,
                            )
                        }
                    }
                    None => quote! {
                        ::laravel::model::Definition::<#model, #related, #local_ty, #ty>::has(
                            #name, #local_name, #parent_key, #related::#foreign, #field,
                        )
                    },
                }
            }
            Kind::MorphTo => unreachable!("`expand_morph_to` declares a `#[morph_to]` relation"),
            Kind::HasOneThrough | Kind::HasManyThrough => {
                let Through { first, second, hop } =
                    self.through.as_ref().expect("`Attribute::parse` requires the paths");
                let reaches = |relation: &&Self| relation.reaches_rows();
                let Some(intermediate) = relations
                    .iter()
                    .find(|relation| relation.ident.unraw() == first.unraw())
                    .filter(reaches)
                else {
                    return Err(syn::Error::new_spanned(
                        first,
                        format!(
                            "`#[{}]` reaches the intermediate model through a `#[has_one]`, `#[has_many]`, \
                             `#[morph_one]`, or `#[morph_many]` relation of `{model}` without `of_many`, and `{}` isn't one",
                            self.kind.attribute(),
                            first.unraw()
                        ),
                    ));
                };
                let first = intermediate.definition(model, columns, key, relations)?;
                let intermediate = &intermediate.related;
                let hop = quote_spanned!(second.span()=> ::laravel::model::__hop::<#intermediate, #related, _, _>(#second, #hop()));
                quote! {
                    ::laravel::model::Definition::<#model, #related, _, #ty>::through(#name, &#first, #hop, #field)
                }
            }
            Kind::MorphToMany | Kind::MorphedByMany | Kind::BelongsToMany => {
                let option = |name: &str, default: String| {
                    let value = self.option(name).map_or(default, LitStr::value);
                    LitStr::new(&value, ident.span())
                };
                let foreign_join_key = option("foreign_join_key", format!("{parent}_id"));
                let related_join_key = option("related_join_key", format!("{related_name}_id"));
                let join = self.join.as_ref().map_or_else(|| quote!(_), |join| quote!(#join));
                let table = match self.kind {
                    // The rows hold this model's morph name, and the related model's for `#[morphed_by_many]`...
                    Kind::MorphToMany => {
                        let path = self.morph_to.as_ref().expect("`options` requires the path");
                        quote_spanned!(path.span()=> ::laravel::model::JoinTable::morph_to_many::<#join, #model, _>(#path, #related_join_key))
                    }
                    Kind::MorphedByMany => {
                        let path = self.morph_to.as_ref().expect("`options` requires the path");
                        quote_spanned!(path.span()=> ::laravel::model::JoinTable::morphed_by_many::<#join, #related, _>(#path, #foreign_join_key))
                    }
                    _ => self.join_table(&foreign_join_key, &related_join_key, &parent, &related_name)?,
                };
                let model_trait = quote!(::laravel::model::Model);
                let key_ident = &key.ident;
                quote! {
                    ::laravel::model::Definition::<#model, #related, <#model as #model_trait>::Key, #ty>::belongs_to_many(
                        #name,
                        #table,
                        <#model as #model_trait>::META.key.name(),
                        |__laravel_model| ::core::option::Option::Some(&__laravel_model.#key_ident),
                        <#related as #model_trait>::META.key.name(),
                        #field,
                    )
                }
            }
        })
    }

    /// The join table of a `#[belongs_to_many]` relation: its join row's table, or the `table`
    /// option, or the two models' names in alphabetical order.
    fn join_table(
        &self,
        foreign_join_key: &LitStr,
        related_join_key: &LitStr,
        parent: &str,
        related_name: &str,
    ) -> syn::Result<TokenStream> {
        let ident = &self.ident;
        if foreign_join_key.value() == related_join_key.value() {
            return Err(syn::Error::new_spanned(
                ident,
                format!(
                    "`{}` gives both of its join table's columns the name `{}`; name the related model's \
                     column, such as `#[belongs_to_many(related_join_key = \"friend_id\")]`",
                    ident.unraw(),
                    foreign_join_key.value()
                ),
            ));
        }
        if let Some(join) = &self.join {
            if let Some(table) = self.option("table") {
                return Err(syn::Error::new_spanned(
                    table,
                    format!(
                        "`{}` reads its join table from `#[join_row(table)]` on its join row; remove `table`",
                        ident.unraw()
                    ),
                ));
            }
            return Ok(quote!(::laravel::model::JoinTable::of::<#join>(#foreign_join_key, #related_join_key)));
        }
        let mut names = [parent, related_name];
        names.sort_unstable();
        let table = self.option("table").map_or_else(|| names.join("_"), LitStr::value);
        let table = LitStr::new(&table, ident.span());

        Ok(quote!(::laravel::model::JoinTable::new(#table, #foreign_join_key, #related_join_key)))
    }

    /// The hidden method that scopes a nested route binding through this relation, and the
    /// registration that lets the child's binding find it: the parent's query of its related rows,
    /// or, for a `#[belongs_to]`, the child's rows whose foreign key holds the parent's key.
    pub(crate) fn route_scope(
        &self,
        model: &Ident,
        columns: &[Column],
    ) -> syn::Result<Option<(TokenStream, TokenStream)>> {
        // A relation that picks one of many rows doesn't say which rows a parent owns...
        if self.kind == Kind::MorphTo || self.of_many.is_some() {
            return Ok(None);
        }
        let field = self.ident.unraw().to_string();
        let related = &self.related;
        let method = format_ident!("__laravel_route_scope_{field}");
        let name = format!("{model}::{field}");
        let parameter = quote!(::laravel::routing::__Parameter);
        let scope = quote! {
            ::core::pin::Pin<::std::boxed::Box<
                dyn ::core::future::Future<
                    Output = ::laravel::Result<::std::boxed::Box<dyn ::core::any::Any + ::core::marker::Send>>,
                > + ::core::marker::Send + 'a,
            >>
        };
        let (child, parent, side, body) = if self.kind == Kind::BelongsTo {
            let foreign = &self.foreign_key(columns)?.name;
            let owner = self.owner()?;
            let static_name = self.static_name(model);
            let body = quote! {
                ::laravel::model::__scope_owned::<#model, #related, _>(
                    #static_name, #foreign, #owner, __laravel_parent, __laravel_grandparents,
                )
            };
            (quote!(#model), quote!(#related), quote!(Child), body)
        } else {
            let static_name = self.static_name(model);
            let body = quote! {
                ::laravel::model::__scope_through::<#model, #related>(#static_name, __laravel_parent, __laravel_grandparents)
            };
            (quote!(#related), quote!(#model), quote!(Parent), body)
        };

        let method_tokens = quote! {
            #[doc(hidden)]
            fn #method<'a>(
                __laravel_parent: &'a #parameter,
                __laravel_grandparents: &'a [#parameter],
            ) -> #scope {
                #body
            }
        };
        let filtered = self.filter.is_some();
        let registration = quote! {
            ::laravel::__inventory::submit! {
                ::laravel::model::__RouteScope {
                    child: ::core::any::TypeId::of::<#child>,
                    parent: ::core::any::TypeId::of::<#parent>,
                    parent_parameter: <#parent as ::laravel::routing::RouteModel>::PARAMETER,
                    side: ::laravel::model::__Side::#side,
                    field: #field,
                    name: #name,
                    filtered: #filtered,
                    query: #model::#method,
                }
            }
        };

        Ok(Some((method_tokens, registration)))
    }

    /// The related model's column that a `#[belongs_to]` relation's foreign key holds.
    fn owner(&self) -> syn::Result<TokenStream> {
        let related = &self.related;
        Ok(match self.option("owner_key") {
            Some(owner) => {
                let owner = syntax::field_ident(owner)?;
                quote!(#related::#owner)
            }
            None => quote!(<#related as ::laravel::model::Model>::META.key),
        })
    }

    /// The column that a `#[belongs_to]` relation's foreign key is in, checked against whether
    /// the relation can be empty.
    fn foreign_key<'a>(&self, columns: &'a [Column]) -> syn::Result<&'a Column> {
        let field = self.ident.unraw().to_string();
        let (name, span) = match self.option("foreign_key") {
            Some(foreign) => (foreign.value(), foreign.span()),
            None => (format!("{field}_id"), self.ident.span()),
        };
        let foreign = columns
            .iter()
            .find(|column| column.ident.unraw() == name)
            .ok_or_else(|| {
                syn::Error::new(
                    span,
                    format!(
                        "`#[belongs_to]` on `{field}` needs its foreign key field `{name}`; add the field, or name \
                         another with `#[belongs_to(foreign_key = \"..\")]`"
                    ),
                )
            })?;
        let related = &self.related_name;
        match (self.optional, foreign.optional) {
            (false, true) => Err(syn::Error::new_spanned(
                &self.ty,
                format!(
                    "`{name}` is an `Option`, so `{field}` can be empty; declare the field `BelongsTo<Option<{related}>>`"
                ),
            )),
            (true, false) => Err(syn::Error::new_spanned(
                &self.ty,
                format!(
                    "`{name}` isn't an `Option`, so `{field}` always has a row; declare the field `BelongsTo<{related}>`"
                ),
            )),
            _ => Ok(foreign),
        }
    }
}

/// A relation attribute's options, each with its value.
type Options = Vec<(String, LitStr)>;

/// What a relation attribute holds: the paths it names first, such as `Comment::commentable` in
/// `#[morph_many(Comment::commentable)]`, its options, such as `foreign_key = "author_id"`, its
/// `latest_of_many`, `oldest_of_many`, or `of_many` option, and its `filter`.
struct Attribute {
    options: Options,
    paths: Vec<syn::Path>,
    of_many: Option<OfMany>,
    filter: Option<syn::Expr>,
}

impl Attribute {
    fn parse(kind: Kind, attr: &syn::Attribute) -> syn::Result<Self> {
        let mut parsed = Self {
            options: Vec::new(),
            paths: Vec::new(),
            of_many: None,
            filter: None,
        };
        let missing = || {
            let message = match kind {
                Kind::MorphToMany | Kind::MorphedByMany => format!(
                    "`#[{0}]` names the join row's `MorphKey` field, as in `#[{0}(Tagging::taggable)]`",
                    kind.attribute()
                ),
                Kind::HasOneThrough => format!(
                    "`#[{}]` names this model's relation to the intermediate model, then that model's relation to \
                     the related one, as in `#[has_one_through(Mechanic::car, Car::owner)]`",
                    kind.attribute()
                ),
                Kind::HasManyThrough => format!(
                    "`#[{}]` names this model's relation to the intermediate models, then their relation to the \
                     related ones, as in `#[has_many_through(Project::environments, Environment::deployments)]`",
                    kind.attribute()
                ),
                _ => format!(
                    "`#[{0}]` names the related model's `#[morph_to]` relation, as in `#[{0}(Comment::commentable)]`",
                    kind.attribute()
                ),
            };
            syn::Error::new_spanned(attr, message)
        };
        if let Meta::Path(_) = attr.meta {
            if kind.paths() > 0 {
                return Err(missing());
            }
            return Ok(parsed);
        }
        attr.parse_nested_meta(|meta| {
            let option = meta.path.get_ident().map(ToString::to_string).unwrap_or_default();
            let is_option = kind.options().contains(&option.as_str());
            let leading = parsed.options.is_empty() && parsed.of_many.is_none() && parsed.filter.is_none();
            if leading && parsed.paths.len() < kind.paths() && !is_option && !meta.input.peek(Token![=]) {
                parsed.paths.push(meta.path);
                return Ok(());
            }
            if kind.options().is_empty() {
                return Err(meta.error(format!("`#[{}]` takes no options", kind.attribute())));
            }
            if !is_option {
                let names: Vec<String> = kind.options().iter().map(|name| format!("`{name}`")).collect();
                return Err(meta.error(format!("`#[{}]` takes {}", kind.attribute(), names.join(", "))));
            }
            if [LATEST, OLDEST, OF_MANY].contains(&option.as_str()) {
                if parsed.of_many.is_some() {
                    return Err(meta.error(format!(
                        "`{LATEST}`, `{OLDEST}`, and `{OF_MANY}` each pick the row this relation holds; give one"
                    )));
                }
                parsed.of_many = Some(of_many(&option, &meta)?);
                return Ok(());
            }
            if option == FILTER {
                if parsed.filter.is_some() {
                    return Err(meta.error(format!(
                        "`{FILTER}` is given twice; join the conditions with `&`, as in `filter = a & b`"
                    )));
                }
                parsed.filter = Some(meta.value()?.parse()?);
                return Ok(());
            }
            if parsed.options.iter().any(|(existing, _)| *existing == option) {
                return Err(meta.error(format!("`{option}` is given twice")));
            }
            parsed.options.push((option, meta.value()?.parse()?));
            Ok(())
        })?;
        if parsed.paths.len() < kind.paths() {
            return Err(missing());
        }

        Ok(parsed)
    }
}

/// A `latest_of_many` or `oldest_of_many` option, alone or with ` = Order::created_at`, or an
/// `of_many(Order::price, max)` option.
fn of_many(option: &str, meta: &syn::meta::ParseNestedMeta<'_>) -> syn::Result<OfMany> {
    if option != OF_MANY {
        let column = if meta.input.peek(Token![=]) {
            Some(meta.value()?.parse()?)
        } else {
            None
        };
        return Ok(OfMany {
            max: option == LATEST,
            column,
        });
    }
    let usage = "`of_many` takes a column of the related model and `max` or `min`, as in `of_many(Order::price, max)`";
    if !meta.input.peek(syn::token::Paren) {
        return Err(meta.error(usage));
    }
    let content;
    syn::parenthesized!(content in meta.input);
    let column: syn::Path = content.parse()?;
    content.parse::<Token![,]>()?;
    let aggregate: Ident = content.parse()?;
    let max = match aggregate.to_string().as_str() {
        "max" => true,
        "min" => false,
        _ => return Err(syn::Error::new_spanned(aggregate, usage)),
    };
    if !content.is_empty() {
        return Err(content.error(usage));
    }

    Ok(OfMany {
        max,
        column: Some(column),
    })
}

/// Fail for `#[serde(rename)]`, which serde ignores on the flattened field that holds a relation.
fn reject_rename(field: &Field, name: &str) -> syn::Result<()> {
    for attr in field.attrs.iter().filter(|attr| attr.path().is_ident("serde")) {
        let metas = attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?;
        if metas.iter().any(|meta| meta.path().is_ident("rename")) {
            return Err(syn::Error::new_spanned(
                attr,
                format!(
                    "a relation serializes as the entries `{name}` and `{name}_count` of the model's map, so \
                     `#[serde(rename)]` can't rename it: rename the field, or the model's keys with \
                     `#[serde(rename_all = \"..\")]`"
                ),
            ));
        }
    }
    Ok(())
}

/// The related model of a relation field's type, its name, and whether the relation can be empty.
fn related(ty: &Type, kind: Kind) -> syn::Result<(TokenStream, String, bool)> {
    let wrong = || {
        let expected = match kind {
            Kind::BelongsTo | Kind::HasOne | Kind::MorphOne | Kind::HasOneThrough => {
                format!("`{0}<Model>` or `{0}<Option<Model>>`", kind.field_type())
            }
            Kind::MorphTo => format!("`{0}<MorphEnum>` or `{0}<Option<MorphEnum>>`", kind.field_type()),
            Kind::HasMany | Kind::MorphMany | Kind::HasManyThrough => format!("`{}<Model>`", kind.field_type()),
            Kind::BelongsToMany | Kind::MorphToMany | Kind::MorphedByMany => {
                format!("`{0}<Model>` or `{0}<Model, JoinRow>`", kind.field_type())
            }
        };
        syn::Error::new_spanned(ty, format!("a `#[{}]` field's type is {expected}", kind.attribute()))
    };
    let inner = syntax::type_argument(ty, kind.field_type()).ok_or_else(wrong)?;
    let (related, optional) = match syntax::option_inner(inner) {
        Some(_) if matches!(kind, Kind::HasMany | Kind::MorphMany | Kind::HasManyThrough) || kind.is_many_to_many() => {
            return Err(wrong());
        }
        Some(related) => (related, true),
        None => (inner, false),
    };
    let Type::Path(path) = related else { return Err(wrong()) };
    let name = path
        .path
        .segments
        .last()
        .map(|segment| segment.ident.to_string())
        .unwrap_or_default();

    Ok((related.to_token_stream(), name, optional))
}

/// The second type argument of a `#[belongs_to_many]` field's type, its join row.
fn join_row(ty: &Type, kind: Kind) -> syn::Result<Option<TokenStream>> {
    let Type::Path(path) = ty else { return Ok(None) };
    let Some(segment) = path.path.segments.last() else {
        return Ok(None);
    };
    let syn::PathArguments::AngleBracketed(arguments) = &segment.arguments else {
        return Ok(None);
    };
    let Some(argument) = arguments.args.iter().nth(1) else {
        return Ok(None);
    };
    match (kind, argument) {
        (kind, syn::GenericArgument::Type(join)) if kind.is_many_to_many() => Ok(Some(join.to_token_stream())),
        _ => Err(syn::Error::new_spanned(
            argument,
            format!(
                "only a many-to-many field takes a second type parameter, its join row; a `#[{}]` field's type is `{}<Model>`",
                kind.attribute(),
                kind.field_type()
            ),
        )),
    }
}
