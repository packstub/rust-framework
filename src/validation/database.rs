use std::panic::Location;

use futures_util::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::messages::{Message, MessageInternals as _};
use super::{DatabaseRule, Field, FieldInternals as _, InputValue, Rule, RuleInternals as _};
use crate::db::AssertSqlSafe;
use crate::db::identifier::{is_identifier_path, quote};
use crate::db::{self, Condition, Driver, Expr, IntoCondition, IntoExpr, col};
use crate::error::ErrorInternals as _;
use crate::http::Request;
use crate::model::Model;
use crate::routing::RouteModel;

/// The builder that [`Rule::unique`](DatabaseRules::unique) and
/// [`Rule::unique_in`](DatabaseRules::unique_in) return. Use it to choose a row to skip and to
/// filter the rows the rule checks. It converts into a [`Rule`](super::Rule).
///
/// ```
/// use laravel::db::col;
/// use laravel::validation::{DatabaseRules, Rule, Rules};
///
/// let rules = Rules::new().field(
///     "email",
///     [Rule::unique_in::<String>("users", "email")
///         .ignore_user()
///         .filter(col("deleted_at").is_null())],
/// );
/// ```
#[derive(Clone, Debug)]
pub struct Unique {
    lookup: Lookup,
    ignore: Option<Ignore>,
    /// The column that holds the skipped row's ID, when the rule names one.
    ignore_column: Option<String>,
}

/// The builder that [`Rule::exists`](DatabaseRules::exists) and
/// [`Rule::exists_in`](DatabaseRules::exists_in) return. Use it to filter the rows the rule
/// accepts. It converts into a [`Rule`](super::Rule).
///
/// ```
/// use laravel::db::col;
/// use laravel::validation::{DatabaseRules, Rule, Rules};
///
/// let rules = Rules::new().field(
///     "category_id",
///     [Rule::exists_in::<i64>("categories", "id").filter(col("active"))],
/// );
/// ```
#[derive(Clone, Debug)]
pub struct Exists(Lookup);

#[derive(Clone, Debug)]
struct Lookup {
    table: String,
    column: String,
    /// The connection to look on, or `None` for the default connection.
    connection: Option<&'static str>,
    /// The conditions a row must also meet, each added by a `filter` call.
    filters: Vec<Condition>,
    /// The conditions that read route parameters, built for each request.
    route_filters: Vec<RouteCondition>,
    bind: fn(&InputValue) -> Result<db::Value<'static>, Message>,
    /// Where the application declared the rule, which its errors point to.
    declared: &'static Location<'static>,
    message: Option<String>,
}

/// A `filter = ..` condition that reads the request's route models, as `#[validate]` writes it.
#[doc(hidden)]
pub type RouteCondition = for<'r> fn(&'r Request) -> BoxFuture<'r, crate::Result<Option<Condition>>>;

/// The key of the `P` that the route parameter `parameter` names, which `route::<P>("parameter")` in
/// a `filter = ..` condition reads. It keeps the key's type, so a typed column compares only with
/// a key of its own type. The request finds each record once, as route model binding does.
#[doc(hidden)]
pub async fn route_key<P: Model + RouteModel>(request: &Request, parameter: &str) -> crate::Result<<P as Model>::Key> {
    let model: P = request.model(parameter).await?;

    Ok(P::META.key.get(&model).clone())
}

/// The key column of the `P` that the route parameter names, and its key, for
/// [`Unique::ignore_route`].
type RouteModelKey = for<'r> fn(&'r Request, &'r str) -> BoxFuture<'r, crate::Result<(&'static str, Expr)>>;

fn route_model_key<'r, P: Model + RouteModel>(
    request: &'r Request,
    parameter: &'r str,
) -> BoxFuture<'r, crate::Result<(&'static str, Expr)>> {
    Box::pin(async move {
        Ok((
            P::META.key.name(),
            route_key::<P>(request, parameter).await?.into_expr(),
        ))
    })
}

