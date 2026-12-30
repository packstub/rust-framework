use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};
use syn::ext::IdentExt;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::token::Comma;
use syn::{Data, DeriveInput, Field, Fields, Ident};

/// The fields `Authenticatable` and `MustVerifyEmail` read, each found by `#[auth(..)]` or else by
/// its name. Both derives share the attribute, so each accepts the other's roles.
#[derive(Clone, Copy, PartialEq)]
enum Role {
    Id,
    Password,
    RememberToken,
    TwoFactor,
    Username,
    Email,
    EmailVerifiedAt,
}

impl Role {
    const ALL: [Self; 7] = [
        Self::Id,
        Self::Password,
        Self::RememberToken,
        Self::TwoFactor,
        Self::Username,
        Self::Email,
        Self::EmailVerifiedAt,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Id => "id",
            Self::Password => "password",
            Self::RememberToken => "remember_token",
            Self::TwoFactor => "two_factor",
            Self::Username => "username",
            Self::Email => "email",
            Self::EmailVerifiedAt => "email_verified_at",
        }
    }

    /// What a derive needs the field for, and how to point at the field that holds it.
    fn description(self) -> (&'static str, &'static str) {
        match self {
            Self::Id => ("the user's ID", "the ID field"),
            Self::Password => ("the user's password hash", "the hash field"),
            Self::RememberToken => ("the user's remember token", "the token field"),
            Self::TwoFactor => ("the user's two-factor credentials", "the credentials field"),
            Self::Username => ("the user's username", "the username field"),
            Self::Email => ("the user's email address", "the address field"),
            Self::EmailVerifiedAt => ("when the user verified their email", "the field"),
        }
    }
}

/// A user struct's fields, and the roles `#[auth(..)]` gives them.
struct UserFields<'a> {
    derive: &'static str,
    user: &'a Ident,
    fields: &'a Punctuated<Field, Comma>,
    marked: Vec<(Role, &'a Field)>,
}

impl<'a> UserFields<'a> {
    fn of(user: &'a DeriveInput, derive: &'static str) -> syn::Result<Self> {
        let named = match &user.data {
            Data::Struct(data) => match &data.fields {
                Fields::Named(fields) => Some(&fields.named),
                _ => None,
            },
            _ => None,
        };
        let Some(fields) = named else {
            return Err(syn::Error::new_spanned(
                &user.ident,
                format!("`{derive}` requires a struct with named fields"),
            ));
        };

        let mut marked: Vec<(Role, &Field)> = Vec::new();
        for field in fields {
            for role in roles(field)? {
                if marked.iter().any(|(other, _)| *other == role) {
                    return Err(syn::Error::new_spanned(
                        field,
                        format!("only one field can be `#[auth({})]`", role.name()),
                    ));
                }
                marked.push((role, field));
            }
        }

        Ok(Self {
            derive,
            user: &user.ident,
            fields,
            marked,
        })
    }

    /// The field marked with the role.
    fn marked(&self, role: Role) -> Option<&'a Field> {
        self.marked
            .iter()
            .find(|(other, _)| *other == role)
            .map(|(_, field)| *field)
    }

    /// The field marked with the role, or else the field named after it.
    fn find(&self, role: Role) -> Option<&'a Field> {
        self.marked(role).or_else(|| {
            self.fields
                .iter()
                .find(|field| field.ident.as_ref().is_some_and(|ident| ident == role.name()))
        })
    }

    /// The field marked with the role, or else the field named after it, or an error that asks for
    /// one.
    fn require(&self, role: Role) -> syn::Result<&'a Field> {
        self.find(role).ok_or_else(|| {
            let name = role.name();
            let article = if name.starts_with(['a', 'e', 'i', 'o', 'u']) {
                "an"
            } else {
                "a"
            };
            let (need, field) = role.description();
            syn::Error::new_spanned(
                self.user,
                format!(
                    "`{}` needs {need}: add {article} `{name}` field, or mark {field} with `#[auth({name})]`",
                    self.derive
                ),
            )
        })
    }
}

