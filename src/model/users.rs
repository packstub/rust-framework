//! The user provider for a model that derives `Authenticatable`.

use std::any::type_name;
use std::fmt;
use std::marker::PhantomData;
use std::panic::Location;
use std::sync::Arc;

use super::query::{__query, key_is, query_of};
use super::write::key_of;
use super::{Field, FillValue, Model, save};
use crate::Result;
use crate::auth::__private::DerivedAuthenticatable;
use crate::auth::{Authenticatable, TwoFactorCredentials, TwoFactorUpdate, UserProvider};
use crate::container::Container;
use crate::crypt::Encrypted;
use crate::db::{Builder, Source, Values, col};
use crate::hash::PasswordHash;

/// The [`UserProvider`] for a model that derives [`Authenticatable`](trait@Authenticatable).
///
/// The session guard uses the model's queries to find users. Register the provider in
/// `with_auth`:
///
/// ```no_run
/// use laravel::auth::{Authenticatable, RememberToken};
/// use laravel::hash::PasswordHash;
/// use laravel::model::{self, model};
///
/// #[model]
/// #[derive(Authenticatable)]
/// pub struct User {
///     pub id: i64,
///     pub email: String,
///     #[serde(skip)]
///     pub password: PasswordHash,
///     #[serde(skip)]
///     pub remember_token: Option<RememberToken>,
/// }
///
/// laravel::Application::configure().with_auth(|auth, _| {
///     auth.session::<model::Users<User>>();
/// });
/// ```
///
/// The provider finds a logged-in user by the model's key. It finds a user who is logging in by
/// the `email` field, or by the field marked `#[auth(username)]`. A model with neither field
/// doesn't compile:
///
/// ```compile_fail,E0080
/// # use laravel::auth::{Authenticatable, RememberToken};
/// # use laravel::hash::PasswordHash;
/// # use laravel::model::{self, model};
/// #[model]
/// #[derive(Authenticatable)]
/// pub struct User {
///     pub id: i64,
///     pub username: String,
///     #[serde(skip)]
///     pub password: PasswordHash,
///     #[serde(skip)]
///     pub remember_token: Option<RememberToken>,
/// }
///
/// laravel::Application::configure().with_auth(|auth, _| {
///     auth.session::<model::Users<User>>();
/// });
/// ```
///
/// When the provider saves a new password or an email verification, it updates the model the same
/// way `update!` does. It runs the `updating` hook, sets `updated_at`, and dispatches
/// [`Updated`](super::Updated). Remember tokens and two-factor credentials are conditional
/// writes. They run no model hooks, dispatch no model events, and leave `updated_at` unchanged.
///
/// The provider doesn't restrict which users may log in. To keep some users out, such as
/// suspended accounts, implement [`UserProvider`] for your own service using the model's queries.
pub struct Users<M>(PhantomData<fn() -> M>);

impl<M> fmt::Debug for Users<M> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Users<{}>", type_name::<M>())
    }
}

impl<M> UserProvider for Users<M>
where
    M: Model + Authenticatable<Id = <M as Model>::Key> + DerivedAuthenticatable,
{
    type User = M;

    async fn find(&self, id: &M::Key) -> Result<Option<M>> {
        __query::<M>().use_write_connection().find(id.clone()).await
    }

    async fn find_for_login(&self, login: &str) -> Result<Option<M>> {
        let field = const {
            match M::USERNAME {
                Some(field) => field,
                None => panic!(
                    "`model::Users` finds users by their username: add an `email` field, or mark the username field \
                     with `#[auth(username)]`"
                ),
            }
        };

        find_by_field::<M>(field, "username", login).await
    }

    async fn find_by_email(&self, email: &str) -> Result<Option<M>> {
        let Some(field) = M::EMAIL else {
            return Err(crate::error::fail(format!(
                "`model::Users` finds `{}` by email for password resets: add an `email` field, or mark the email \
                 field with `#[auth(email)]`",
                M::META.name
            )));
        };

        find_by_field::<M>(field, "email", email).await
    }

    async fn update_password(&self, user: &M, password: &PasswordHash) -> Result<()> {
        let mut updated = user.clone();
        updated.set_password(password.clone());

        save(&mut updated, key_of(user), user.clone(), Vec::new(), Location::caller()).await
    }

    async fn update_remember_token(&self, user: &M, token: &str) -> Result<()> {
        let remember = column::<M>(M::REMEMBER_TOKEN, "remember token")?;

        Builder::<()>::new(query_of(user).on, Source::from(M::META.table))
            .filter(key_is::<M>(key_of(user)))
            .filter(col(remember.name).eq((remember.value)(user)))
            .update(Values::new().set(remember.name, token.to_owned()))
            .await?;
        Ok(())
    }

    async fn update_two_factor(&self, user: &M, update: TwoFactorUpdate<'_>) -> Result<Option<M>> {
        let field = M::TWO_FACTOR_FIELD
            .ok_or_else(|| crate::error::fail(format!("`{}` needs a two-factor column", M::META.name)))?;
        let factor = column::<M>(field, "two-factor")?;
        let password = column::<M>(M::PASSWORD, "password")?;
        let remember = column::<M>(M::REMEMBER_TOKEN, "remember token")?;
        let (credentials, values) = match update {
            TwoFactorUpdate::Store(credentials) => (Some(credentials), Values::new()),
            TwoFactorUpdate::Disable(token) => (None, Values::new().set(remember.name, token.as_str().to_owned())),
        };
        let encrypted = FillValue::<Option<Encrypted<TwoFactorCredentials>>>::fill(credentials).await?;

        let changed = Builder::<()>::new(query_of(user).on, Source::from(M::META.table))
            .filter(key_is::<M>(key_of(user)))
            .filter(col(password.name).eq((password.value)(user)))
            .filter(col(factor.name).eq((factor.value)(user)))
            .update(values.set(factor.name, encrypted))
            .await?;
        if changed == 0 {
            return Ok(None);
        }

        let updated = self.find(&user.auth_id()).await?;
        Ok(updated.filter(|fresh| fresh.auth_password() == user.auth_password() && fresh.two_factor() == credentials))
    }

    async fn mark_email_as_verified(&self, user: &M) -> Result<()> {
        let Some(verify) = crate::auth::verify_of::<M>() else {
            return Err(crate::error::fail(format!(
                "`{}` doesn't derive `MustVerifyEmail`",
                type_name::<M>()
            )));
        };
        let mut updated = user.clone();
        verify(&mut updated);

        save(&mut updated, key_of(user), user.clone(), Vec::new(), Location::caller()).await
    }

    fn __id_column() -> &'static str {
        M::META.key.name()
    }

    fn __resolve(_: Container) -> impl Future<Output = Result<Arc<Self>>> + Send {
        std::future::ready(Ok(Arc::new(Self(PhantomData))))
    }
}

fn column<M: Model>(field: &str, kind: &str) -> Result<&'static Field<M>> {
    M::META
        .columns
        .iter()
        .find(|column| column.field == field)
        .ok_or_else(|| crate::error::fail(format!("`{}`'s {kind} field, `{field}`, isn't a column", M::META.name)))
}

async fn find_by_field<M: Model>(field: &str, kind: &str, value: &str) -> Result<Option<M>> {
    let column = column::<M>(field, kind)?;

    __query::<M>()
        .use_write_connection()
        .filter(col(format!("{}.{}", M::META.table, column.name)).eq(value.to_owned()))
        .first()
        .await
}