/// Where a [`Unique`] rule finds the ID of the row it skips.
#[derive(Clone, Debug)]
enum Ignore {
    User,
    Route(String, RouteModelKey),
    Id(db::Value<'static>),
}

/// The ID of the row to skip. The rule compares text from the request with the column as text, so
/// it matches integer, UUID, and text keys. It compares a typed ID, and a route model's key, with the
/// column directly.
enum Ignored {
    Text(String),
    Value(db::Value<'static>),
    Key(Expr),
}

impl Unique {
    #[track_caller]
    fn new<T: DeserializeOwned + Into<db::Value<'static>>>(
        table: String,
        column: String,
        connection: Option<&'static str>,
    ) -> Self {
        Self {
            lookup: Lookup::new::<T>(table, column, connection),
            ignore: None,
            ignore_column: None,
        }
    }

    /// Skips the row with this ID, such as the team a handler is updating. A null ID, such as
    /// `None::<i64>`, skips no row.
    ///
    /// ```
    /// use laravel::validation::{DatabaseRules, Rule};
    ///
    /// # let team_id = 7_i64;
    /// let rule = Rule::unique_in::<String>("teams", "name").ignore(team_id);
    /// ```
    #[must_use]
    pub fn ignore<'a>(mut self, id: impl Into<db::Value<'a>>) -> Self {
        let id = id.into().into_owned();
        self.ignore = (!is_null(&id)).then_some(Ignore::Id(id));
        self
    }

    /// Skips the logged-in user's row, so a user can keep their own email address. For a guest,
    /// the rule skips no row.
    ///
    /// When the session guard finds users with [`model::Users`](crate::model::Users), the rule
    /// finds the row by the user model's key column. Otherwise, it finds the row by `id`.
    #[must_use]
    pub fn ignore_user(mut self) -> Self {
        self.ignore = Some(Ignore::User);
        self
    }

    /// Skips the row of the `P` that this route parameter names, such as `team` in
    /// `/teams/{team}`, by `P`'s key column.
    ///
    /// The rule finds the model the same way route model binding does, once per request. So it
    /// works when the route finds the model by another column, such as a slug.
    ///
    /// ```no_run
    /// # use laravel::model::model;
    /// # #[model(route_key = "slug")] pub struct Team { pub id: i64, pub slug: String }
    /// use laravel::validation::{DatabaseRules, Rule};
    ///
    /// let rule = Rule::unique_in::<String>("teams", "name").ignore_route::<Team>("team");
    /// ```
    #[must_use]
    pub fn ignore_route<P: Model + RouteModel>(mut self, parameter: impl Into<String>) -> Self {
        self.ignore = Some(Ignore::Route(parameter.into(), route_model_key::<P>));
        self
    }

    /// [`ignore_route`](Self::ignore_route) for the model that `column` belongs to, which
    /// `unique(Team::name, ignore = route("team"))` writes.
    #[doc(hidden)]
    #[must_use]
    pub fn __ignore_route_of<P: Model + RouteModel, C>(
        self,
        _column: crate::model::Column<P, C>,
        parameter: Option<&str>,
    ) -> Self {
        self.ignore_route::<P>(parameter.unwrap_or(P::PARAMETER))
    }

    /// Finds the skipped row by this column, such as `uuid` or `slug`, instead of `id` or the user
    /// model's key column. The rule compares the column with the ID as given.
    #[must_use]
    pub fn ignore_column(mut self, column: impl Into<String>) -> Self {
        self.ignore_column = Some(column.into());
        self
    }

    /// Checks only the rows that meet `condition`, such as the rows of one team. Like
    /// [`Builder::filter`](crate::db::Builder::filter), each call adds a condition that must also
    /// hold. A `None` condition adds nothing.
    ///
    /// ```
    /// use laravel::db::col;
    /// use laravel::validation::{DatabaseRules, Rule};
    ///
    /// # let team_id = 7_i64;
    /// let rule = Rule::unique_in::<String>("members", "email").filter(col("team_id").eq(team_id));
    /// ```
    #[must_use]
    pub fn filter(mut self, condition: impl IntoCondition) -> Self {
        self.lookup.filters.extend(condition.into_condition());
        self
    }

    /// Replaces the message this rule reports when the value is already taken.
    #[must_use]
    pub fn message(mut self, message: impl Into<String>) -> Self {
        self.lookup.message = Some(message.into());
        self
    }

