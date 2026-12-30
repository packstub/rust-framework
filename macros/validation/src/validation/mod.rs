use proc_macro2::TokenStream;
use quote::{format_ident, quote, quote_spanned};
use syn::parse::ParseStream;
use syn::spanned::Spanned;
use syn::{Data, DeriveInput, Fields, Type};

use crate::syntax::{option_inner, serde_default, sometimes_inner, type_argument};
use builtins::field_method_ident;
use entries::{Children, Entry, ItemSettings, ParsedRules, Scope, Target};
use names::{input_name, names};
use settings::{Settings, settings};

mod builtins;
mod entries;
mod names;
mod settings;
#[cfg(test)]
mod tests;

pub(crate) fn expand(mut input: DeriveInput) -> syn::Result<TokenStream> {
    if let Some(attr) = input.attrs.iter().find(|attr| attr.path().is_ident("transform")) {
        return Err(syn::Error::new_spanned(
            attr,
            "`#[transform(..)]` goes on individual fields, not the struct",
        ));
    }
    let Settings { form, authorize, rules } = settings(&input.attrs)?;
    let container = names(&input.attrs)?;
    let Data::Struct(syn::DataStruct {
        fields: Fields::Named(fields),
        ..
    }) = &input.data
    else {
        return Err(syn::Error::new_spanned(
            &input,
            "`Validate` requires a struct with named fields",
        ));
    };
    // Every input field's serde names and field navigator method, collected first so rules may...
    // reference sibling fields by Rust name and step into nested structs at compile time...
    let mut parsed_fields = Vec::with_capacity(fields.named.len());
    let mut rust_names = Vec::new();
    let mut field_methods = Vec::new();
    for field in &fields.named {
        let field_names = names(&field.attrs)?;
        let field_name = if field_names.skip {
            String::new()
        } else {
            let ident = field.ident.as_ref().expect("named field");
            let original = ident.to_string().trim_start_matches("r#").to_owned();
            let field_name = input_name(&original, &field_names, &container)?;
            let field_ty = &field.ty;
            let method = field_method_ident(ident)?;
            field_methods.push(quote! {
                pub fn #method(
                    self,
                    __laravel_path: &mut ::laravel::validation::__private::FieldPath,
                ) -> ::laravel::validation::__private::FieldNav<#field_ty> {
                    __laravel_path.push(#field_name);
                    ::laravel::validation::__private::FieldNav::NEW
                }
            });
            rust_names.push(original);
            field_name
        };
        parsed_fields.push((field, field_names, field_name));
    }
    let name = &input.ident;
    let fields_ident = format_ident!("{name}Fields");

    let mut declarations = Vec::new();
    let mut projections = Vec::new();
    let mut transforms = Vec::new();
    let mut detects_children = false;
    for (field, field_names, field_name) in parsed_fields {
        let field_transform = parse_transform(&field.attrs)?;
        let sometimes_field = sometimes_inner(&field.ty);
        let (nullable, ty) = optional(sometimes_field.unwrap_or(&field.ty));
        let collection = collection_item(ty);
        let item = collection.map(|(_, item)| optional(item));
        let target = Target {
            scope: Scope::Field,
            field,
            ty,
            fields: &rust_names,
        };
        let mut entries = Vec::new();
        for attr in field.attrs.iter().filter(|attr| attr.path().is_ident("validate")) {
            if matches!(&attr.meta, syn::Meta::Path(_)) {
                let children = if item.is_some() {
                    Children::Each(ItemSettings::default())
                } else {
                    Children::Nested
                };
                entries.push(Entry::Children(attr.path().span(), children));
            } else {
                entries.extend(attr.parse_args_with(|input: ParseStream<'_>| Entry::parse_list(input, target))?);
            }
        }
        let parsed = ParsedRules::new(entries)?;
        if field_names.skip {
            if !parsed.is_empty() {
                return Err(syn::Error::new_spanned(
                    field,
                    "a skipped input field cannot have validation rules",
                ));
            }
            if field_transform.is_some() {
                return Err(syn::Error::new_spanned(
                    field,
                    "a skipped input field cannot have a transform",
                ));
            }
            continue;
        }
        let ident = field.ident.as_ref().expect("named field");
        if field_name.contains('.') || field_names.aliases.iter().any(|alias| alias.contains('.')) {
            return Err(syn::Error::new_spanned(
                field,
                "`Validate` doesn't support literal dotted input names",
            ));
        }
        if let Some(lookup) = ["unique", "exists"]
            .into_iter()
            .find(|rule| parsed.builtins.contains(*rule))
            && collection_item(option_inner(ty).unwrap_or(ty)).is_some()
        {
            return Err(syn::Error::new_spanned(
                field,
                format!("`{lookup}` checks one value; check each entry of a list or map with `each({lookup}(..))`"),
            ));
        }
        let presentation = parsed.presentation(&field_name);
        let rules = parsed.rule_list(ty);
        let nullable_decl = nullable.then(|| quote!(.nullable(#field_name)));
        let sometimes_decl = sometimes_field.is_some().then(|| quote!(.sometimes(#field_name)));
        let aliases = &field_names.aliases;
        let collection_decl = match collection {
            Some((true, _)) => quote!(.keyed(#field_name)),
            Some((false, _)) => quote!(.__list(#field_name)),
            None => TokenStream::new(),
        };
        let field_rules = quote!(
            rules.field(#field_name, #rules) #nullable_decl #sometimes_decl
                #(.alias(#field_name, #aliases))* #collection_decl
        );
        let nullable_items = item
            .is_some_and(|(nullable_item, _)| nullable_item)
            .then(|| quote!(.nullable_items(#field_name)));

        let full_ty = &field.ty;
        let is_sometimes = sometimes_field.is_some();
        let is_option = nullable && !is_sometimes;
        let field_generic = depends_on_type_generics(ty, &input.generics);

        let validate_trait = quote!(::laravel::validation::Validate);
        let project_confirm = match (parsed.children, item) {
            (None, _) if !field_generic => {
                detects_children = true;
                let children = quote!(::laravel::validation::__private::Children);
                declarations.push(quote!(
                    let rules = #field_rules #presentation;
                    let rules = (&#children::<#ty>::NEW).schema(rules, #field_name);
                ));
                true
            }
            // Generic fields require `Validate` directly so they can never silently skip child rules or aliases...
            (None | Some(Children::Nested), _) => {
                add_trait_bound(ty, &input.ident, &mut input.generics, &validate_trait);
                declarations.push(quote!(let rules = #field_rules .nested::<#ty>(#field_name) #presentation;));
                !field_generic
            }
            (Some(Children::Each(item_settings)), Some((_, item))) => {
                let item_presentation = item_settings.presentation(&field_name);
                add_trait_bound(item, &input.ident, &mut input.generics, &validate_trait);
                add_trait_bound(ty, &input.ident, &mut input.generics, &validate_trait);
                declarations.push(quote!(
                    let rules = #field_rules .each::<#item>(#field_name) #item_presentation #nullable_items #presentation;
                ));
                !field_generic
            }
            (Some(Children::Values(entries, item_settings)), Some((_, item))) => {
                let entries = ParsedRules::new(entries)?;
                let item_presentation = item_settings.presentation(&field_name);
                let item_rules = entries.rule_list(item);
                let item_generic = depends_on_type_generics(item, &input.generics);
                let item_schema = if item_generic {
                    add_trait_bound(item, &input.ident, &mut input.generics, &validate_trait);
                    add_trait_bound(ty, &input.ident, &mut input.generics, &validate_trait);
                    quote!(let rules = rules.each::<#item>(#field_name);)
                } else {
                    detects_children = true;
                    let children = quote!(::laravel::validation::__private::Children);
                    quote!(let rules = (&#children::<#item>::NEW).each_schema(rules, #field_name);)
                };
                declarations.push(quote! {
                    let rules = #field_rules .each_value(#field_name, #item_rules) #item_presentation
                        #nullable_items #presentation;
                    #item_schema
                });
                if !item_generic && field_generic {
                    add_trait_bound(
                        full_ty,
                        &input.ident,
                        &mut input.generics,
                        &quote!(::laravel::validation::__private::Project),
                    );
                }
                !item_generic && !field_generic
            }
            (Some(Children::Each(_) | Children::Values(_, _)), None) => unreachable!("`each` parses only on a list"),
        };

        let field_ctx = if let Some(transform) = &field_transform {
            add_trait_bound(
                full_ty,
                &input.ident,
                &mut input.generics,
                &quote!(::laravel::validation::__private::TransformText),
            );
            transforms.push(quote_spanned! {full_ty.span()=>
                ::laravel::validation::__private::TransformText::transform_text(
                    &mut self.#ident,
                    #transform,
                );
            });
            quote!(&__laravel_ctx.with_transform(::core::option::Option::Some(#transform)))
        } else {
            transforms.push(quote_spanned! {ty.span()=>
                if <#full_ty as ::laravel::validation::__private::Project>::HAS_TRANSFORM {
                    ::laravel::validation::__private::Project::transform(&mut self.#ident);
                }
            });
            quote!(__laravel_ctx)
        };

        // Spanned on the field's type, so a type that can't be a form field reports there...
        let project = quote_spanned! {ty.span()=>
            ::laravel::validation::__private::Project::project(
                &self.#ident,
                __laravel_raw,
                #field_ctx,
            )
        };
        let confirm_expr = if project_confirm {
            let confirm = match field_transform {
                Some(transform) => quote_spanned! {full_ty.span()=>
                    ::laravel::validation::__private::project_confirm_transformed(&self.#ident, #transform)
                },
                None => quote_spanned! {ty.span()=>
                    ::laravel::validation::__private::project_confirm(&self.#ident)
                },
            };
            quote! {
                if __laravel_ctx.has_confirmed() {
                    #confirm
                } else {
                    ::core::option::Option::None
                }
            }
        } else {
            quote!(::core::option::Option::None)
        };

        projections.push(quote! {
            {
                let __laravel_raw = ::laravel::validation::__private::submitted_field_raw(
                    __laravel_object,
                    &[#field_name #(, #aliases)*],
                );
                let __laravel_val = #project;
                let __laravel_confirm = #confirm_expr;
                __laravel_builder.field(
                    #field_name,
                    __laravel_val,
                    #is_sometimes,
                    #is_option,
                    __laravel_confirm,
                );
            }
        });
    }

    // Emit `ValidateFields` after collecting bounds so generic fields share the exact `Validate` bounds...
    let fields_impl = {
        let (fields_impl_generics, fields_ty_generics, fields_where_clause) = input.generics.split_for_impl();
        quote! {
            const _: () = {
                #[allow(dead_code, non_camel_case_types, private_interfaces)]
                pub struct #fields_ident #fields_impl_generics (
                    ::core::marker::PhantomData<fn() -> #name #fields_ty_generics>,
                ) #fields_where_clause;

                #[allow(private_interfaces)]
                impl #fields_impl_generics ::core::fmt::Debug for #fields_ident #fields_ty_generics #fields_where_clause {
                    fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                        f.write_str(::core::stringify!(#fields_ident))
                    }
                }

                #[allow(
                    dead_code,
                    non_snake_case,
                    private_interfaces,
                    clippy::unused_self,
                    clippy::wrong_self_convention
                )]
                impl #fields_impl_generics #fields_ident #fields_ty_generics #fields_where_clause {
                    #(#field_methods)*
                }

                #[allow(private_interfaces)]
                impl #fields_impl_generics ::laravel::validation::__private::ValidateFields for #name #fields_ty_generics #fields_where_clause {
                    type Fields = #fields_ident #fields_ty_generics;

                    fn fields() -> Self::Fields {
                        #fields_ident(::core::marker::PhantomData)
                    }
                }
            };
        }
    };
    let detection = detects_children.then(|| {
        quote!(
            use ::laravel::validation::__private::{ValidatedChildren as _, UnvalidatedChildren as _};
        )
    });
    let field_count = projections.len();
    let project_body = quote! {
        let mut __laravel_builder = ::laravel::validation::__private::DecodedStructBuilder::new(
            <Self as ::laravel::validation::Validate>::declared_rules,
            #field_count,
        );
        #(#projections)*
        __laravel_builder.finish()
    };
    let has_transform = !transforms.is_empty();
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
    let authorize = authorize.map(|authorize| authorize.implementation(&input, rules));
    Ok(quote! {
        impl #impl_generics ::laravel::validation::Validate for #name #ty_generics #where_clause {
            fn declared_rules() -> ::laravel::validation::Rules {
                #detection
                let rules = ::laravel::validation::Rules::new();
                #(#declarations)*
                rules
            }

            #form

            fn __project_root<'__laravel_a>(
                &'__laravel_a self,
                __laravel_input: &'__laravel_a ::laravel::validation::InputObject,
                __laravel_ctx: &::laravel::validation::__private::ProjectContext,
            ) -> ::laravel::validation::__private::Decoded<'__laravel_a> {
                let __laravel_object = ::core::option::Option::Some(__laravel_input);
                #project_body
            }
        }

        impl #impl_generics ::laravel::validation::__private::Project for #name #ty_generics #where_clause {
            const HAS_TRANSFORM: bool = #has_transform;

            fn project<'__laravel_a>(
                &'__laravel_a self,
                __laravel_raw: ::core::option::Option<&'__laravel_a ::laravel::validation::InputValue>,
                __laravel_ctx: &::laravel::validation::__private::ProjectContext,
            ) -> ::laravel::validation::__private::Decoded<'__laravel_a> {
                let __laravel_object = __laravel_raw.and_then(::laravel::validation::InputValue::as_object);
                #project_body
            }

            fn transform(&mut self) {
                #(#transforms)*
            }
        }

        #fields_impl

        #authorize
    })
}

pub(crate) fn expand_query(mut input: DeriveInput) -> syn::Result<TokenStream> {
    let Settings { form, authorize, .. } = settings(&input.attrs)?;
    if form.is_some() || authorize.is_some() {
        return Err(syn::Error::new_spanned(
            &input.ident,
            "query structs don't use form authorization or form names",
        ));
    }
    let container = names(&input.attrs)?;
    let Data::Struct(syn::DataStruct {
        fields: Fields::Named(fields),
        ..
    }) = &input.data
    else {
        return Err(syn::Error::new_spanned(
            &input,
            "`#[laravel::query]` requires a struct with named fields",
        ));
    };

    let lenient = if serde_default(&input.attrs) {
        quote!(::laravel::validation::__private::Lenient::All)
    } else {
        let mut lenient_fields = Vec::new();
        for field in &fields.named {
            let field_names = names(&field.attrs)?;
            if field_names.skip {
                continue;
            }
            let has_fallback = option_inner(&field.ty).is_some()
                || sometimes_inner(&field.ty).is_some()
                || serde_default(&field.attrs);
            if !has_fallback {
                continue;
            }
            let original = field.ident.as_ref().expect("named field").to_string();
            lenient_fields.push(input_name(original.trim_start_matches("r#"), &field_names, &container)?);
        }
        quote!(::laravel::validation::__private::Lenient::Fields(&[#(#lenient_fields),*]))
    };

    let name = &input.ident;
    if input.generics.type_params().next().is_some() {
        input
            .generics
            .make_where_clause()
            .predicates
            .push(syn::parse_quote!(Self: ::laravel::validation::Validate));
    }
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
    Ok(quote! {
        impl #impl_generics ::laravel::http::QueryInput for #name #ty_generics #where_clause {
            fn __lenient() -> ::laravel::validation::__private::Lenient {
                #lenient
            }
        }
    })
}

fn cow_inner(ty: &Type) -> Option<&Type> {
    let Type::Path(path) = ty else { return None };
    let segment = path.path.segments.last()?;
    if segment.ident != "Cow" {
        return None;
    }
    let syn::PathArguments::AngleBracketed(arguments) = &segment.arguments else {
        return None;
    };
    arguments.args.iter().find_map(|arg| match arg {
        syn::GenericArgument::Type(inner) => Some(inner),
        _ => None,
    })
}

fn add_trait_bound(ty: &Type, name: &syn::Ident, generics: &mut syn::Generics, trait_path: &TokenStream) {
    if depends_on_type_generics(ty, generics)
        && !contains(quote!(#ty), name)
        && !contains(quote!(#ty), &syn::Ident::new("Self", proc_macro2::Span::call_site()))
    {
        generics
            .make_where_clause()
            .predicates
            .push(syn::parse_quote!(#ty: #trait_path));
    }
}

fn parse_transform(attrs: &[syn::Attribute]) -> syn::Result<Option<TokenStream>> {
    let mut found = None;
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("transform")) {
        if found.is_some() {
            return Err(syn::Error::new_spanned(
                attr,
                "duplicate `#[transform(..)]` attribute; choose either `lowercase` or `uppercase`",
            ));
        }
        let syn::Meta::List(list) = &attr.meta else {
            return Err(syn::Error::new_spanned(
                attr,
                "use `#[transform(lowercase)]` or `#[transform(uppercase)]`",
            ));
        };
        let ident = list.parse_args_with(|input: ParseStream<'_>| {
            let ident: syn::Ident = input.parse().map_err(|_| {
                syn::Error::new(
                    input.span(),
                    "use `#[transform(lowercase)]` or `#[transform(uppercase)]`",
                )
            })?;
            if !input.is_empty() {
                return Err(syn::Error::new(
                    input.span(),
                    "use either `#[transform(lowercase)]` or `#[transform(uppercase)]`, not multiple transforms",
                ));
            }
            Ok(ident)
        })?;
        found = Some(match ident.to_string().as_str() {
            "lowercase" => quote!(::laravel::validation::__private::TextTransform::Lowercase),
            "uppercase" => quote!(::laravel::validation::__private::TextTransform::Uppercase),
            other => {
                return Err(syn::Error::new_spanned(
                    ident,
                    format!("unknown transform `{other}`; use `lowercase` or `uppercase`"),
                ));
            }
        });
    }
    Ok(found)
}

fn contains(tokens: TokenStream, ident: &syn::Ident) -> bool {
    tokens.into_iter().any(|token| match token {
        proc_macro2::TokenTree::Ident(value) => value == *ident,
        proc_macro2::TokenTree::Group(group) => contains(group.stream(), ident),
        _ => false,
    })
}

fn depends_on_type_generics(ty: &Type, generics: &syn::Generics) -> bool {
    generics.params.iter().any(|parameter| match parameter {
        syn::GenericParam::Type(parameter) => contains(quote!(#ty), &parameter.ident),
        syn::GenericParam::Const(_) | syn::GenericParam::Lifetime(_) => false,
    })
}

/// The item type of a list, set, array, or map field, such as `Line` in `Vec<Line>`, `[Line; 2]`,
/// or `BTreeMap<String, Line>`, and whether the field is a map, whose item rules check the value
/// under every key.
pub(super) fn collection_item(ty: &Type) -> Option<(bool, &Type)> {
    if let Type::Array(array) = ty {
        return Some((false, &array.elem));
    }
    for wrapper in ["Box", "Arc", "Rc"] {
        if let Some(Type::Slice(slice)) = type_argument(ty, wrapper) {
            return Some((false, &slice.elem));
        }
    }
    if let Some(Type::Slice(slice)) = cow_inner(ty) {
        return Some((false, &slice.elem));
    }
    for list in [
        "Vec",
        "VecDeque",
        "LinkedList",
        "HashSet",
        "BTreeSet",
        "IndexSet",
        "BinaryHeap",
    ] {
        if let Some(item) = type_argument(ty, list) {
            return Some((false, item));
        }
    }
    let syn::Type::Path(path) = ty else { return None };
    let segment = path.path.segments.last()?;
    if !["HashMap", "BTreeMap", "IndexMap"]
        .iter()
        .any(|map| segment.ident == map)
    {
        return None;
    }
    let syn::PathArguments::AngleBracketed(arguments) = &segment.arguments else {
        return None;
    };
    match arguments.args.iter().nth(1)? {
        syn::GenericArgument::Type(value) => Some((true, value)),
        _ => None,
    }
}

/// Whether the type is an `Option`, and the type it holds.
fn optional(ty: &Type) -> (bool, &Type) {
    option_inner(ty).map_or((false, ty), |inner| (true, inner))
}
