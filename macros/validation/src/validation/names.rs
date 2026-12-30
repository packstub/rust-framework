//! The input names that serde deserializes each field from, mirroring serde's rename rules.

use syn::{Attribute, Expr, LitStr, Token};

#[derive(Default)]
pub(super) struct Names {
    rename: Option<String>,
    rename_all: Option<LitStr>,
    pub(super) aliases: Vec<String>,
    pub(super) skip: bool,
}

pub(super) fn names(attrs: &[Attribute]) -> syn::Result<Names> {
    let mut names = Names::default();
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("serde")) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("rename") || meta.path.is_ident("rename_all") {
                let mut value = None;
                if meta.input.peek(Token![=]) {
                    value = Some(meta.value()?.parse::<LitStr>()?);
                } else {
                    meta.parse_nested_meta(|meta| {
                        let text = meta.value()?.parse::<LitStr>()?;
                        if meta.path.is_ident("deserialize") {
                            value = Some(text);
                        }
                        Ok(())
                    })?;
                }
                if let Some(value) = value {
                    if meta.path.is_ident("rename") {
                        names.rename = Some(value.value());
                    } else {
                        names.rename_all = Some(value);
                    }
                }
            } else if meta.path.is_ident("alias") {
                names.aliases.push(meta.value()?.parse::<LitStr>()?.value());
            } else if meta.path.is_ident("skip") || meta.path.is_ident("skip_deserializing") {
                names.skip = true;
            } else if ["flatten", "deserialize_with", "with", "from", "try_from", "transparent"]
                .iter()
                .any(|name| meta.path.is_ident(name))
            {
                return Err(meta.error(
                    "`Validate` doesn't support this serde attribute; declare the fields directly, or give the field its own type that derives `Newtype`",
                ));
            } else if meta.input.peek(Token![=]) {
                let _: Expr = meta.value()?.parse()?;
            } else if meta.input.peek(syn::token::Paren) {
                meta.parse_nested_meta(|meta| {
                    let _: Expr = meta.value()?.parse()?;
                    Ok(())
                })?;
            }
            Ok(())
        })?;
    }
    Ok(names)
}

pub(super) fn input_name(name: &str, field: &Names, container: &Names) -> syn::Result<String> {
    if let Some(rename) = &field.rename {
        return Ok(rename.clone());
    }
    let Some(case) = &container.rename_all else {
        return Ok(name.to_owned());
    };
    let pascal = || {
        name.split('_')
            .map(|part| {
                let mut chars = part.chars();
                chars
                    .next()
                    .map(|first| first.to_ascii_uppercase().to_string() + chars.as_str())
                    .unwrap_or_default()
            })
            .collect::<String>()
    };
    Ok(match case.value().as_str() {
        "snake_case" | "lowercase" => name.to_owned(),
        "UPPERCASE" | "SCREAMING_SNAKE_CASE" => name.to_ascii_uppercase(),
        "PascalCase" => pascal(),
        "camelCase" => {
            let value = pascal();
            let mut chars = value.chars();
            chars
                .next()
                .map(|first| first.to_ascii_lowercase().to_string() + chars.as_str())
                .unwrap_or_default()
        }
        "kebab-case" => name.replace('_', "-"),
        "SCREAMING-KEBAB-CASE" => name.to_ascii_uppercase().replace('_', "-"),
        _ => {
            return Err(syn::Error::new(case.span(), "unsupported serde rename_all convention"));
        }
    })
}