    #[doc(hidden)]
    #[must_use]
    pub fn __filter_route(mut self, condition: RouteCondition) -> Self {
        self.lookup.route_filters.push(condition);
        self
    }

    async fn taken(&self, field: &Field<'_>) -> crate::Result<Option<Message>> {
        let value = match self.lookup.value(field) {
            Some(Ok(value)) => value,
            Some(Err(message)) => return Ok(Some(message)),
            None => return Ok(None),
        };
        let named = self.ignore_column.as_deref();
        let ignored = match &self.ignore {
            None => None,
            Some(Ignore::Id(id)) => Some((named.unwrap_or("id"), Ignored::Value(id.clone()))),
            Some(Ignore::User) => crate::auth::user_id(field.request("unique")?)
                .await?
                .map(|(id, column)| id_text(&id).map(|id| (named.unwrap_or(column), Ignored::Text(id))))
                .transpose()?,
            Some(Ignore::Route(parameter, key)) => {
                let (column, key) = key(field.request("unique")?, parameter).await?;
                Some((named.unwrap_or(column), Ignored::Key(key)))
            }
        };

        let filters = self.lookup.route_filters(field, "unique").await?;
        let taken = self.lookup.find(value, filters, ignored).await?;

        Ok(taken.then(|| Message::rule("unique")))
    }
}

impl Exists {
    #[track_caller]
    fn new<T: DeserializeOwned + Into<db::Value<'static>>>(
        table: String,
        column: String,
        connection: Option<&'static str>,
    ) -> Self {
        Self(Lookup::new::<T>(table, column, connection))
    }

    /// Accepts only the rows that meet `condition`, such as categories that aren't archived. Like
    /// [`Builder::filter`](crate::db::Builder::filter), each call adds a condition that must also
    /// hold. A `None` condition adds nothing.
    ///
    /// ```
    /// use laravel::db::col;
    /// use laravel::validation::{DatabaseRules, Rule};
    ///
    /// let rule = Rule::exists_in::<i64>("categories", "id").filter(col("archived_at").is_null());
    /// ```
    #[must_use]
    pub fn filter(mut self, condition: impl IntoCondition) -> Self {
        self.0.filters.extend(condition.into_condition());
        self
    }

    /// Replaces the message this rule reports when no matching row exists.
    #[must_use]
    pub fn message(mut self, message: impl Into<String>) -> Self {
        self.0.message = Some(message.into());
        self
    }

    #[doc(hidden)]
    #[must_use]
    pub fn __filter_route(mut self, condition: RouteCondition) -> Self {
        self.0.route_filters.push(condition);
        self
    }

    async fn missing(&self, field: &Field<'_>) -> crate::Result<Option<Message>> {
        let value = match self.0.value(field) {
            Some(Ok(value)) => value,
            Some(Err(message)) => return Ok(Some(message)),
            None => return Ok(Some(Message::rule("exists"))),
        };

        let filters = self.0.route_filters(field, "exists").await?;
        let found = self.0.find(value, filters, None).await?;

        Ok((!found).then(|| Message::rule("exists")))
    }
}

