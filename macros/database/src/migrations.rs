use std::path::Path;

use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote};
use syn::ext::IdentExt;
use syn::parse::{Parse, ParseStream};
use syn::{FnArg, Ident, Item, ItemFn, LitStr, Token, Visibility};

use crate::syntax::{is_mut_reference_to, is_reference_to};

/// `[vis] fn name = "directory"`, expanding to a module-level function returning `Migrations`.
pub(crate) struct Input {
    visibility: Visibility,
    name: Ident,
    directory: LitStr,
}

impl Parse for Input {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        if input.peek(LitStr) {
            let literal: LitStr = input.parse()?;
            return Err(syn::Error::new(
                literal.span(),
                format!(
                    "declare migrations at module level, such as `laravel::db::migrations!(fn migrations = {:?})`",
                    literal.value()
                ),
            ));
        }

        let visibility = input.parse()?;
        input.parse::<Token![fn]>()?;
        let name = input.parse()?;
        input.parse::<Token![=]>()?;
        let directory = input.parse()?;

        Ok(Self {
            visibility,
            name,
            directory,
        })
    }
}

/// Include each `.rs` file in the directory as an item-level module, and define a function that
/// returns their [`Migrations`], with each step's kind chosen from `migrate`'s parameter.
pub(crate) fn expand(input: Input) -> syn::Result<TokenStream> {
    let error = |message: String| syn::Error::new(input.directory.span(), message);
    let manifest = std::env::var("CARGO_MANIFEST_DIR").map_err(|_| error("`CARGO_MANIFEST_DIR` isn't set".into()))?;
    let directory = Path::new(&manifest).join(input.directory.value());
    let directory_path = directory
        .to_str()
        .ok_or_else(|| error(format!("`{}` isn't valid UTF-8", directory.display())))?;
    let names = migration_names(&directory).map_err(error)?;

    let Input { visibility, name, .. } = input;
    if names.is_empty() {
        let build = build();
        return Ok(quote! {
            #visibility fn #name() -> ::laravel::db::Migrations {
                ::laravel::db::Migrations::__new(#build, ::core::cfg!(test), ::std::vec![])
            }
        });
    }

    let mut modules = Vec::new();
    let mut wrappers = Vec::new();
    let mut migrations = Vec::new();
    let mut unparsed = false;
    for (index, migration_name) in names.iter().enumerate() {
        let module = format_ident!("__{index}");
        let file_name = format!("{migration_name}.rs");
        modules.push(quote! {
            #[path = #file_name]
            mod #module;
        });

        // Once included, the compiler reports a file that doesn't parse at its real location...
        let text = std::fs::read_to_string(directory.join(file_name)).ok();
        let Some(source) = text.as_deref().and_then(|text| syn::parse_file(text).ok()) else {
            unparsed = true;
            continue;
        };

        let (step, wrapper) = match migrate(migration_name, &source.items).map_err(error)? {
            Migrate::Function(function) => step(migration_name, function, &module, index)?,
            Migrate::Macro => transaction_step(&module, &format_ident!("migrate"), index),
        };
        wrappers.push(wrapper);
        migrations.push(quote! { ::laravel::db::__Migration::__new(#migration_name, #step) });
    }

    let container = format_ident!("__{}_migrations", name.unraw());
    let body = if unparsed {
        quote! { ::laravel::db::Migrations::default() }
    } else {
        let build = build();
        quote! {
            #(#wrappers)*
            ::laravel::db::Migrations::__new(#build, ::core::cfg!(test), ::std::vec![#(#migrations),*])
        }
    };

    // Mount the directory on the outer item-level module and each bare filename inside it, so...
    // rust-analyzer resolves every migration file and gives it completion and diagnostics...
    Ok(quote! {
        #[doc(hidden)]
        #[path = #directory_path]
        mod #container {
            #(#modules)*

            pub(super) fn load() -> ::laravel::db::Migrations {
                #body
            }
        }

        #visibility fn #name() -> ::laravel::db::Migrations {
            #container::load()
        }
    })
}

/// A number that's new each time the crate compiles, because rustc expands the macro on every
/// compile. Test databases record it, and rebuild when the code that built them has changed.
fn build() -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    now.as_secs().rotate_left(32) ^ u64::from(now.subsec_nanos()) ^ u64::from(std::process::id())
}

/// The directory's migration names in run order, excluding subdirectories and dotfiles.
fn migration_names(directory: &Path) -> Result<Vec<String>, String> {
    let unreadable = |error: std::io::Error| format!("`{}` can't be read: {error}", directory.display());
    if !directory.is_dir() {
        return Err(format!("there's no migrations directory `{}`", directory.display()));
    }

    let mut names = Vec::new();
    for entry in std::fs::read_dir(directory).map_err(unreadable)? {
        let path = entry.map_err(unreadable)?.path();
        if !path.is_file() || path.extension().is_none_or(|extension| extension != "rs") {
            continue;
        }
        let name = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .ok_or_else(|| format!("migration `{}` isn't named in valid UTF-8", path.display()))?;
        if !name.starts_with('.') {
            names.push(name.to_owned());
        }
    }
    names.sort();

    Ok(names)
}

/// Where a migration's `migrate` function comes from.
enum Migrate<'a> {
    Function(&'a ItemFn),
    /// A macro invoked at the top of the file, such as `laravel::cache::tables!()`, that expands to
    /// a `migrate` taking `&mut Transaction<'_>`.
    Macro,
}

/// The migration's `migrate` function. A file written with `up` and `down` gets the fix in its error.
fn migrate<'a>(name: &str, items: &'a [Item]) -> Result<Migrate<'a>, String> {
    let fix = match (function(items, "up").is_some(), function(items, "down").is_some()) {
        (true, true) => Some("rename `up` to `migrate` and delete `down`"),
        (true, false) => Some("rename `up` to `migrate`"),
        (false, true) => Some("delete `down`"),
        (false, false) => None,
    };
    if let Some(fix) = fix {
        return Err(format!("migrations only run forward, so {fix} in migration `{name}`"));
    }

    if let Some(function) = function(items, "migrate") {
        return Ok(Migrate::Function(function));
    }
    // `macro_rules!` definitions have an identifier; invocations don't...
    if items
        .iter()
        .any(|item| matches!(item, Item::Macro(item) if item.ident.is_none()))
    {
        return Ok(Migrate::Macro);
    }

    Err(format!("migration `{name}` has no top-level `pub async fn migrate`"))
}

