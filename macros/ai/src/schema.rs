use proc_macro2::{Span, TokenStream};
use quote::quote;
use syn::meta::ParseNestedMeta;
use syn::spanned::Spanned;
use syn::{Attribute, Data, DeriveInput, Expr, ExprLit, Fields, GenericArgument, Lit, PathArguments, Type, Variant};

pub(crate) fn expand(input: DeriveInput) -> syn::Result<TokenStream> {
    let ident = &input.ident;
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
    let container_serde = parse_container_serde(&input.attrs)?;
    let type_doc = doc_comment(&input.attrs);

    let (schema_body, validate_body) = match &input.data {
        Data::Struct(data) => expand_struct(&data.fields, &container_serde, type_doc.as_deref())?,
        Data::Enum(data) => expand_enum(&data.variants, &container_serde, type_doc.as_deref())?,
        Data::Union(data) => {
            return Err(syn::Error::new(
                data.union_token.span(),
                "`#[derive(Schema)]` doesn't support unions",
            ));
        }
    };

    Ok(quote! {
        impl #impl_generics ::laravel::ai::Schema for #ident #ty_generics #where_clause {
            fn schema() -> ::serde_json::Value {
                #schema_body
            }

            fn validate(&self) -> ::std::result::Result<(), ::std::vec::Vec<::std::string::String>> {
                #validate_body
            }
        }
    })
}