pub(crate) fn expand(user: DeriveInput) -> syn::Result<TokenStream> {
    let name = &user.ident;
    let fields = UserFields::of(&user, "Authenticatable")?;

    let id = fields.require(Role::Id)?;
    let password = fields.require(Role::Password)?;
    let remember_token = fields.require(Role::RememberToken)?;
    let email = fields
        .find(Role::Email)
        .map(|field| field_name(field).unraw().to_string());
    // Only a marked field is the username, so a `username` handle beside `email` doesn't replace it...
    let username = fields
        .marked(Role::Username)
        .map(|field| field_name(field).unraw().to_string())
        .or_else(|| email.clone());
    let (login_field, username) = match username {
        Some(name) => (
            quote!(const LOGIN_FIELD: &'static str = #name;),
            quote!(::core::option::Option::Some(#name)),
        ),
        None => (quote!(), quote!(::core::option::Option::None)),
    };
    let email = match email {
        Some(name) => quote!(::core::option::Option::Some(#name)),
        None => quote!(::core::option::Option::None),
    };

    let id_type = &id.ty;
    let id = field_name(id);
    let password_field = field_name(password).unraw().to_string();
    let (password, set_password) = {
        let field = field_name(password);
        let span = password.ty.span();
        (
            quote_spanned!(span=> ::laravel::auth::__private::PasswordField::password(&self.#field)),
            quote_spanned!(span=> ::laravel::auth::__private::PasswordField::set_password(&mut self.#field, __laravel_password)),
        )
    };
    let remember_token_field = field_name(remember_token).unraw().to_string();
    let remember_token = {
        let field = field_name(remember_token);
        let span = remember_token.ty.span();
        quote_spanned!(span=> ::laravel::auth::__private::RememberTokenField::remember_token(&self.#field))
    };
    let (impl_generics, type_generics, where_clause) = user.generics.split_for_impl();

    let mut credentials = quote!();
    let mut two_factor = quote!();
    if let Some(field) = fields.find(Role::TwoFactor) {
        let field = field_name(field);
        let column = field.unraw().to_string();
        let account = field_name(match fields.marked(Role::Username) {
            Some(username) => username,
            None => fields.require(Role::Email)?,
        });
        credentials = quote! {
            const TWO_FACTOR_FIELD: Option<&'static str> = Some(#column);

            fn two_factor(&self) -> Option<&::laravel::auth::TwoFactorCredentials> {
                self.#field.as_deref()
            }
        };
        two_factor = quote! {
            #[automatically_derived]
            impl #impl_generics ::laravel::auth::TwoFactorAuthenticatable for #name #type_generics #where_clause {
                fn two_factor_account(&self) -> &str { &self.#account }
            }
        };
    }

    Ok(quote! {
        #two_factor

        #[automatically_derived]
        impl #impl_generics ::laravel::auth::Authenticatable for #name #type_generics #where_clause {
            type Id = #id_type;

            #login_field
            #credentials

            fn auth_id(&self) -> #id_type {
                ::std::clone::Clone::clone(&self.#id)
            }

            fn auth_password(&self) -> ::std::option::Option<&::laravel::hash::PasswordHash> {
                #password
            }

            fn remember_token(&self) -> ::std::option::Option<&str> {
                #remember_token
            }
        }

        #[automatically_derived]
        impl #impl_generics #name #type_generics #where_clause {
            /// Whether the current request's personal access token grants `scope` to this user.
            ///
            /// Returns `true` for browser sessions and calls outside a token-authenticated request.
            #[must_use]
            pub fn token_can(&self, scope: impl ::std::convert::AsRef<str>) -> bool {
                ::laravel::auth::Authenticatable::token_can(self, scope)
            }
        }

        #[automatically_derived]
        impl #impl_generics ::laravel::auth::__private::DerivedAuthenticatable for #name #type_generics #where_clause {
            const USERNAME: ::std::option::Option<&'static str> = #username;
            const EMAIL: ::std::option::Option<&'static str> = #email;
            const PASSWORD: &'static str = #password_field;
            const REMEMBER_TOKEN: &'static str = #remember_token_field;

            fn set_password(&mut self, __laravel_password: ::laravel::hash::PasswordHash) {
                #set_password
            }
        }
    })
}

pub(crate) fn expand_must_verify_email(user: DeriveInput) -> syn::Result<TokenStream> {
    let name = &user.ident;
    let fields = UserFields::of(&user, "MustVerifyEmail")?;
    if !user.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &user.generics,
            "`MustVerifyEmail` registers the user type with the session guard, so it can't be derived for a \
             generic struct",
        ));
    }

    let email = fields.require(Role::Email)?;
    let verified_at = fields.require(Role::EmailVerifiedAt)?;

    let email = {
        let field = field_name(email);
        quote_spanned!(email.ty.span()=> ::core::convert::AsRef::<str>::as_ref(&self.#field))
    };
    let verified_field = field_name(verified_at);
    let verified = quote_spanned!(verified_at.ty.span()=>
        ::laravel::auth::__private::EmailVerifiedField::verified(&self.#verified_field)
    );
    let verify = quote_spanned!(verified_at.ty.span()=>
        ::laravel::auth::__private::EmailVerifiedField::verify(&mut __laravel_user.#verified_field)
    );

    Ok(quote! {
        #[automatically_derived]
        impl ::laravel::auth::MustVerifyEmail for #name {
            fn email_for_verification(&self) -> &str {
                #email
            }

            fn has_verified_email(&self) -> bool {
                #verified
            }
        }

        #[automatically_derived]
        impl ::laravel::auth::__private::DerivedMustVerifyEmail for #name {}

        ::laravel::__inventory::submit! {
            ::laravel::auth::__VerifiedUser {
                user: ::core::any::TypeId::of::<#name>,
                verified: |__laravel_user| {
                    ::core::option::Option::is_some_and(
                        <dyn ::core::any::Any>::downcast_ref::<#name>(__laravel_user),
                        <#name as ::laravel::auth::MustVerifyEmail>::has_verified_email,
                    )
                },
                verify: |__laravel_user| {
                    if let ::core::option::Option::Some(__laravel_user) = <dyn ::core::any::Any>::downcast_mut::<#name>(__laravel_user) {
                        #verify
                    }
                },
            }
        }
    })
}

/// The roles a field's `#[auth(..)]` attributes give it.
fn roles(field: &Field) -> syn::Result<Vec<Role>> {
    let mut roles = Vec::new();
    for attribute in field.attrs.iter().filter(|attribute| attribute.path().is_ident("auth")) {
        attribute.parse_nested_meta(|meta| {
            let Some(role) = Role::ALL.into_iter().find(|role| meta.path.is_ident(role.name())) else {
                return Err(meta.error(
                    "expected `id`, `password`, `remember_token`, `two_factor`, `username`, `email`, or `email_verified_at`",
                ));
            };
            roles.push(role);
            Ok(())
        })?;
    }

    Ok(roles)
}

fn field_name(field: &Field) -> &Ident {
    field.ident.as_ref().expect("named fields have names")
}
