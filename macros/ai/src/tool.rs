use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{Expr, FnArg, Ident, ItemFn, LitStr, Pat, Path, Token, Type};

use crate::schema::{doc_comment, parse_validate_rules, schema_for_type, unwrap_option, validate_field_expr};

pub(crate) struct ToolArgs {
    name: Option<String>,
    sequential: bool,
    strict: bool,
    approve: ApproveMode,
}

enum ApproveMode {
    None,
    Always(Option<String>),
    Predicate(Path),
}

enum ToolArgItem {
    Flag(Ident),
    KeyValue(Ident, Box<Expr>),
}

impl Parse for ToolArgItem {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let key: Ident = input.parse()?;
        if input.peek(Token![=]) {
            let _: Token![=] = input.parse()?;
            let value: Expr = input.parse()?;
            Ok(Self::KeyValue(key, Box::new(value)))
        } else {
            Ok(Self::Flag(key))
        }
    }
}

impl Parse for ToolArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let items = Punctuated::<ToolArgItem, Token![,]>::parse_terminated(input)?;
        let mut args = Self {
            name: None,
            sequential: false,
            strict: false,
            approve: ApproveMode::None,
        };

        for item in items {
            match item {
                ToolArgItem::Flag(key) => match key.to_string().as_str() {
                    "sequential" => args.sequential = true,
                    "strict" => args.strict = true,
                    "approve" => args.approve = ApproveMode::Always(None),
                    other => {
                        return Err(syn::Error::new(
                            key.span(),
                            format!(
                                "unknown `#[tool]` option `{other}`; supported options are `name`, `sequential`, \
                                 `strict`, and `approve`"
                            ),
                        ));
                    }
                },
                ToolArgItem::KeyValue(key, expr) => {
                    let expr = *expr;
                    match key.to_string().as_str() {
                        "name" => {
                            let lit: LitStr = syn::parse2(quote!(#expr))?;
                            args.name = Some(lit.value());
                        }
                        "sequential" => {
                            let lit: syn::LitBool = syn::parse2(quote!(#expr))?;
                            args.sequential = lit.value;
                        }
                        "strict" => {
                            let lit: syn::LitBool = syn::parse2(quote!(#expr))?;
                            args.strict = lit.value;
                        }
                        "approve" => match expr {
                            Expr::Lit(syn::ExprLit {
                                lit: syn::Lit::Str(lit),
                                ..
                            }) => {
                                args.approve = ApproveMode::Always(Some(lit.value()));
                            }
                            Expr::Lit(syn::ExprLit {
                                lit: syn::Lit::Bool(lit),
                                ..
                            }) => {
                                args.approve = if lit.value {
                                    ApproveMode::Always(None)
                                } else {
                                    ApproveMode::None
                                };
                            }
                            Expr::Path(path) => {
                                args.approve = ApproveMode::Predicate(path.path);
                            }
                            other => {
                                return Err(syn::Error::new(
                                    other.span(),
                                    "`approve` takes a boolean, a reason string, or a predicate function path",
                                ));
                            }
                        },
                        other => {
                            return Err(syn::Error::new(
                                key.span(),
                                format!(
                                    "unknown `#[tool]` option `{other}`; supported options are `name`, `sequential`, \
                                     `strict`, and `approve`"
                                ),
                            ));
                        }
                    }
                }
            }
        }

        Ok(args)
    }
}

enum ParamKind {
    Agent,
    Injectable(Box<Type>),
    Context,
    ModelArg {
        json_name: String,
        ty: Box<Type>,
        is_option: bool,
        inner_ty: Box<Type>,
        doc: Option<String>,
        rules: crate::schema::ValidateRules,
    },
}

pub(crate) fn expand(args: ToolArgs, mut func: ItemFn) -> syn::Result<TokenStream> {
    if func.sig.asyncness.is_none() {
        return Err(syn::Error::new(
            func.sig.fn_token.span(),
            "`#[tool]` functions must be `async fn`",
        ));
    }
    if !func.sig.generics.params.is_empty() {
        return Err(syn::Error::new(
            func.sig.generics.span(),
            "`#[tool]` functions can't have generic parameters",
        ));
    }

    let fn_ident = func.sig.ident.clone();
    let vis = func.vis.clone();
    let tool_name = args.name.unwrap_or_else(|| fn_ident.to_string());
    let description = doc_comment(&func.attrs).unwrap_or_default();

    let mut params = Vec::new();
    let mut agent_ty: Option<Type> = None;

    for (index, fn_arg) in func.sig.inputs.iter_mut().enumerate() {
        let FnArg::Typed(pat_type) = fn_arg else {
            return Err(syn::Error::new(
                fn_arg.span(),
                "`#[tool]` goes on a free `async fn`, not a method with `self`",
            ));
        };

        let param_doc = doc_comment(&pat_type.attrs);
        let rules = parse_validate_rules(&pat_type.attrs)?;
        // Strip doc comments and `#[validate(..)]` from the emitted `fn` parameter because rustc rejects them on parameters...
        pat_type
            .attrs
            .retain(|attr| !attr.path().is_ident("doc") && !attr.path().is_ident("validate"));

        let ty = (*pat_type.ty).clone();

        if index == 0
            && let Type::Reference(reference) = &ty
        {
            if reference.mutability.is_some() {
                return Err(syn::Error::new(
                    reference.span(),
                    "a `#[tool]` agent parameter must be a shared reference (`&Agent`), because tools may run concurrently",
                ));
            }
            agent_ty = Some((*reference.elem).clone());
            params.push(ParamKind::Agent);
            continue;
        }

        if is_type_ident(&ty, "Inject") || is_type_ident(&ty, "Section") {
            params.push(ParamKind::Injectable(Box::new(ty)));
            continue;
        }

        if is_type_ident(&ty, "ToolContext") {
            params.push(ParamKind::Context);
            continue;
        }

        let ident = match &*pat_type.pat {
            Pat::Ident(pat_ident) => pat_ident.ident.clone(),
            other => {
                return Err(syn::Error::new(
                    other.span(),
                    "tool argument parameters must be simple identifiers",
                ));
            }
        };
        let raw_name = ident.to_string();
        let json_name = raw_name.strip_prefix("r#").unwrap_or(&raw_name).to_owned();
        let (is_option, inner_ty) = unwrap_option(&ty);
        let inner_ty = inner_ty.clone();

        params.push(ParamKind::ModelArg {
            json_name,
            ty: Box::new(ty),
            is_option,
            inner_ty: Box::new(inner_ty),
            doc: param_doc,
            rules,
        });
    }

    let mut prop_inserts = Vec::new();
    let mut required_inserts = Vec::new();
    let mut injections = Vec::new();
    let mut input_locals = Vec::new();
    let mut input_types = Vec::new();
    let mut input_extractions = Vec::new();
    let mut call_args = Vec::new();
    let mut approval_call_args = Vec::new();

    for (index, param) in params.iter().enumerate() {
        let local = format_ident!("__arg_{index}");
        match param {
            ParamKind::Agent => {
                call_args.push(quote! { __agent });
                approval_call_args.push(quote! { __agent });
            }
            ParamKind::Injectable(ty) => {
                let owner = format!("tool `{tool_name}`");
                injections.push(quote! {
                    let #local: #ty = <#ty as ::laravel::container::__Injectable>::resolve(#owner).await?;
                });
                call_args.push(quote! { #local });
            }
            ParamKind::Context => {
                call_args.push(quote! { __ctx.clone() });
            }
            ParamKind::ModelArg {
                json_name,
                ty,
                is_option,
                inner_ty,
                doc,
                rules,
                ..
            } => {
                let prop_schema = schema_for_type(inner_ty, doc.as_deref(), rules);
                prop_inserts.push(quote! {
                    properties.insert(::std::string::String::from(#json_name), #prop_schema);
                });
                if !*is_option {
                    required_inserts.push(quote! {
                        required.push(::serde_json::Value::String(::std::string::String::from(#json_name)));
                    });
                }

                let extract = if *is_option {
                    quote! {
                        let #local: #ty = match __input.get(#json_name) {
                            ::std::option::Option::None | ::std::option::Option::Some(::serde_json::Value::Null) => {
                                ::std::option::Option::None
                            }
                            ::std::option::Option::Some(value) => {
                                let parsed: #inner_ty = ::laravel::ai::__from_value(value).map_err(|error| {
                                    ::laravel::ai::__invalid_tool_input(#tool_name, #json_name, &error)
                                })?;
                                ::std::option::Option::Some(parsed)
                            }
                        };
                    }
                } else {
                    quote! {
                        let #local: #ty = match __input.get(#json_name) {
                            ::std::option::Option::Some(value) => {
                                ::laravel::ai::__from_value(value).map_err(|error| {
                                    ::laravel::ai::__invalid_tool_input(#tool_name, #json_name, &error)
                                })?
                            }
                            ::std::option::Option::None => {
                                return ::std::result::Result::Err(
                                    ::laravel::ai::__missing_tool_input(#tool_name, #json_name),
                                );
                            }
                        };
                    }
                };

                let validate = validate_field_expr(quote! { &#local }, json_name, *is_option, rules);
                input_extractions.push(quote! {
                    #extract
                    {
                        let mut errors = ::std::vec::Vec::new();
                        #validate
                        if !errors.is_empty() {
                            return ::std::result::Result::Err(
                                ::laravel::ai::__invalid_tool_validation(#tool_name, &errors),
                            );
                        }
                    }
                });

                input_locals.push(local.clone());
                input_types.push(ty);
                call_args.push(quote! { #local });
                approval_call_args.push(quote! { &#local });
            }
        }
    }

    let sequential = args.sequential;
    let strict = args.strict;

    let approval_builder = match &args.approve {
        ApproveMode::None => quote! {},
        ApproveMode::Always(None) => quote! {
            tool = tool.require_approval(::std::option::Option::None);
        },
        ApproveMode::Always(Some(reason)) => quote! {
            tool = tool.require_approval(::std::option::Option::Some(::std::string::String::from(#reason)));
        },
        ApproveMode::Predicate(pred_path) => quote! {
            tool = tool.require_approval_when(|__agent, __input| {
                // Input that doesn't parse never reaches the tool body, so there is nothing to approve...
                let (#(#input_locals,)*) = __parse_input(__input).ok()?;
                ::laravel::ai::__IntoApproval::into_approval(#pred_path(#(#approval_call_args),*))
            });
        },
    };

    let build_body = quote! {
        fn __parse_input(__input: &::serde_json::Value) -> ::laravel::Result<(#(#input_types,)*)> {
            #(#input_extractions)*
            ::std::result::Result::Ok((#(#input_locals,)*))
        }

        let mut properties = ::serde_json::Map::new();
        let mut required = ::std::vec::Vec::new();
        #(#prop_inserts)*
        #(#required_inserts)*

        let mut schema = ::serde_json::Map::new();
        schema.insert(::std::string::String::from("type"), ::serde_json::Value::String(::std::string::String::from("object")));
        schema.insert(::std::string::String::from("properties"), ::serde_json::Value::Object(properties));
        schema.insert(::std::string::String::from("required"), ::serde_json::Value::Array(required));
        schema.insert(::std::string::String::from("additionalProperties"), ::serde_json::Value::Bool(false));

        let mut tool = ::laravel::ai::Tool::__from_fn(
            #tool_name,
            #description,
            ::serde_json::Value::Object(schema),
            move |__agent, __ctx, __input| {
                ::std::boxed::Box::pin(async move {
                    let (#(#input_locals,)*) = __parse_input(&__input)?;
                    #(#injections)*
                    let __result = #fn_ident(#(#call_args),*).await;
                    #[allow(unused_imports)]
                    use ::laravel::ai::{
                        __IntoToolOutputResultDirect as _,
                        __IntoToolOutputResultSerialize as _,
                        __IntoToolOutputValueDirect as _,
                        __IntoToolOutputValueSerialize as _,
                    };
                    let __slot = ::std::cell::Cell::new(::std::option::Option::Some(__result));
                    (&&&&__slot).__into_tool_output()
                })
            },
        )
        .__validate_input_with(|__input| __parse_input(__input).map(::std::mem::drop))
        .sequential(#sequential)
        .strict(#strict);

        #approval_builder
        tool
    };

    let (factory_impl, tool_constructor) = match agent_ty {
        Some(ty) => (
            quote! {
                impl ::laravel::ai::__ToolFactory<#ty> for #fn_ident {
                    const NAME: &'static str = #tool_name;

                    fn build() -> ::laravel::ai::Tool<#ty> {
                        #build_body
                    }
                }
            },
            quote! {
                /// Construct the [`Tool`](::laravel::ai::Tool) descriptor for this `#[tool]` function.
                #[allow(dead_code)]
                pub fn tool() -> ::laravel::ai::Tool<#ty> {
                    <Self as ::laravel::ai::__ToolFactory<#ty>>::build()
                }
            },
        ),
        None => (
            quote! {
                impl<__A: ::laravel::ai::Agent + ?::std::marker::Sized> ::laravel::ai::__ToolFactory<__A> for #fn_ident {
                    const NAME: &'static str = #tool_name;

                    fn build() -> ::laravel::ai::Tool<__A> {
                        #build_body
                    }
                }
            },
            quote! {
                /// Construct the [`Tool`](::laravel::ai::Tool) descriptor for this `#[tool]` function.
                #[allow(dead_code)]
                pub fn tool<__A: ::laravel::ai::Agent + ?::std::marker::Sized>() -> ::laravel::ai::Tool<__A> {
                    <Self as ::laravel::ai::__ToolFactory<__A>>::build()
                }
            },
        ),
    };

    Ok(quote! {
        #func

        #[doc(hidden)]
        #[derive(::std::fmt::Debug)]
        #[expect(non_camel_case_types, reason = "tool descriptor shares its function's name in the type namespace")]
        #vis struct #fn_ident {
            _private: (),
        }

        impl #fn_ident {
            /// The tool's name, as sent to the model.
            #[allow(dead_code)]
            pub const NAME: &'static str = #tool_name;

            #tool_constructor
        }

        #factory_impl
    })
}

fn is_type_ident(ty: &Type, expected: &str) -> bool {
    if let Type::Path(path) = ty
        && path.qself.is_none()
        && let Some(segment) = path.path.segments.last()
    {
        return segment.ident == expected;
    }
    false
}