fn expand_struct(
    fields: &Fields,
    container_serde: &ContainerSerde,
    type_doc: Option<&str>,
) -> syn::Result<(TokenStream, TokenStream)> {
    match fields {
        Fields::Named(named) => {
            let mut prop_inserts = Vec::new();
            let mut required_inserts = Vec::new();
            let mut validate_checks = Vec::new();

            for field in &named.named {
                let field_serde = parse_field_serde(&field.attrs)?;
                if field_serde.skip {
                    continue;
                }

                let field_ident = field.ident.as_ref().expect("named field");
                let raw_name = field_ident.to_string();
                let raw_name = raw_name.strip_prefix("r#").unwrap_or(&raw_name);
                let json_name = field_serde
                    .rename
                    .unwrap_or_else(|| apply_rename_all(raw_name, container_serde.rename_all.as_deref()));

                let field_doc = doc_comment(&field.attrs);
                let rules = parse_validate_rules(&field.attrs)?;
                let (is_option, inner_ty) = unwrap_option(&field.ty);

                let schema_expr = schema_for_type(inner_ty, field_doc.as_deref(), &rules);
                prop_inserts.push(quote! {
                    properties.insert(::std::string::String::from(#json_name), #schema_expr);
                });

                if !is_option && !field_serde.default {
                    required_inserts.push(quote! {
                        required.push(::serde_json::Value::String(::std::string::String::from(#json_name)));
                    });
                }

                let field_validate = validate_field_expr(quote! { &self.#field_ident }, &json_name, is_option, &rules);
                validate_checks.push(field_validate);
            }

            let desc_insert = type_doc.map(|doc| {
                quote! {
                    object.insert(
                        ::std::string::String::from("description"),
                        ::serde_json::Value::String(::std::string::String::from(#doc)),
                    );
                }
            });

            let schema_body = quote! {
                let mut properties = ::serde_json::Map::new();
                let mut required = ::std::vec::Vec::new();
                #(#prop_inserts)*
                #(#required_inserts)*

                let mut object = ::serde_json::Map::new();
                object.insert(::std::string::String::from("type"), ::serde_json::Value::String(::std::string::String::from("object")));
                #desc_insert
                object.insert(::std::string::String::from("properties"), ::serde_json::Value::Object(properties));
                object.insert(::std::string::String::from("required"), ::serde_json::Value::Array(required));
                object.insert(::std::string::String::from("additionalProperties"), ::serde_json::Value::Bool(false));
                ::serde_json::Value::Object(object)
            };

            let validate_body = quote! {
                let mut errors = ::std::vec::Vec::new();
                #(#validate_checks)*
                if errors.is_empty() {
                    ::std::result::Result::Ok(())
                } else {
                    ::std::result::Result::Err(errors)
                }
            };

            Ok((schema_body, validate_body))
        }
        Fields::Unnamed(unnamed) if unnamed.unnamed.len() == 1 => {
            let field = &unnamed.unnamed[0];
            let rules = parse_validate_rules(&field.attrs)?;
            let (is_option, inner_ty) = unwrap_option(&field.ty);
            let schema_body = schema_for_type(inner_ty, type_doc, &rules);
            let check = validate_field_expr(quote! { &self.0 }, "value", is_option, &rules);
            let validate_body = quote! {
                let mut errors = ::std::vec::Vec::new();
                #check
                if errors.is_empty() {
                    ::std::result::Result::Ok(())
                } else {
                    ::std::result::Result::Err(errors)
                }
            };
            Ok((schema_body, validate_body))
        }
        Fields::Unnamed(unnamed) => Err(syn::Error::new(
            unnamed.span(),
            "`#[derive(Schema)]` supports named structs and single-field tuple structs",
        )),
        Fields::Unit => {
            let desc_insert = type_doc.map(|doc| {
                quote! {
                    object.insert(
                        ::std::string::String::from("description"),
                        ::serde_json::Value::String(::std::string::String::from(#doc)),
                    );
                }
            });
            let schema_body = quote! {
                let mut object = ::serde_json::Map::new();
                object.insert(::std::string::String::from("type"), ::serde_json::Value::String(::std::string::String::from("null")));
                #desc_insert
                ::serde_json::Value::Object(object)
            };
            Ok((schema_body, quote! { ::std::result::Result::Ok(()) }))
        }
    }
}

fn expand_enum(
    variants: &syn::punctuated::Punctuated<Variant, syn::token::Comma>,
    container_serde: &ContainerSerde,
    type_doc: Option<&str>,
) -> syn::Result<(TokenStream, TokenStream)> {
    let all_unit = variants.iter().all(|variant| matches!(variant.fields, Fields::Unit));

    if all_unit {
        let mut values = Vec::new();
        for variant in variants {
            let v_serde = parse_field_serde(&variant.attrs)?;
            if v_serde.skip {
                continue;
            }
            let raw = variant.ident.to_string();
            let raw = raw.strip_prefix("r#").unwrap_or(&raw);
            let name = v_serde
                .rename
                .unwrap_or_else(|| apply_rename_all(raw, container_serde.rename_all.as_deref()));
            values.push(quote! { ::serde_json::Value::String(::std::string::String::from(#name)) });
        }

        let desc_insert = type_doc.map(|doc| {
            quote! {
                object.insert(
                    ::std::string::String::from("description"),
                    ::serde_json::Value::String(::std::string::String::from(#doc)),
                );
            }
        });

        let schema_body = quote! {
            let mut object = ::serde_json::Map::new();
            object.insert(::std::string::String::from("type"), ::serde_json::Value::String(::std::string::String::from("string")));
            #desc_insert
            object.insert(::std::string::String::from("enum"), ::serde_json::Value::Array(::std::vec![#(#values),*]));
            ::serde_json::Value::Object(object)
        };

        return Ok((schema_body, quote! { ::std::result::Result::Ok(()) }));
    }

    let mut branches = Vec::new();
    let mut validate_arms = Vec::new();

    for variant in variants {
        let v_serde = parse_field_serde(&variant.attrs)?;
        if v_serde.skip {
            continue;
        }
        let v_ident = &variant.ident;
        let raw = v_ident.to_string();
        let raw = raw.strip_prefix("r#").unwrap_or(&raw);
        let v_name = v_serde
            .rename
            .unwrap_or_else(|| apply_rename_all(raw, container_serde.rename_all.as_deref()));
        let v_doc = doc_comment(&variant.attrs);
        let v_desc = v_doc.as_deref().map(|doc| {
            quote! {
                branch.insert(
                    ::std::string::String::from("description"),
                    ::serde_json::Value::String(::std::string::String::from(#doc)),
                );
            }
        });

        match &variant.fields {
            Fields::Unit => {
                branches.push(quote! {
                    {
                        let mut branch = ::serde_json::Map::new();
                        branch.insert(::std::string::String::from("type"), ::serde_json::Value::String(::std::string::String::from("string")));
                        branch.insert(::std::string::String::from("const"), ::serde_json::Value::String(::std::string::String::from(#v_name)));
                        #v_desc
                        ::serde_json::Value::Object(branch)
                    }
                });
                validate_arms.push(quote! { Self::#v_ident => {} });
            }
            Fields::Named(named) => {
                let mut prop_inserts = Vec::new();
                let mut required_inserts = Vec::new();
                let mut bindings = Vec::new();
                let mut field_checks = Vec::new();

                for field in &named.named {
                    let f_serde = parse_field_serde(&field.attrs)?;
                    let f_ident = field.ident.as_ref().expect("named field");
                    if f_serde.skip {
                        bindings.push(quote! { #f_ident: _ });
                        continue;
                    }
                    bindings.push(quote! { #f_ident });
                    let raw_f = f_ident.to_string();
                    let raw_f = raw_f.strip_prefix("r#").unwrap_or(&raw_f);
                    let f_name = f_serde.rename.unwrap_or_else(|| raw_f.to_owned());
                    let f_doc = doc_comment(&field.attrs);
                    let rules = parse_validate_rules(&field.attrs)?;
                    let (is_option, inner_ty) = unwrap_option(&field.ty);

                    let f_schema = schema_for_type(inner_ty, f_doc.as_deref(), &rules);
                    prop_inserts.push(quote! {
                        inner_props.insert(::std::string::String::from(#f_name), #f_schema);
                    });
                    if !is_option && !f_serde.default {
                        required_inserts.push(quote! {
                            inner_req.push(::serde_json::Value::String(::std::string::String::from(#f_name)));
                        });
                    }
                    let path = format!("{v_name}.{f_name}");
                    field_checks.push(validate_field_expr(quote! { #f_ident }, &path, is_option, &rules));
                }

                branches.push(quote! {
                    {
                        let mut inner_props = ::serde_json::Map::new();
                        let mut inner_req = ::std::vec::Vec::new();
                        #(#prop_inserts)*
                        #(#required_inserts)*

                        let mut inner = ::serde_json::Map::new();
                        inner.insert(::std::string::String::from("type"), ::serde_json::Value::String(::std::string::String::from("object")));
                        inner.insert(::std::string::String::from("properties"), ::serde_json::Value::Object(inner_props));
                        inner.insert(::std::string::String::from("required"), ::serde_json::Value::Array(inner_req));
                        inner.insert(::std::string::String::from("additionalProperties"), ::serde_json::Value::Bool(false));

                        let mut outer_props = ::serde_json::Map::new();
                        outer_props.insert(::std::string::String::from(#v_name), ::serde_json::Value::Object(inner));

                        let mut branch = ::serde_json::Map::new();
                        branch.insert(::std::string::String::from("type"), ::serde_json::Value::String(::std::string::String::from("object")));
                        #v_desc
                        branch.insert(::std::string::String::from("properties"), ::serde_json::Value::Object(outer_props));
                        branch.insert(::std::string::String::from("required"), ::serde_json::Value::Array(::std::vec![
                            ::serde_json::Value::String(::std::string::String::from(#v_name))
                        ]));
                        branch.insert(::std::string::String::from("additionalProperties"), ::serde_json::Value::Bool(false));
                        ::serde_json::Value::Object(branch)
                    }
                });

                validate_arms.push(quote! {
                    Self::#v_ident { #(#bindings),* } => {
                        #(#field_checks)*
                    }
                });
            }
            Fields::Unnamed(unnamed) if unnamed.unnamed.len() == 1 => {
                let field = &unnamed.unnamed[0];
                let rules = parse_validate_rules(&field.attrs)?;
                let (is_option, inner_ty) = unwrap_option(&field.ty);
                let inner_schema = schema_for_type(inner_ty, None, &rules);
                let check = validate_field_expr(quote! { value }, &v_name, is_option, &rules);

                branches.push(quote! {
                    {
                        let mut outer_props = ::serde_json::Map::new();
                        outer_props.insert(::std::string::String::from(#v_name), #inner_schema);

                        let mut branch = ::serde_json::Map::new();
                        branch.insert(::std::string::String::from("type"), ::serde_json::Value::String(::std::string::String::from("object")));
                        #v_desc
                        branch.insert(::std::string::String::from("properties"), ::serde_json::Value::Object(outer_props));
                        branch.insert(::std::string::String::from("required"), ::serde_json::Value::Array(::std::vec![
                            ::serde_json::Value::String(::std::string::String::from(#v_name))
                        ]));
                        branch.insert(::std::string::String::from("additionalProperties"), ::serde_json::Value::Bool(false));
                        ::serde_json::Value::Object(branch)
                    }
                });

                validate_arms.push(quote! {
                    Self::#v_ident(value) => {
                        #check
                    }
                });
            }
            Fields::Unnamed(unnamed) => {
                return Err(syn::Error::new(
                    unnamed.span(),
                    "`#[derive(Schema)]` supports unit, named, and single-field tuple enum variants",
                ));
            }
        }
    }

    let desc_insert = type_doc.map(|doc| {
        quote! {
            object.insert(
                ::std::string::String::from("description"),
                ::serde_json::Value::String(::std::string::String::from(#doc)),
            );
        }
    });

    let schema_body = quote! {
        let mut object = ::serde_json::Map::new();
        #desc_insert
        object.insert(::std::string::String::from("anyOf"), ::serde_json::Value::Array(::std::vec![#(#branches),*]));
        ::serde_json::Value::Object(object)
    };

    let validate_body = quote! {
        let mut errors = ::std::vec::Vec::new();
        match self {
            #(#validate_arms)*
        }
        if errors.is_empty() {
            ::std::result::Result::Ok(())
        } else {
            ::std::result::Result::Err(errors)
        }
    };

    Ok((schema_body, validate_body))
}

pub(crate) fn doc_comment(attrs: &[Attribute]) -> Option<String> {
    let lines: Vec<String> = attrs
        .iter()
        .filter(|attr| attr.path().is_ident("doc"))
        .filter_map(|attr| match &attr.meta {
            syn::Meta::NameValue(nv) => match &nv.value {
                Expr::Lit(ExprLit { lit: Lit::Str(lit), .. }) => {
                    let s = lit.value();
                    Some(s.strip_prefix(' ').unwrap_or(&s).to_owned())
                }
                _ => None,
            },
            _ => None,
        })
        .collect();

    let joined = lines.join("\n").trim().to_owned();
    if joined.is_empty() { None } else { Some(joined) }
}

pub(crate) fn unwrap_option(ty: &Type) -> (bool, &Type) {
    if let Type::Path(path) = ty
        && path.qself.is_none()
        && let Some(segment) = path.path.segments.last()
        && segment.ident == "Option"
        && let PathArguments::AngleBracketed(args) = &segment.arguments
        && args.args.len() == 1
        && let Some(GenericArgument::Type(inner)) = args.args.first()
    {
        return (true, inner);
    }

    (false, ty)
}

#[derive(Default)]
struct ContainerSerde {
    rename_all: Option<String>,
}

#[derive(Default)]
struct FieldSerde {
    rename: Option<String>,
    default: bool,
    skip: bool,
}

fn parse_container_serde(attrs: &[Attribute]) -> syn::Result<ContainerSerde> {
    let mut parsed = ContainerSerde::default();
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("serde")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename_all") {
                let lit: syn::LitStr = meta.value()?.parse()?;
                parsed.rename_all = Some(lit.value());
                Ok(())
            } else if meta.path.is_ident("default") || meta.path.is_ident("deny_unknown_fields") {
                if meta.input.peek(syn::Token![=]) {
                    let _ = meta.value()?.parse::<Expr>()?;
                }
                Ok(())
            } else {
                Err(meta.error(
                    "`#[derive(Schema)]` only supports `#[serde(rename_all = \"..\")]`, `default`, and \
                     `deny_unknown_fields` on containers so the generated schema always matches Serde",
                ))
            }
        })?;
    }
    Ok(parsed)
}

fn parse_field_serde(attrs: &[Attribute]) -> syn::Result<FieldSerde> {
    let mut parsed = FieldSerde::default();
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("serde")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename") {
                let lit: syn::LitStr = meta.value()?.parse()?;
                parsed.rename = Some(lit.value());
                Ok(())
            } else if meta.path.is_ident("default") {
                if meta.input.peek(syn::Token![=]) {
                    let _ = meta.value()?.parse::<Expr>()?;
                }
                parsed.default = true;
                Ok(())
            } else if meta.path.is_ident("skip")
                || meta.path.is_ident("skip_serializing")
                || meta.path.is_ident("skip_deserializing")
            {
                parsed.skip = true;
                Ok(())
            } else if meta.path.is_ident("skip_serializing_if") {
                let _ = meta.value()?.parse::<Expr>()?;
                Ok(())
            } else {
                Err(meta.error(
                    "`#[derive(Schema)]` doesn't support this `#[serde(..)]` attribute; supported field \
                     attributes are `rename`, `default`, `skip`, `skip_serializing`, `skip_deserializing`, \
                     and `skip_serializing_if`",
                ))
            }
        })?;
    }
    Ok(parsed)
}

#[derive(Default)]
pub(crate) struct ValidateRules {
    pub(crate) min_value: Option<f64>,
    pub(crate) max_value: Option<f64>,
    pub(crate) min_length: Option<usize>,
    pub(crate) max_length: Option<usize>,
    pub(crate) min_items: Option<usize>,
    pub(crate) max_items: Option<usize>,
    pub(crate) pattern: Option<String>,
}

pub(crate) fn parse_validate_rules(attrs: &[Attribute]) -> syn::Result<ValidateRules> {
    let mut rules = ValidateRules::default();
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("validate")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("min_value") || meta.path.is_ident("min") {
                rules.min_value = Some(parse_number_arg(&meta)?);
            } else if meta.path.is_ident("max_value") || meta.path.is_ident("max") {
                rules.max_value = Some(parse_number_arg(&meta)?);
            } else if meta.path.is_ident("min_length") {
                rules.min_length = Some(parse_usize_arg(&meta)?);
            } else if meta.path.is_ident("max_length") {
                rules.max_length = Some(parse_usize_arg(&meta)?);
            } else if meta.path.is_ident("min_items") {
                rules.min_items = Some(parse_usize_arg(&meta)?);
            } else if meta.path.is_ident("max_items") {
                rules.max_items = Some(parse_usize_arg(&meta)?);
            } else if meta.path.is_ident("pattern") {
                rules.pattern = Some(parse_string_arg(&meta)?);
            } else {
                // Ignore validation rules that have no JSON Schema counterpart (e.g. `required`, `unique`)...
                if meta.input.peek(syn::Token![=]) {
                    let _ = meta.value()?.parse::<Expr>()?;
                } else if meta.input.peek(syn::token::Paren) {
                    let content;
                    syn::parenthesized!(content in meta.input);
                    let _: TokenStream = content.parse()?;
                }
            }
            Ok(())
        })?;
    }
    Ok(rules)
}

fn parse_number_arg(meta: &ParseNestedMeta<'_>) -> syn::Result<f64> {
    let expr: Expr = if meta.input.peek(syn::Token![=]) {
        meta.value()?.parse()?
    } else if meta.input.peek(syn::token::Paren) {
        let content;
        syn::parenthesized!(content in meta.input);
        content.parse()?
    } else {
        return Err(meta.error("expected a numeric value, such as `min_value = 1` or `min_value(1)`"));
    };

    expr_to_f64(&expr)
}

fn expr_to_f64(expr: &Expr) -> syn::Result<f64> {
    match expr {
        Expr::Lit(ExprLit { lit: Lit::Int(lit), .. }) => lit.base10_parse::<f64>(),
        Expr::Lit(ExprLit {
            lit: Lit::Float(lit), ..
        }) => lit.base10_parse::<f64>(),
        Expr::Unary(unary) if matches!(unary.op, syn::UnOp::Neg(_)) => Ok(-expr_to_f64(&unary.expr)?),
        _ => Err(syn::Error::new(expr.span(), "expected a numeric literal")),
    }
}

fn parse_usize_arg(meta: &ParseNestedMeta<'_>) -> syn::Result<usize> {
    let expr: Expr = if meta.input.peek(syn::Token![=]) {
        meta.value()?.parse()?
    } else if meta.input.peek(syn::token::Paren) {
        let content;
        syn::parenthesized!(content in meta.input);
        content.parse()?
    } else {
        return Err(meta.error("expected a non-negative integer, such as `max_length = 255` or `max_length(255)`"));
    };

    match expr {
        Expr::Lit(ExprLit { lit: Lit::Int(lit), .. }) => lit.base10_parse::<usize>(),
        _ => Err(syn::Error::new(expr.span(), "expected a non-negative integer literal")),
    }
}

fn parse_string_arg(meta: &ParseNestedMeta<'_>) -> syn::Result<String> {
    let lit: syn::LitStr = if meta.input.peek(syn::Token![=]) {
        meta.value()?.parse()?
    } else if meta.input.peek(syn::token::Paren) {
        let content;
        syn::parenthesized!(content in meta.input);
        content.parse()?
    } else {
        return Err(meta.error("expected a string literal"));
    };
    Ok(lit.value())
}

pub(crate) fn schema_for_type(ty: &Type, doc: Option<&str>, rules: &ValidateRules) -> TokenStream {
    let mut additions = Vec::new();
    if let Some(doc) = doc {
        additions.push(quote! {
            map.insert(
                ::std::string::String::from("description"),
                ::serde_json::Value::String(::std::string::String::from(#doc)),
            );
        });
    }
    if let Some(min) = rules.min_value {
        let num_expr = if min.fract() == 0.0 && min >= i64::MIN as f64 && min <= i64::MAX as f64 {
            let int = min as i64;
            quote! { ::std::option::Option::Some(::serde_json::Number::from(#int)) }
        } else {
            quote! { ::serde_json::Number::from_f64(#min) }
        };
        additions.push(quote! {
            if let ::std::option::Option::Some(n) = #num_expr {
                map.insert(::std::string::String::from("minimum"), ::serde_json::Value::Number(n));
            }
        });
    }
    if let Some(max) = rules.max_value {
        let num_expr = if max.fract() == 0.0 && max >= i64::MIN as f64 && max <= i64::MAX as f64 {
            let int = max as i64;
            quote! { ::std::option::Option::Some(::serde_json::Number::from(#int)) }
        } else {
            quote! { ::serde_json::Number::from_f64(#max) }
        };
        additions.push(quote! {
            if let ::std::option::Option::Some(n) = #num_expr {
                map.insert(::std::string::String::from("maximum"), ::serde_json::Value::Number(n));
            }
        });
    }
    if let Some(min) = rules.min_length {
        additions.push(quote! {
            map.insert(::std::string::String::from("minLength"), ::serde_json::Value::from(#min));
        });
    }
    if let Some(max) = rules.max_length {
        additions.push(quote! {
            map.insert(::std::string::String::from("maxLength"), ::serde_json::Value::from(#max));
        });
    }
    if let Some(min) = rules.min_items {
        additions.push(quote! {
            map.insert(::std::string::String::from("minItems"), ::serde_json::Value::from(#min));
        });
    }
    if let Some(max) = rules.max_items {
        additions.push(quote! {
            map.insert(::std::string::String::from("maxItems"), ::serde_json::Value::from(#max));
        });
    }
    if let Some(pattern) = &rules.pattern {
        additions.push(quote! {
            map.insert(
                ::std::string::String::from("pattern"),
                ::serde_json::Value::String(::std::string::String::from(#pattern)),
            );
        });
    }

    if additions.is_empty() {
        quote! { <#ty as ::laravel::ai::Schema>::schema() }
    } else {
        quote! {
            {
                let mut schema = <#ty as ::laravel::ai::Schema>::schema();
                if let ::serde_json::Value::Object(ref mut map) = schema {
                    #(#additions)*
                }
                schema
            }
        }
    }
}

pub(crate) fn validate_field_expr(
    value_expr: TokenStream,
    field_name: &str,
    is_option: bool,
    rules: &ValidateRules,
) -> TokenStream {
    let has_rules = rules.min_value.is_some()
        || rules.max_value.is_some()
        || rules.min_length.is_some()
        || rules.max_length.is_some()
        || rules.min_items.is_some()
        || rules.max_items.is_some()
        || rules.pattern.is_some();

    let min_v = opt_token(rules.min_value);
    let max_v = opt_token(rules.max_value);
    let min_l = opt_token(rules.min_length);
    let max_l = opt_token(rules.max_length);
    let min_i = opt_token(rules.min_items);
    let max_i = opt_token(rules.max_items);
    let pattern = match &rules.pattern {
        Some(p) => quote! { ::std::option::Option::Some(#p) },
        None => quote! { ::std::option::Option::None },
    };

    let check_inner = |ident: TokenStream| {
        let rule_check = if has_rules {
            quote! {
                ::laravel::ai::__validate_constraints(
                    #ident,
                    #field_name,
                    #min_v,
                    #max_v,
                    #min_l,
                    #max_l,
                    #min_i,
                    #max_i,
                    #pattern,
                    &mut errors,
                );
            }
        } else {
            quote! {}
        };
        quote! {
            if let ::std::result::Result::Err(nested) = ::laravel::ai::Schema::validate(#ident) {
                for message in nested {
                    errors.push(::std::format!("{}.{}", #field_name, message));
                }
            }
            #rule_check
        }
    };

    if is_option {
        let inner = check_inner(quote! { __val });
        quote! {
            if let ::std::option::Option::Some(__val) = (#value_expr).as_ref() {
                #inner
            }
        }
    } else {
        check_inner(value_expr)
    }
}

fn opt_token<T: quote::ToTokens>(value: Option<T>) -> TokenStream {
    match value {
        Some(v) => quote! { ::std::option::Option::Some(#v) },
        None => quote! { ::std::option::Option::None },
    }
}

fn apply_rename_all(name: &str, rule: Option<&str>) -> String {
    let Some(rule) = rule else {
        return name.to_owned();
    };
    let words = split_words(name);
    match rule {
        "lowercase" => words.join("").to_ascii_lowercase(),
        "UPPERCASE" => words.join("").to_ascii_uppercase(),
        "PascalCase" => words.iter().map(|w| capitalize(w)).collect(),
        "camelCase" => words
            .iter()
            .enumerate()
            .map(|(i, w)| if i == 0 { w.to_ascii_lowercase() } else { capitalize(w) })
            .collect(),
        "snake_case" => words
            .iter()
            .map(|w| w.to_ascii_lowercase())
            .collect::<Vec<_>>()
            .join("_"),
        "SCREAMING_SNAKE_CASE" => words
            .iter()
            .map(|w| w.to_ascii_uppercase())
            .collect::<Vec<_>>()
            .join("_"),
        "kebab-case" => words
            .iter()
            .map(|w| w.to_ascii_lowercase())
            .collect::<Vec<_>>()
            .join("-"),
        "SCREAMING-KEBAB-CASE" => words
            .iter()
            .map(|w| w.to_ascii_uppercase())
            .collect::<Vec<_>>()
            .join("-"),
        _ => name.to_owned(),
    }
}

fn split_words(name: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    for ch in name.chars() {
        if ch == '_' || ch == '-' {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
        } else if ch.is_uppercase() && !current.is_empty() {
            words.push(std::mem::take(&mut current));
            current.push(ch);
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn capitalize(word: &str) -> String {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = first.to_uppercase().to_string();
    out.push_str(&chars.as_str().to_ascii_lowercase());
    out
}

#[expect(dead_code, reason = "helper for spanned macro errors")]
pub(crate) fn err(span: Span, msg: &str) -> syn::Error {
    syn::Error::new(span, msg)
}
