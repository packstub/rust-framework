//! The struct's own `#[validate(..)]` settings: its form name, authorization, and request rules.

use proc_macro2::TokenStream;
use quote::quote;
use syn::ext::IdentExt;
use syn::parse::{Parse, ParseStream};
use syn::{Attribute, DeriveInput, LitStr, Token};

use super::builtins::BUILTINS;
use super::entries::{FIELD_SETTINGS, closest};

pub(super) const STRUCT_SETTINGS: [&str; 5] = ["form", "anyone", "authenticated", "authorize", "rules"];

/// The struct's own `#[validate(...)]` settings.
pub(super) struct Settings {
    /// The `form() -> &'static str` override, from `form = "login"`.
    pub(super) form: Option<TokenStream>,
    /// Who may submit the input, so the derive implements `ValidatesRequest`.
    pub(super) authorize: Option<Authorize>,
    pub(super) rules: Option<syn::Path>,
}

/// Who may submit the input.
pub(super) enum Authorize {
    /// `anyone`: anyone who can reach the route.
    Anyone,
    /// `authenticated`: any logged-in user.
    Authenticated,
    /// `authorize(PostPolicy::update, route("post"))`: the users the policy method allows, given
    /// the records that the route parameters name.
    Policy {
        ability: syn::Path,
        models: Vec<Option<LitStr>>,
    },
}

impl Parse for Authorize {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let ability = input.parse()?;
        let mut models = Vec::new();
        while !input.is_empty() {
            input.parse::<Token![,]>()?;
            if input.is_empty() {
                break;
            }
            let source = input.call(syn::Ident::parse_any)?;
            if source != "route" {
                return Err(syn::Error::new_spanned(
                    source,
                    "a policy method's arguments are records that route parameters name, such as `route(\"post\")`",
                ));
            }
            if !input.peek(syn::token::Paren) {
                models.push(None);
                continue;
            }
            let parameter;
            syn::parenthesized!(parameter in input);
            models.push(Some(parameter.parse()?));
            if !parameter.is_empty() {
                return Err(parameter.error("`route` takes one parameter's name"));
            }
        }

        Ok(Self::Policy { ability, models })
    }
}

impl Authorize {
    /// The `ValidatesRequest` impl that authorizes the input's submitter.
    pub(super) fn implementation(&self, input: &DeriveInput, rules: Option<syn::Path>) -> TokenStream {
        let name = &input.ident;
        let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
        let body = match self {
            Self::Anyone => quote!(::core::future::ready(::core::result::Result::Ok(true))),
            Self::Authenticated => quote!(::laravel::auth::__authenticated(__laravel_request)),
            Self::Policy { ability, models } => {
                let bindings: Vec<_> = (0..models.len())
                    .map(|index| quote::format_ident!("__laravel_model_{index}"))
                    .collect();
                let arguments = match bindings.as_slice() {
                    [] => quote!(()),
                    [model] => quote!(&#model),
                    models => quote!((#(&#models),*)),
                };
                let lookups = models.iter().map(|model| match model {
                    Some(name) => quote!(__laravel_request.model(#name)),
                    None => quote!(__laravel_request.bound()),
                });
                quote! {
                    async move {
                        #(let #bindings = #lookups.await?;)*
                        __laravel_request.authorize(#ability, #arguments).await?;
                        ::core::result::Result::Ok(true)
                    }
                }
            }
        };
        let rules = rules.map(|callback| quote! {
            fn rules(
                &self,
                __laravel_request: &::laravel::http::Request,
                __laravel_rules: ::laravel::validation::Rules,
            ) -> impl ::core::future::Future<Output = ::laravel::Result<::laravel::validation::Rules>> + ::core::marker::Send {
                #callback(self, __laravel_request, __laravel_rules)
            }
        });
        quote! {
            impl #impl_generics ::laravel::validation::ValidatesRequest for #name #ty_generics #where_clause {
                fn authorize(
                    __laravel_request: &::laravel::http::Request,
                ) -> impl ::core::future::Future<Output = ::laravel::Result<bool>> + ::core::marker::Send {
                    let _ = __laravel_request;
                    #body
                }

                #rules
            }
        }
    }
}

pub(super) fn settings(attrs: &[Attribute]) -> syn::Result<Settings> {
    let mut form = None;
    let mut authorize = None;
    let mut rules = None;
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("validate")) {
        let rules_error = || syn::Error::new_spanned(attr, "validation rules belong on input fields");
        let syn::Meta::List(list) = &attr.meta else {
            return Err(rules_error());
        };
        list.parse_nested_meta(|meta| {
            let who = if meta.path.is_ident("anyone") {
                Some(Authorize::Anyone)
            } else if meta.path.is_ident("authenticated") {
                Some(Authorize::Authenticated)
            } else if meta.path.is_ident("authorize") {
                let arguments;
                syn::parenthesized!(arguments in meta.input);
                Some(arguments.parse()?)
            } else {
                None
            };
            if let Some(who) = who {
                if authorize.is_some() {
                    return Err(meta.error("the input already says who may submit it"));
                }
                authorize = Some(who);
                return Ok(());
            }
            if meta.path.is_ident("rules") {
                if rules.is_some() {
                    return Err(meta.error("the input already declares a rules function"));
                }
                rules = Some(meta.value()?.parse::<syn::Path>()?);
                return Ok(());
            }
            if !meta.path.is_ident("form") {
                return Err(unknown_setting(&meta.path).unwrap_or_else(rules_error));
            }
            if form.is_some() {
                return Err(meta.error("the form is already named"));
            }
            let name = meta.value()?.parse::<LitStr>()?;
            if name.value().is_empty() {
                return Err(syn::Error::new_spanned(name, "the form needs a name"));
            }
            form = Some(name);
            Ok(())
        })?;
    }
    let form = form.map(|form| {
        quote! {
            fn form() -> &'static str {
                #form
            }
        }
    });
    if let Some(callback) = &rules
        && authorize.is_none()
    {
        return Err(syn::Error::new_spanned(
            callback,
            "`rules` needs `anyone`, `authenticated`, or `authorize(...)` to say who may submit the input",
        ));
    }
    Ok(Settings { form, authorize, rules })
}

/// The error for a lowercase name that is neither a struct setting nor a field's rule or setting.
fn unknown_setting(path: &syn::Path) -> Option<syn::Error> {
    let name = path.get_ident()?.to_string();
    let field_only = BUILTINS
        .iter()
        .map(|rule| rule.name)
        .chain(FIELD_SETTINGS)
        .any(|known| known == name);
    if field_only || !name.starts_with(|c: char| c.is_ascii_lowercase()) {
        return None;
    }
    let help = match closest(&name, STRUCT_SETTINGS.into_iter()) {
        Some(setting) => format!("did you mean `{setting}`?"),
        None => {
            "the struct takes `form = \"...\"`, `anyone`, `authenticated`, `authorize(...)`, or `rules = Self::rules`"
                .to_owned()
        }
    };
    Some(syn::Error::new_spanned(
        path,
        format!("unknown struct setting `{name}`; {help}"),
    ))
}