impl Lookup {
    #[track_caller]
    fn new<T: DeserializeOwned + Into<db::Value<'static>>>(
        table: String,
        column: String,
        connection: Option<&'static str>,
    ) -> Self {
        Self {
            table,
            column,
            connection,
            filters: Vec::new(),
            route_filters: Vec::new(),
            bind: |value| value.deserialize::<T>().map(Into::into),
            declared: Location::caller(),
            message: None,
        }
    }

    fn value(&self, field: &Field<'_>) -> Option<Result<db::Value<'static>, Message>> {
        if let Some(raw) = field.value {
            return Some((self.bind)(raw));
        }
        field.decoded_input_value().as_ref().map(self.bind)
    }

    /// The conditions of the filters that read route parameters, for this request.
    async fn route_filters(&self, field: &Field<'_>, rule: &str) -> crate::Result<Vec<Condition>> {
        let mut conditions = Vec::new();
        for filter in &self.route_filters {
            conditions.extend(filter(field.request(rule)?).await?);
        }

        Ok(conditions)
    }

    /// Whether a row that meets the filters, and `route_filters`, has the value, other than the one
    /// whose `column` holds the ignored ID. The comparison is null-safe, so rows with a null key
    /// still count.
    async fn find(
        &self,
        value: db::Value<'static>,
        route_filters: Vec<Condition>,
        ignored: Option<(&str, Ignored)>,
    ) -> crate::Result<bool> {
        let ignore_column = ignored.as_ref().map(|(column, _)| *column);
        for identifier in [self.table.as_str(), &self.column].into_iter().chain(ignore_column) {
            if !is_identifier_path(identifier) {
                return Err(crate::error::fail(format!(
                    "`{identifier}` isn't a table or column name for a database validation rule"
                )));
            }
        }

        let connection = match self.connection {
            Some(name) => db::connection(name)?,
            None => db::default_connection()?,
        };
        let driver = connection.driver();
        if !holds(driver, &value) {
            return Ok(false);
        }
        let skipped = ignored.and_then(|(column, ignored)| match ignored {
            Ignored::Text(id) => {
                let id = db::Value::Text(Some(id.into()));
                holds(driver, &id).then(|| text(driver, column).is_distinct_from(id))
            }
            Ignored::Value(id) => holds(driver, &id).then(|| col(column).is_distinct_from(id)),
            Ignored::Key(key) => Some(col(column).is_distinct_from(key)),
        });

        let query = connection
            .table(self.table.as_str())
            .filter(col(&self.column).eq(value))
            .filter(skipped);

        self.filters
            .iter()
            .cloned()
            .chain(route_filters)
            .fold(query, db::Builder::filter)
            .exists()
            .await
    }
}

/// A column cast to text, so an ID from the request matches integer, UUID, and text keys.
fn text(driver: Driver, column: &str) -> Expr {
    let text = match driver {
        Driver::MySql | Driver::MariaDb => "char",
        _ => "text",
    };

    db::expr(db::raw!(AssertSqlSafe(format!(
        "cast({} as {text})",
        quote(driver, column)
    ))))
}

/// Whether the driver can bind the value. One it can't, such as an unsigned integer above
/// `i64::MAX` on PostgreSQL, isn't in any column, so the lookup skips the query instead of failing,
/// and an ignored ID it can't bind skips no row.
fn holds(driver: Driver, value: &db::Value<'_>) -> bool {
    match (value, driver) {
        (db::Value::UnsignedInteger(Some(value)), Driver::Postgres | Driver::Sqlite) => i64::try_from(*value).is_ok(),
        (db::Value::Text(Some(text)), Driver::Postgres) => !text.contains('\0'),
        _ => true,
    }
}

fn is_null(value: &db::Value<'_>) -> bool {
    matches!(
        value,
        db::Value::Boolean(None)
            | db::Value::SmallInteger(None)
            | db::Value::Integer(None)
            | db::Value::BigInteger(None)
            | db::Value::UnsignedInteger(None)
            | db::Value::Real(None)
            | db::Value::Double(None)
            | db::Value::Text(None)
            | db::Value::Binary(None)
            | db::Value::Date(None)
            | db::Value::Time(None)
            | db::Value::DateTime(None)
            | db::Value::Timestamp(None)
            | db::Value::Decimal(None)
            | db::Value::Json(None)
            | db::Value::Uuid(None)
            | db::Value::Ulid(None)
            | db::Value::Vector(None)
    )
}

fn id_text(id: &Value) -> crate::Result<String> {
    match id {
        Value::String(id) => Ok(id.clone()),
        Value::Number(id) => Ok(id.to_string()),
        _ => Err(crate::error::fail(
            "the `unique` rule ignores the user's row by ID, so the ID must serialize as a number or string",
        )),
    }
}