fn function<'a>(items: &'a [Item], name: &str) -> Option<&'a ItemFn> {
    items.iter().find_map(|item| match item {
        Item::Fn(function) if function.sig.ident == name => Some(function),
        _ => None,
    })
}

/// The step for `migrate`, and the wrapper function that boxes its future.
/// `&mut Transaction<'_>` runs it in a transaction, and `&Connection` runs it without one.
fn step(name: &str, function: &ItemFn, module: &Ident, index: usize) -> syn::Result<(TokenStream, TokenStream)> {
    let ident = &function.sig.ident;
    let parameter = match (function.sig.inputs.len(), function.sig.inputs.first()) {
        (1, Some(FnArg::Typed(parameter))) => Some(&*parameter.ty),
        _ => None,
    };

    match parameter {
        Some(ty) if is_mut_reference_to(ty, "Transaction") => Ok(transaction_step(module, ident, index)),
        Some(ty) if is_reference_to(ty, "Connection") => {
            let wrapper = format_ident!("__step_{index}");
            Ok((
                quote! { ::laravel::db::__Step::Connection(#wrapper) },
                quote! {
                    fn #wrapper(db: &::laravel::db::Connection) -> ::laravel::db::__StepFuture<'_> {
                        ::std::boxed::Box::pin(#module::#ident(db))
                    }
                },
            ))
        }
        _ => Err(syn::Error::new(
            Span::call_site(),
            format!("`{ident}` in migration `{name}` must take `&mut Transaction<'_>` or `&Connection`"),
        )),
    }
}

/// The step and wrapper for a `migrate` that takes `&mut Transaction<'_>`.
fn transaction_step(module: &Ident, ident: &Ident, index: usize) -> (TokenStream, TokenStream) {
    let wrapper = format_ident!("__step_{index}");
    (
        quote! { ::laravel::db::__Step::Transaction(#wrapper) },
        quote! {
            fn #wrapper<'a>(tx: &'a mut ::laravel::db::Transaction<'_>) -> ::laravel::db::__StepFuture<'a> {
                ::std::boxed::Box::pin(#module::#ident(tx))
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_expression_form_with_migration_hint() {
        let error = syn::parse_str::<Input>(r#""database/migrations""#)
            .err()
            .expect("bare string literal should fail");
        assert_eq!(
            error.to_string(),
            r#"declare migrations at module level, such as `laravel::db::migrations!(fn migrations = "database/migrations")`"#
        );
    }

    #[test]
    fn expands_directory_on_outer_module_and_filenames_inside() {
        let input: Input = syn::parse_str(r#"pub fn users = "../../tests/fixtures/migrations/users""#).unwrap();
        let file: syn::File = syn::parse2(expand(input).unwrap()).unwrap();

        let [Item::Mod(container), Item::Fn(function)] = file.items.as_slice() else {
            panic!("expected container module and function, got {} items", file.items.len());
        };
        assert_eq!(container.ident, "__users_migrations");
        assert!(Path::new(&path_attr(&container.attrs).unwrap()).ends_with("tests/fixtures/migrations/users"));

        let (_, items) = container.content.as_ref().expect("container module should be inline");
        let child_paths: Vec<_> = items
            .iter()
            .filter_map(|item| match item {
                Item::Mod(module) => Some((module.ident.to_string(), path_attr(&module.attrs).unwrap())),
                _ => None,
            })
            .collect();
        assert_eq!(
            child_paths,
            vec![
                ("__0".to_owned(), "2026_01_01_000000_create_users_table.rs".to_owned()),
                ("__1".to_owned(), "2026_01_02_000000_index_users_email.rs".to_owned()),
            ]
        );
        assert_eq!(function.sig.ident, "users");
        assert!(matches!(function.vis, Visibility::Public(_)));
    }

    fn path_attr(attrs: &[syn::Attribute]) -> Option<String> {
        attrs.iter().find_map(|attr| {
            if !attr.path().is_ident("path") {
                return None;
            }
            let syn::Meta::NameValue(meta) = &attr.meta else {
                return None;
            };
            let syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(literal),
                ..
            }) = &meta.value
            else {
                return None;
            };
            Some(literal.value())
        })
    }
}
