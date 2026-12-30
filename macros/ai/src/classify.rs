use proc_macro2::TokenStream;
use quote::quote;
use syn::spanned::Spanned;
use syn::{Attribute, Data, DeriveInput, Expr, ExprLit, Fields, GenericArgument, Lit, PathArguments, Type};

pub(crate) fn expand_choice(input: DeriveInput) -> syn::Result<TokenStream> {
    let ident = &input.ident;
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();

    let Data::Enum(data) = &input.data else {
        return Err(syn::Error::new(
            input.ident.span(),
            "`#[derive(Choice)]` only supports enums with unit variants",
        ));
    };

    if data.variants.len() < 2 {
        return Err(syn::Error::new(
            input.ident.span(),
            "`#[derive(Choice)]` enums must have at least 2 variants",
        ));
    }

    let mut option_exprs = Vec::with_capacity(data.variants.len());
    let mut from_arms = Vec::with_capacity(data.variants.len());
    let mut key_arms = Vec::with_capacity(data.variants.len());
    let mut desc_arms = Vec::with_capacity(data.variants.len());
    let mut clone_arms = Vec::with_capacity(data.variants.len());

    for variant in &data.variants {
        if !matches!(variant.fields, Fields::Unit) {
            return Err(syn::Error::new(
                variant.fields.span(),
                "`#[derive(Choice)]` only supports unit variants",
            ));
        }

        let var_ident = &variant.ident;
        let rename = parse_variant_rename(&variant.attrs)?;
        let key = rename.unwrap_or_else(|| to_snake_case(&var_ident.to_string()));
        let doc = doc_comment(&variant.attrs);

        let (option_expr, desc_arm) = match doc {
            Some(desc) => (
                quote! { ::laravel::ai::ChoiceOption::described(#key, #desc) },
                quote! { Self::#var_ident => ::std::option::Option::Some(#desc) },
            ),
            None => (
                quote! { ::laravel::ai::ChoiceOption::new(#key) },
                quote! { Self::#var_ident => ::std::option::Option::None },
            ),
        };
        option_exprs.push(option_expr);
        from_arms.push(quote! { #key => ::std::result::Result::Ok(Self::#var_ident) });
        key_arms.push(quote! { Self::#var_ident => #key });
        desc_arms.push(desc_arm);
        clone_arms.push(quote! { Self::#var_ident => Self::#var_ident });
    }

    let type_name = ident.to_string();

    Ok(quote! {
        impl #impl_generics ::laravel::ai::Choice for #ident #ty_generics #where_clause {
            fn options() -> ::std::vec::Vec<::laravel::ai::ChoiceOption> {
                ::std::vec![#(#option_exprs),*]
            }

            fn from_choice_key(key: &str) -> ::laravel::Result<Self> {
                match key {
                    #(#from_arms,)*
                    other => ::std::result::Result::Err(::laravel::Error::msg(
                        ::std::format!("unknown choice `{other}` for `{}`", #type_name)
                    )),
                }
            }

            fn choice_key(&self) -> &'static str {
                match self {
                    #(#key_arms,)*
                }
            }

            fn description(&self) -> ::std::option::Option<&'static str> {
                match self {
                    #(#desc_arms,)*
                }
            }
        }

        impl #impl_generics ::laravel::ai::ChoiceItem for #ident #ty_generics #where_clause {
            type Output = Self;

            fn choice_key(&self) -> ::std::string::String {
                ::std::string::String::from(<Self as ::laravel::ai::Choice>::choice_key(self))
            }

            fn choice_description(&self) -> ::std::option::Option<::std::string::String> {
                <Self as ::laravel::ai::Choice>::description(self).map(::std::string::String::from)
            }

            fn choice_output(&self) -> Self::Output {
                match self {
                    #(#clone_arms,)*
                }
            }
        }

        impl #impl_generics ::laravel::ai::IntoClassificationReply for #ident #ty_generics #where_clause {
            fn into_classification_reply(self) -> ::laravel::ai::ClassificationReply {
                ::laravel::ai::ClassificationReply::new()
                    .choose(<#ident #ty_generics as ::laravel::ai::Choice>::choice_key(&self), 1.0)
            }
        }
    })
}

pub(crate) fn expand_classify(input: DeriveInput) -> syn::Result<TokenStream> {
    let ident = &input.ident;
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();

    let Data::Struct(data) = &input.data else {
        return Err(syn::Error::new(
            input.ident.span(),
            "`#[derive(Classify)]` only supports structs with named fields",
        ));
    };

    let Fields::Named(named) = &data.fields else {
        return Err(syn::Error::new(
            data.fields.span(),
            "`#[derive(Classify)]` requires a struct with named fields",
        ));
    };

    if named.named.is_empty() {
        return Err(syn::Error::new(
            named.brace_token.span.join(),
            "`#[derive(Classify)]` requires at least one field",
        ));
    }

    let mut question_pushes = Vec::with_capacity(named.named.len());
    let mut field_inits = Vec::with_capacity(named.named.len());

    for field in &named.named {
        let field_ident = field.ident.as_ref().expect("named field");
        let raw_name = field_ident.to_string();
        let default_key = raw_name.strip_prefix("r#").unwrap_or(&raw_name).to_owned();
        let opts = parse_field_attrs(&field.attrs)?;
        let key = opts.key.unwrap_or(default_key);

        let instructions = opts.instructions.or_else(|| doc_comment(&field.attrs)).ok_or_else(|| {
            syn::Error::new(
                field.span(),
                "each `#[derive(Classify)]` field needs a doc comment or `#[classify(instructions = \"...\")]`",
            )
        })?;

        let kind = classify_field_kind(&field.ty);
        match kind {
            FieldKind::BooleanAnswer | FieldKind::Bool => {
                let mut q = quote! { ::laravel::ai::BooleanQuestion::new(#instructions) };
                if let Some(desc) = &opts.true_description {
                    q = quote! { #q.true_description(#desc) };
                }
                if let Some(desc) = &opts.false_description {
                    q = quote! { #q.false_description(#desc) };
                }
                question_pushes.push(quote! {
                    questions.push((::std::string::String::from(#key), ::laravel::ai::Question::from(#q)));
                });

                if matches!(kind, FieldKind::BooleanAnswer) {
                    field_inits.push(quote! {
                        #field_ident: *answers.boolean(#key)?
                    });
                } else if let Some(threshold) = opts.threshold {
                    field_inits.push(quote! {
                        #field_ident: answers.boolean(#key)?.is_true_above(#threshold)
                    });
                } else {
                    field_inits.push(quote! {
                        #field_ident: answers.boolean(#key)?.is_true()
                    });
                }
            }
            FieldKind::ChoiceAnswer(inner_ty) => {
                question_pushes.push(quote! {
                    questions.push((
                        ::std::string::String::from(#key),
                        ::laravel::ai::Question::from(::laravel::ai::ChoiceQuestion::for_enum::<#inner_ty>(#instructions)),
                    ));
                });
                field_inits.push(quote! {
                    #field_ident: answers.choice_as::<#inner_ty>(#key)?
                });
            }
            FieldKind::ScoreAnswer | FieldKind::F64 => {
                let levels_expr = match opts.levels {
                    Some(ScoreLevels::Labels(labels)) => {
                        if labels.len() < 2 {
                            return Err(syn::Error::new(
                                field.span(),
                                "score `levels` must list at least 2 levels",
                            ));
                        }
                        quote! { [#(#labels),*] }
                    }
                    Some(ScoreLevels::Count(count)) => {
                        if count < 2 {
                            return Err(syn::Error::new(field.span(), "score `levels` count must be at least 2"));
                        }
                        quote! { #count }
                    }
                    None => {
                        return Err(syn::Error::new(
                            field.span(),
                            "score fields require `#[classify(levels = [\"Low\", \"Medium\", \"High\"])]` or `#[classify(levels = 5)]`",
                        ));
                    }
                };
                question_pushes.push(quote! {
                    questions.push((
                        ::std::string::String::from(#key),
                        ::laravel::ai::Question::from(::laravel::ai::ScoreQuestion::new(#instructions, #levels_expr)),
                    ));
                });

                if matches!(kind, FieldKind::ScoreAnswer) {
                    field_inits.push(quote! {
                        #field_ident: answers.score(#key)?.clone()
                    });
                } else if opts.normalized {
                    field_inits.push(quote! {
                        #field_ident: answers.score(#key)?.normalized()
                    });
                } else {
                    field_inits.push(quote! {
                        #field_ident: answers.score(#key)?.score
                    });
                }
            }
            FieldKind::ChoiceEnum(enum_ty) => {
                question_pushes.push(quote! {
                    questions.push((
                        ::std::string::String::from(#key),
                        ::laravel::ai::Question::from(::laravel::ai::ChoiceQuestion::for_enum::<#enum_ty>(#instructions)),
                    ));
                });
                field_inits.push(quote! {
                    #field_ident: answers.choice_as::<#enum_ty>(#key)?.choice
                });
            }
        }
    }

    Ok(quote! {
        impl #impl_generics ::laravel::ai::Classify for #ident #ty_generics #where_clause {
            fn questions() -> ::std::vec::Vec<(::std::string::String, ::laravel::ai::Question)> {
                let mut questions = ::std::vec::Vec::new();
                #(#question_pushes)*
                questions
            }

            fn from_answers(answers: &::laravel::ai::ClassificationAnswers) -> ::laravel::Result<Self> {
                ::std::result::Result::Ok(Self {
                    #(#field_inits,)*
                })
            }
        }
    })
}

enum FieldKind<'a> {
    BooleanAnswer,
    Bool,
    ChoiceAnswer(&'a Type),
    ScoreAnswer,
    F64,
    ChoiceEnum(&'a Type),
}

fn classify_field_kind(ty: &Type) -> FieldKind<'_> {
    if let Type::Path(path) = ty
        && path.qself.is_none()
        && let Some(last) = path.path.segments.last()
    {
        match last.ident.to_string().as_str() {
            "BooleanAnswer" => return FieldKind::BooleanAnswer,
            "bool" => return FieldKind::Bool,
            "ScoreAnswer" => return FieldKind::ScoreAnswer,
            "f64" => return FieldKind::F64,
            "ChoiceAnswer" => {
                if let PathArguments::AngleBracketed(args) = &last.arguments
                    && let Some(GenericArgument::Type(inner)) = args.args.first()
                {
                    return FieldKind::ChoiceAnswer(inner);
                }
            }
            _ => {}
        }
    }
    FieldKind::ChoiceEnum(ty)
}

enum ScoreLevels {
    Labels(Vec<String>),
    Count(usize),
}

#[derive(Default)]
struct FieldAttrs {
    key: Option<String>,
    instructions: Option<String>,
    true_description: Option<String>,
    false_description: Option<String>,
    threshold: Option<f64>,
    levels: Option<ScoreLevels>,
    normalized: bool,
}

fn parse_field_attrs(attrs: &[Attribute]) -> syn::Result<FieldAttrs> {
    let mut parsed = FieldAttrs::default();

    for attr in attrs {
        if attr.path().is_ident("ask") {
            let lit: syn::LitStr = attr.parse_args()?;
            parsed.instructions = Some(lit.value());
            continue;
        }

        if !attr.path().is_ident("classify") && !attr.path().is_ident("score") {
            continue;
        }

        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("key") {
                let lit: syn::LitStr = meta.value()?.parse()?;
                parsed.key = Some(lit.value());
                return Ok(());
            }
            if meta.path.is_ident("instructions") {
                let lit: syn::LitStr = meta.value()?.parse()?;
                parsed.instructions = Some(lit.value());
                return Ok(());
            }
            if meta.path.is_ident("true_description") {
                let lit: syn::LitStr = meta.value()?.parse()?;
                parsed.true_description = Some(lit.value());
                return Ok(());
            }
            if meta.path.is_ident("false_description") {
                let lit: syn::LitStr = meta.value()?.parse()?;
                parsed.false_description = Some(lit.value());
                return Ok(());
            }
            if meta.path.is_ident("threshold") {
                let lit: syn::LitFloat = meta.value()?.parse()?;
                parsed.threshold = Some(lit.base10_parse()?);
                return Ok(());
            }
            if meta.path.is_ident("normalized") {
                parsed.normalized = true;
                return Ok(());
            }
            if meta.path.is_ident("levels") {
                let value = meta.value()?;
                if value.peek(syn::token::Bracket) {
                    let content;
                    syn::bracketed!(content in value);
                    let mut labels = Vec::new();
                    while !content.is_empty() {
                        let lit: syn::LitStr = content.parse()?;
                        labels.push(lit.value());
                        if !content.is_empty() {
                            content.parse::<syn::Token![,]>()?;
                        }
                    }
                    parsed.levels = Some(ScoreLevels::Labels(labels));
                } else {
                    let lit: syn::LitInt = value.parse()?;
                    parsed.levels = Some(ScoreLevels::Count(lit.base10_parse()?));
                }
                return Ok(());
            }
            Err(meta.error("unsupported `#[classify(..)]` option"))
        })?;
    }

    Ok(parsed)
}

fn parse_variant_rename(attrs: &[Attribute]) -> syn::Result<Option<String>> {
    let mut rename = None;
    for attr in attrs {
        if attr.path().is_ident("choice") {
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("rename") {
                    let lit: syn::LitStr = meta.value()?.parse()?;
                    rename = Some(lit.value());
                    return Ok(());
                }
                Err(meta.error("unsupported `#[choice(..)]` option"))
            })?;
        } else if attr.path().is_ident("serde") {
            let _ = attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("rename")
                    && rename.is_none()
                    && let Ok(val) = meta.value()
                    && let Ok(lit) = val.parse::<syn::LitStr>()
                {
                    rename = Some(lit.value());
                }
                Ok(())
            });
        }
    }
    Ok(rename)
}

fn doc_comment(attrs: &[Attribute]) -> Option<String> {
    let mut lines = Vec::new();
    for attr in attrs {
        if !attr.path().is_ident("doc") {
            continue;
        }
        if let syn::Meta::NameValue(nv) = &attr.meta
            && let Expr::Lit(ExprLit { lit: Lit::Str(lit), .. }) = &nv.value
        {
            lines.push(lit.value().trim().to_owned());
        }
    }
    let joined = lines.join("\n").trim().to_owned();
    (!joined.is_empty()).then_some(joined)
}

fn to_snake_case(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 4);
    for (idx, ch) in value.chars().enumerate() {
        if ch.is_uppercase() {
            if idx > 0 {
                out.push('_');
            }
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
        } else {
            out.push(ch);
        }
    }
    out
}