/// The rules that query the database: [`Rule::unique`](DatabaseRules::unique) and
/// [`Rule::exists`](DatabaseRules::exists) for a model's column, and
/// [`Rule::unique_in`](DatabaseRules::unique_in) and [`Rule::exists_in`](DatabaseRules::exists_in)
/// for a table without a model. The prelude imports this trait.
///
/// ```
/// use laravel::validation::{DatabaseRules, Rule};
///
/// let rule = Rule::unique_in::<String>("users", "email");
/// ```
pub trait DatabaseRules {
    /// Requires a value that no row of the model's table has in `column`, such as an email address
    /// that no other user has. The rule queries the model's connection.
    ///
    /// The rule decodes the submitted value as the column's type and binds it, so form text such as
    /// `"42"` matches an integer column. In a derive attribute, the rule decodes the value as the
    /// field's type instead, and a field whose type doesn't compare with the column's type doesn't
    /// compile. If the value doesn't decode, the rule passes, and the field reports its type error.
    /// A value the database can't store, such as a `u64` above `i64::MAX` on PostgreSQL, matches no
    /// row, so `unique` passes and `exists` fails without a query. Text comparisons follow the
    /// column's collation.
    ///
    /// In a derive attribute, `unique(User::email, ignore = user)` calls
    /// [`ignore_user`](Unique::ignore_user), and `unique(Team::name, ignore = route("team"))`
    /// calls [`ignore_route`](Unique::ignore_route) for the column's model. `ignore = route` uses
    /// the model's name in snake case, such as `{team}` for `Team`.
    /// `ignore = user("uuid")` also calls [`ignore_column`](Unique::ignore_column).
    ///
    /// The constructor returns the [`Unique`] builder, which can skip a row and filter the rows
    /// the rule checks. To list the rule with other rules, pass the rules as a tuple.
    ///
    /// ```no_run
    /// # use laravel::model::model;
    /// # #[model] pub struct User { pub id: i64, pub email: String }
    /// use laravel::validation::{DatabaseRules, Rule, Rules};
    ///
    /// let rules = Rules::new().field(
    ///     "email",
    ///     (Rule::required(), Rule::email(), Rule::unique(User::email).ignore_user()),
    /// );
    /// ```
    #[track_caller]
    fn unique<M, C>(column: crate::model::Column<M, C>) -> Unique
    where
        M: Model,
        C: DeserializeOwned + Into<db::Value<'static>>;

    /// Requires a value that some row of the model's table has in `column`, such as the ID of a
    /// category that exists. The rule queries the model's connection and decodes the value as the
    /// column's type. If the value doesn't decode as that type, the rule fails with the type error
    /// without querying the database.
    ///
    /// The constructor returns the [`Exists`] builder, which can filter the rows the rule accepts.
    /// To list the rule with other rules, pass the rules as a tuple.
    ///
    /// ```no_run
    /// # use laravel::model::model;
    /// # #[model] pub struct Category { pub id: i64 }
    /// use laravel::validation::{DatabaseRules, Rule, Rules};
    ///
    /// let rules = Rules::new().field("category_id", (Rule::required(), Rule::exists(Category::id)));
    /// ```
    ///
    /// In a derive attribute, a field whose type differs from the column's type doesn't compile:
    ///
    /// ```compile_fail
    /// # use laravel::model::model;
    /// # #[model] pub struct Category { pub id: i64 }
    /// #[derive(serde::Deserialize, laravel::validation::Validate)]
    /// struct StorePost {
    ///     #[validate(exists(Category::id))]
    ///     category_id: String,
    /// }
    /// ```
    #[track_caller]
    fn exists<M, C>(column: crate::model::Column<M, C>) -> Exists
    where
        M: Model,
        C: DeserializeOwned + Into<db::Value<'static>>;

    /// Requires a value that no row of a table has in a column, like
    /// [`Rule::unique`](DatabaseRules::unique), for a table without a model.
    ///
    /// Either name may include a schema, as in `"app.users"`. The rule queries the default
    /// connection. `T` is the field's Rust type, and the rule decodes the submitted value as `T`.
    /// Nothing checks `T` against the column's type. A table or column name that isn't a plain
    /// identifier fails validation with a `500`.
    ///
    /// In a derive attribute without a column, as in `unique("posts")`, the column is the field's
    /// Rust name. A serde rename changes only the input name. With a table name, `ignore` names the
    /// route's model, as in `ignore = route::<Team>("team")`.
    ///
    /// ```
    /// use laravel::validation::{DatabaseRules, Rule, Rules};
    ///
    /// let rules = Rules::new().field(
    ///     "email",
    ///     [Rule::unique_in::<String>("users", "email").ignore_user()],
    /// );
    /// ```
    #[track_caller]
    fn unique_in<T>(table: impl Into<String>, column: impl Into<String>) -> Unique
    where
        T: DeserializeOwned + Into<db::Value<'static>>;

    /// Requires a value that some row of a table has in a column, like
    /// [`Rule::exists`](DatabaseRules::exists), for a table without a model.
    ///
    /// Either name may include a schema, as in `"app.categories"`. As for
    /// [`Rule::unique_in`](DatabaseRules::unique_in), the rule queries the default connection and
    /// decodes the submitted value as `T`.
    ///
    /// ```
    /// use laravel::validation::{DatabaseRules, Rule, Rules};
    ///
    /// let rules = Rules::new().field("category_id", [Rule::exists_in::<i64>("categories", "id")]);
    /// ```
    #[track_caller]
    fn exists_in<T>(table: impl Into<String>, column: impl Into<String>) -> Exists
    where
        T: DeserializeOwned + Into<db::Value<'static>>;
}

impl DatabaseRules for Rule {
    #[track_caller]
    fn unique<M, C>(column: crate::model::Column<M, C>) -> Unique
    where
        M: Model,
        C: DeserializeOwned + Into<db::Value<'static>>,
    {
        Unique::new::<C>(M::META.table.to_owned(), column.name().to_owned(), M::META.connection)
    }

    #[track_caller]
    fn exists<M, C>(column: crate::model::Column<M, C>) -> Exists
    where
        M: Model,
        C: DeserializeOwned + Into<db::Value<'static>>,
    {
        Exists::new::<C>(M::META.table.to_owned(), column.name().to_owned(), M::META.connection)
    }

    #[track_caller]
    fn unique_in<T>(table: impl Into<String>, column: impl Into<String>) -> Unique
    where
        T: DeserializeOwned + Into<db::Value<'static>>,
    {
        Unique::new::<T>(table.into(), column.into(), None)
    }

    #[track_caller]
    fn exists_in<T>(table: impl Into<String>, column: impl Into<String>) -> Exists
    where
        T: DeserializeOwned + Into<db::Value<'static>>,
    {
        Exists::new::<T>(table.into(), column.into(), None)
    }
}

/// The `unique` rule a derive gives a field of type `T` for a column.
#[doc(hidden)]
#[track_caller]
pub fn __unique_field<T, M, C>(column: crate::model::Column<M, C>) -> Unique
where
    M: Model,
    T: crate::model::ComparableTo<C> + DeserializeOwned + Into<db::Value<'static>>,
{
    Unique::new::<T>(M::META.table.to_owned(), column.name().to_owned(), M::META.connection)
}

/// The `exists` rule a derive gives a field of type `T` for a column.
#[doc(hidden)]
#[track_caller]
pub fn __exists_field<T, M, C>(column: crate::model::Column<M, C>) -> Exists
where
    M: Model,
    T: crate::model::ComparableTo<C> + DeserializeOwned + Into<db::Value<'static>>,
{
    Exists::new::<T>(M::META.table.to_owned(), column.name().to_owned(), M::META.connection)
}

impl DatabaseRule for Unique {
    fn check<'a>(&'a self, field: &'a Field<'a>) -> BoxFuture<'a, crate::Result<Option<Message>>> {
        Box::pin(async move { self.taken(field).await.map_err(|error| error.at(self.lookup.declared)) })
    }
}

impl DatabaseRule for Exists {
    fn check<'a>(&'a self, field: &'a Field<'a>) -> BoxFuture<'a, crate::Result<Option<Message>>> {
        Box::pin(async move { self.missing(field).await.map_err(|error| error.at(self.0.declared)) })
    }
}

impl From<Unique> for Rule {
    fn from(mut rule: Unique) -> Self {
        let message = rule.lookup.message.take();
        let rule = Self::database(rule);
        match message {
            Some(message) => rule.message(message),
            None => rule,
        }
    }
}

impl From<Exists> for Rule {
    fn from(mut rule: Exists) -> Self {
        let message = rule.0.message.take();
        let rule = Self::database(rule);
        match message {
            Some(message) => rule.message(message),
            None => rule,
        }
    }
}
