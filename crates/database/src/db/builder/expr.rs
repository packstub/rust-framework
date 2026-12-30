//! The columns, values, expressions, and conditions that you pass to a query.

use std::any::Any;
use std::borrow::Borrow;
use std::str::FromStr;
use std::sync::Arc;

use super::{Builder, JoinKind, Select};
use crate::db::Value;
use crate::db::identifier::TableName;
use crate::db::{SqlSafeStr, SqlStr};

/// Name a column, such as `col("email")`, `col("users.email")`, or `col("users.*")`, or a path
/// into a JSON column, such as `col("options->theme")` or `col("options->languages[0]")`.
///
/// The query always quotes column names, so a name never runs as SQL. JSON path keys may contain
/// only letters, digits, `_`, and `-`. A query with any other key fails when it runs.
///
/// ```
/// use laravel::db::col;
///
/// let recent = col("updated_at").gt(col("created_at"));
/// let featured = col("status").eq("featured") | col("votes").ge(100);
/// let total = col("price") * col("quantity");
/// ```
pub fn col(name: impl AsRef<str>) -> Expr {
    Target::parse(name.as_ref()).into()
}

/// Turn a value or a subquery into an expression, so that it may be the left side of a
/// comparison.
///
/// ```
/// use laravel::db::{self, col};
///
/// let plan = db::table("plans")
///     .select(["name"])
///     .filter(col("plans.id").eq(col("users.plan_id")));
///
/// let pro_users = db::table("users").filter(db::expr(plan).eq("Pro"));
///
/// let in_range = db::table("products")
///     .filter(db::expr(100).between(col("min_price"), col("max_price")));
/// ```
pub fn expr(value: impl IntoExpr) -> Expr {
    value.into_expr()
}

/// A vector embedding or text string accepted by [`vector`], [`Expr::cosine_distance`],
/// [`Column::cosine_distance`](crate::model::Column::cosine_distance), and
/// [`Builder::similar_to`](super::Builder::similar_to).
///
/// Passing floats (`&[f32]`, `Vec<f32>`, [`Vector`]) binds the vector directly. Passing a string
/// (`&str`, `String`) embeds the text automatically with caching when the query runs (requires the
/// `ai` Cargo feature).
pub trait IntoVector {
    /// Convert this value into a SQL vector expression.
    fn into_vector(self) -> Expr;
}

impl IntoVector for &[f32] {
    fn into_vector(self) -> Expr {
        Expr(ExprKind::Vector(self.into()))
    }
}

impl<const N: usize> IntoVector for &[f32; N] {
    fn into_vector(self) -> Expr {
        Expr(ExprKind::Vector(self.as_slice().into()))
    }
}

impl<const N: usize> IntoVector for [f32; N] {
    fn into_vector(self) -> Expr {
        Expr(ExprKind::Vector(self.as_slice().into()))
    }
}

impl IntoVector for &Vec<f32> {
    fn into_vector(self) -> Expr {
        Expr(ExprKind::Vector(self.as_slice().into()))
    }
}

impl IntoVector for Vec<f32> {
    fn into_vector(self) -> Expr {
        Expr(ExprKind::Vector(self.into()))
    }
}

impl IntoVector for &Vector {
    fn into_vector(self) -> Expr {
        Expr(ExprKind::Vector(self.0.as_slice().into()))
    }
}

impl IntoVector for Vector {
    fn into_vector(self) -> Expr {
        Expr(ExprKind::Vector(self.0.into()))
    }
}

impl IntoVector for &str {
    fn into_vector(self) -> Expr {
        Expr(ExprKind::TextVector(Arc::from(self)))
    }
}

impl IntoVector for String {
    fn into_vector(self) -> Expr {
        Expr(ExprKind::TextVector(Arc::from(self)))
    }
}

impl IntoVector for &String {
    fn into_vector(self) -> Expr {
        Expr(ExprKind::TextVector(Arc::from(self.as_str())))
    }
}

/// Turn an embedding (or a text string when the `ai` feature is enabled) into a vector value that
/// you may store in a vector column. Vector values work on PostgreSQL with the pgvector extension
/// and on MariaDB 11.7 or later.
///
/// ```
/// use laravel::db::{self, values};
///
/// let embedding: Vec<f32> = vec![0.12, -0.53, 0.88];
/// let row = values! { title: "Napa Valley wineries", embedding: db::vector(&embedding) };
///
/// let missing: Option<Vec<f32>> = None;
/// let cleared = values! { embedding: missing.as_deref().map(db::vector) };
/// ```
pub fn vector(embedding: impl IntoVector) -> Expr {
    embedding.into_vector()
}

/// An embedding stored in a vector column.
///
/// A `Vector` decodes from a row and writes as a value. It derefs to its components, so you may
/// pass it to the vector search methods as an embedding.
///
/// ```no_run
/// # async fn example() -> laravel::Result<()> {
/// use laravel::db::{self, Vector, col, values};
///
/// let embedding: Option<Vector> = db::table("documents")
///     .filter(col("id").eq(1))
///     .value("embedding")
///     .await?;
///
/// if let Some(embedding) = embedding {
///     let similar = db::table("documents").similar_to("embedding", &embedding, 0.8).limit(5);
///
///     db::table("drafts")
///         .insert(values! { title: "Copy", embedding: embedding })
///         .await?;
/// }
/// # Ok(()) }
/// ```
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct Vector(Vec<f32>);

impl From<Vec<f32>> for Vector {
    fn from(components: Vec<f32>) -> Self {
        Self(components)
    }
}

impl From<Vector> for Vec<f32> {
    fn from(vector: Vector) -> Self {
        vector.0
    }
}

impl std::ops::Deref for Vector {
    type Target = [f32];

    fn deref(&self) -> &[f32] {
        &self.0
    }
}

impl From<Vector> for Expr {
    fn from(vector: Vector) -> Self {
        Self(ExprKind::Vector(vector.0.into()))
    }
}

/// Return a random number for each row, which sorts the rows in random order when you pass it to
/// `order_by`.
///
/// ```
/// use laravel::db;
///
/// let shuffled = db::table("quotes").order_by(db::random()).limit(3);
/// ```
pub fn random() -> Expr {
    Expr(ExprKind::Random)
}

/// Search `columns` for `terms` with a full-text search, as a condition for `filter`.
///
/// The columns need a full-text index. PostgreSQL, MySQL, and MariaDB run the search, each with
/// its own index and matching rules, and a query with a search fails on SQLite. Without the index,
/// PostgreSQL reads every row and MySQL fails with error 1191.
///
/// Filtering by a search doesn't order the rows. To put the most relevant rows first, also pass
/// the search to `order_by`.
///
/// ```
/// use laravel::db;
///
/// let developers = db::table("users").filter(db::search(["bio"], "web developer"));
/// let search = db::search(["title", "body"], "rust -java").websearch();
/// let articles = db::table("articles").filter(search.clone()).order_by(search);
/// ```
pub fn search(columns: impl IntoIterator<Item: IntoColumn>, terms: impl Into<String>) -> Search {
    Search {
        columns: columns.into_iter().map(IntoColumn::into_column).collect(),
        terms: terms.into(),
        language: None,
        mode: SearchMode::Natural,
    }
}

/// A full-text search that [`search`] returns. Its methods choose how the database reads the
/// terms.
#[derive(Clone, Debug)]
#[must_use]
pub struct Search {
    pub(crate) columns: Vec<Expr>,
    pub(crate) terms: String,
    pub(crate) language: Option<String>,
    pub(crate) mode: SearchMode,
}

/// How a database reads search terms. The default runs on PostgreSQL and MySQL. The others run on
/// one of them, and a query with one fails on the other.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SearchMode {
    Natural,
    Phrase,
    Websearch,
    Boolean,
    Expanded,
}

impl Search {
    /// Set the PostgreSQL text search configuration, which splits the columns and the terms into
    /// words. The default is `english`.
    ///
    /// The name may contain only letters, digits, and `_`. MySQL ignores the configuration and
    /// uses the full-text index's parser instead.
    pub fn language(mut self, language: impl Into<String>) -> Self {
        self.language = Some(language.into());
        self
    }

    /// On PostgreSQL, match the terms as a phrase, with the words next to each other and in order.
    /// The query fails on MySQL.
    pub fn phrase(self) -> Self {
        self.mode(SearchMode::Phrase)
    }

    /// On PostgreSQL, read the terms as a web search engine does. Quotes mark a phrase, `or` joins
    /// alternatives, and `-` before a word excludes it. The query fails on MySQL.
    pub fn websearch(self) -> Self {
        self.mode(SearchMode::Websearch)
    }

    /// On MySQL, read the terms in boolean mode. A `+` before a word requires it, a `-` before a
    /// word excludes it, and a `*` after a word matches it as a prefix. The query fails on
    /// PostgreSQL.
    pub fn boolean(self) -> Self {
        self.mode(SearchMode::Boolean)
    }

    /// On MySQL, run the search a second time with words added from the best matches, which finds
    /// related rows. The query fails on PostgreSQL.
    pub fn expanded(self) -> Self {
        self.mode(SearchMode::Expanded)
    }

    /// Return how well each row matches, as a number that you may select or order by. A higher
    /// number means a more relevant row.
    ///
    /// PostgreSQL computes the score with `ts_rank`, and MySQL with `match .. against`. Ordering
    /// by the search itself, as in `order_by(search)`, orders by this score with the most relevant
    /// rows first.
    ///
    /// ```
    /// use laravel::db;
    ///
    /// let search = db::search(["title", "body"], "query builder");
    /// let articles = db::table("articles")
    ///     .select(("title", search.relevance().alias("score")))
    ///     .filter(search.clone())
    ///     .order_by(search);
    /// ```
    #[must_use]
    pub fn relevance(&self) -> Expr {
        Expr(ExprKind::Relevance(Box::new(self.clone())))
    }

    const fn mode(mut self, mode: SearchMode) -> Self {
        self.mode = mode;
        self
    }
}

impl From<Search> for Condition {
    fn from(search: Search) -> Self {
        Self(ConditionKind::Search(search))
    }
}

/// Order by the search's [relevance](Search::relevance), with the most relevant rows first.
impl From<Search> for Order {
    fn from(search: Search) -> Self {
        search.relevance().desc()
    }
}

impl<T: Into<Condition>> std::ops::BitAnd<T> for Search {
    type Output = Condition;

    fn bitand(self, rhs: T) -> Condition {
        Condition::from(self) & rhs
    }
}

impl<T: Into<Condition>> std::ops::BitOr<T> for Search {
    type Output = Condition;

    fn bitor(self, rhs: T) -> Condition {
        Condition::from(self) | rhs
    }
}

impl std::ops::Not for Search {
    type Output = Condition;

    fn not(self) -> Condition {
        !Condition::from(self)
    }
}

impl IntoCondition for Search {
    fn into_condition(self) -> Option<Condition> {
        Some(self.into())
    }
}

/// Return a condition that holds when `query` returns at least one row.
///
/// ```
/// use laravel::db::{self, col};
///
/// let orders = db::table("orders").filter(col("orders.user_id").eq(col("users.id")));
/// let customers = db::table("users").filter(db::exists(orders));
/// ```
pub fn exists<M>(query: Builder<M>) -> Condition {
    Condition(ConditionKind::Exists(Arc::new(query.select)))
}

/// Return a condition that holds when any of `conditions` holds. It skips `None` items, and a list
/// with no conditions matches no rows.
///
/// ```
/// use laravel::db::{self, col};
///
/// let term = "%taylor%";
/// let matches = db::any(["name", "email", "phone"].map(|column| col(column).like(term)));
/// ```
pub fn any(conditions: impl IntoIterator<Item: IntoCondition>) -> Condition {
    conditions
        .into_iter()
        .filter_map(IntoCondition::into_condition)
        .fold(Condition(ConditionKind::Any(Vec::new())), |any, condition| {
            any | condition
        })
}

/// Combine the supplied conditions with `or`, skipping `None`. Unlike [`any`], this returns
/// `None` when no conditions remain, so `filter` skips the whole group.
///
/// ```
/// use laravel::db::{self, col};
///
/// let name = Some("Taylor");
/// let email: Option<String> = None;
/// let users = db::table("users").filter(db::any_present([
///     col("name").contains_if_some(name),
///     col("email").contains_if_some(email),
/// ]));
/// ```
pub fn any_present(conditions: impl IntoIterator<Item: IntoCondition>) -> Option<Condition> {
    conditions
        .into_iter()
        .filter_map(IntoCondition::into_condition)
        .reduce(|a, b| a | b)
}

/// Return a condition that holds when every one of `conditions` holds. It skips `None` items, and
/// a list with no conditions matches every row.
///
/// ```
/// use laravel::db::{self, col};
///
/// let complete = db::all(["name", "email"].map(|column| !col(column).is_null()));
/// ```
pub fn all(conditions: impl IntoIterator<Item: IntoCondition>) -> Condition {
    conditions
        .into_iter()
        .filter_map(IntoCondition::into_condition)
        .fold(Condition::always(), |all, condition| all & condition)
}

/// Read the incoming row's value of `column` in the updates of an
/// [`upsert`](Builder::upsert).
///
/// ```no_run
/// # async fn example() -> laravel::Result<()> {
/// use laravel::db::{self, col};
///
/// db::table("stock")
///     .upsert(
///         db::values! { sku: "A-1", quantity: 5 },
///         ["sku"],
///         db::values! { quantity: col("stock.quantity") + db::excluded("quantity") },
///     )
///     .await?;
/// # Ok(()) }
/// ```
pub fn excluded(column: impl Into<String>) -> Expr {
    Expr(ExprKind::Excluded(column.into()))
}

/// A column reference: `[schema.][table.]column` or `[table.]*`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ColumnRef {
    pub(crate) qualifiers: Vec<String>,
    pub(crate) name: ColumnName,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ColumnName {
    Star,
    Named(String),
}

/// A path into a JSON column, as in `options->languages[0]`. It has at least one key.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct JsonPath {
    pub(crate) column: ColumnRef,
    pub(crate) keys: Vec<JsonKey>,
}

/// One step into a JSON document. Keys are checked when the query compiles, where they become SQL literals.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum JsonKey {
    Key(String),
    Index(u64),
}

/// What a column name such as `"users.options->theme"` names: a column, or a path into a JSON
/// column. A star can't carry a path.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Target {
    Column(ColumnRef),
    Json(JsonPath),
}

impl Target {
    pub(crate) fn parse(text: &str) -> Self {
        let mut segments = text.split("->");
        let base = segments.next().unwrap_or_default();
        let keys: Vec<JsonKey> = segments.flat_map(parse_json_segment).collect();
        let mut qualifiers: Vec<String> = base.split('.').map(str::to_owned).collect();
        let name = qualifiers.pop().unwrap_or_default();
        let column = ColumnRef {
            qualifiers,
            name: if name == "*" {
                ColumnName::Star
            } else {
                ColumnName::Named(name)
            },
        };
        match column.name {
            ColumnName::Named(_) if !keys.is_empty() => Self::Json(JsonPath { column, keys }),
            _ => Self::Column(column),
        }
    }
}

impl Expr {
    /// `column` qualified with `table`, as [`col`] reads `"{table}.{column}"`, without writing and
    /// parsing that text when neither name holds a `.` or a JSON path.
    pub(crate) fn qualified(table: &str, column: &str) -> Self {
        let plain = |name: &str| !name.contains('.') && !name.contains("->");
        if !(plain(table) && plain(column)) {
            return col(format!("{table}.{column}"));
        }

        Self(ExprKind::Column(ColumnRef {
            qualifiers: vec![table.to_owned()],
            name: if column == "*" {
                ColumnName::Star
            } else {
                ColumnName::Named(column.to_owned())
            },
        }))
    }
}

impl From<Target> for Expr {
    fn from(target: Target) -> Self {
        Self(match target {
            Target::Column(column) => ExprKind::Column(column),
            Target::Json(path) => ExprKind::Json(path),
        })
    }
}

impl ColumnRef {
    /// The column's name, unless it's a star.
    pub(crate) fn named(&self) -> Option<&str> {
        match &self.name {
            ColumnName::Named(name) => Some(name),
            ColumnName::Star => None,
        }
    }
}

/// Rewrites column references qualified with a table to use an alias, as when a subquery reads
/// the same table as its outer query under another name.
pub(crate) struct Requalify<'a> {
    pub(crate) table: &'a [String],
    pub(crate) alias: &'a str,
}

impl Requalify<'_> {
    pub(crate) fn select(&self, query: &mut Select) {
        for selection in &mut query.columns {
            self.expr(&mut selection.expr);
        }
        self.source(&mut query.from);
        for join in &mut query.joins {
            self.source(&mut join.source);
            if let JoinKind::Inner(on) | JoinKind::Left(on) | JoinKind::Right(on) = &mut join.kind {
                self.condition(on);
            }
        }
        query.filter.iter_mut().for_each(|condition| self.condition(condition));
        query.group_by.iter_mut().for_each(|expr| self.expr(expr));
        query.having.iter_mut().for_each(|condition| self.condition(condition));
        query.order_by.iter_mut().for_each(|order| self.expr(&mut order.expr));
    }

    fn source(&self, source: &mut Source) {
        match &mut source.0 {
            SourceKind::Subquery { query, .. } => self.select(Arc::make_mut(query)),
            SourceKind::Union { queries, .. } => queries.iter_mut().for_each(|query| self.select(Arc::make_mut(query))),
            SourceKind::Raw(raw) => self.raw(raw),
            SourceKind::Table { .. } => {}
        }
    }

    fn column(&self, column: &mut ColumnRef) {
        if column.qualifiers == self.table {
            column.qualifiers = vec![self.alias.to_owned()];
        }
    }

    pub(crate) fn expr(&self, expr: &mut Expr) {
        match &mut expr.0 {
            ExprKind::Column(column) => self.column(column),
            ExprKind::Json(path) => self.column(&mut path.column),
            ExprKind::Binary(left, _, right) | ExprKind::CosineDistance(left, right) => {
                self.expr(left);
                self.expr(right);
            }
            ExprKind::Function(_, expr) | ExprKind::Aggregate(_, expr) | ExprKind::JsonLength(expr) => self.expr(expr),
            ExprKind::Subquery(query) => self.select(Arc::make_mut(query)),
            ExprKind::Condition(condition) => self.condition(condition),
            ExprKind::Relevance(search) => self.search(search),
            ExprKind::RowNumber(partition, order) => {
                partition.iter_mut().for_each(|expr| self.expr(expr));
                order.iter_mut().for_each(|order| self.expr(&mut order.expr));
            }
            ExprKind::Sequence(matches) => matches.iter_mut().for_each(|condition| self.condition(condition)),
            ExprKind::Value(_)
            | ExprKind::Excluded(_)
            | ExprKind::Null
            | ExprKind::Vector(_)
            | ExprKind::TextVector(_)
            | ExprKind::Random => {}
            ExprKind::Raw(raw) => self.raw(raw),
        }
    }

    pub(crate) fn condition(&self, condition: &mut Condition) {
        match &mut condition.0 {
            ConditionKind::All(conditions) | ConditionKind::Any(conditions) => {
                conditions.iter_mut().for_each(|condition| self.condition(condition));
            }
            ConditionKind::Not(condition) => self.condition(condition),
            ConditionKind::Compare(left, _, right)
            | ConditionKind::Distinct(left, right)
            | ConditionKind::Like(left, right, ..) => {
                self.expr(left);
                self.expr(right);
            }
            ConditionKind::CompareRow(pairs, _) => {
                for (left, right) in pairs {
                    self.expr(left);
                    self.expr(right);
                }
            }
            ConditionKind::In(expr, list) => {
                self.expr(expr);
                match list {
                    List::Items(items) => items.iter_mut().for_each(|item| self.expr(item)),
                    List::Subquery(query) => self.select(Arc::make_mut(query)),
                }
            }
            ConditionKind::Null(expr)
            | ConditionKind::JsonContains(expr, _)
            | ConditionKind::JsonHasKey(expr)
            | ConditionKind::Expr(expr) => self.expr(expr),
            ConditionKind::Between(expr, low, high) => {
                self.expr(expr);
                self.expr(low);
                self.expr(high);
            }
            ConditionKind::Exists(query) => self.select(Arc::make_mut(query)),
            ConditionKind::Search(search) => self.search(search),
            ConditionKind::Typed(condition, _) => self.condition(condition),
        }
    }

    fn raw(&self, raw: &mut Raw) {
        raw.exprs_mut().for_each(|expr| self.expr(expr));
    }

    fn search(&self, search: &mut Search) {
        search.columns.iter_mut().for_each(|column| self.expr(column));
    }
}

/// Split `languages[0][1]` into a key and its array indexes. Anything else stays one key, which the
/// compiler rejects unless it's a plain key.
fn parse_json_segment(segment: &str) -> Vec<JsonKey> {
    let (key, mut rest) = segment.split_at(segment.find('[').unwrap_or(segment.len()));
    let mut keys = Vec::new();
    if !key.is_empty() {
        keys.push(JsonKey::Key(key.to_owned()));
    }
    while let Some((index, after)) = rest.strip_prefix('[').and_then(|rest| rest.split_once(']')) {
        let Ok(index) = index.parse() else { break };
        keys.push(JsonKey::Index(index));
        rest = after;
    }
    if keys.is_empty() || !rest.is_empty() {
        return vec![JsonKey::Key(segment.to_owned())];
    }

    keys
}

/// A SQL expression, which may be a column, a bound value, arithmetic, a function, an aggregate,
/// a subquery, or raw SQL.
///
/// Build an expression with [`col`], [`expr`], [`db::raw!`](crate::db::raw), or arithmetic on
/// another expression, such as `col("votes") + 1`. Compare it with methods such as [`Expr::eq`]
/// to get a [`Condition`].
#[derive(Clone, Debug)]
pub struct Expr(pub(crate) ExprKind);

#[derive(Clone, Debug)]
pub(crate) enum ExprKind {
    Column(ColumnRef),
    Json(JsonPath),
    Value(Value<'static>),
    Excluded(String),
    Binary(Box<Expr>, Arithmetic, Box<Expr>),
    Function(Function, Box<Expr>),
    Aggregate(Aggregate, Box<Expr>),
    Subquery(Arc<Select>),
    Condition(Box<Condition>),
    JsonLength(Box<Expr>),
    Relevance(Box<Search>),
    /// An untyped SQL `null`, which the database types from where it goes, such as a vector column.
    Null,
    Vector(Arc<[f32]>),
    TextVector(Arc<str>),
    CosineDistance(Box<Expr>, Box<Expr>),
    Random,
    /// `case when matches[0] then 0 when .. else matches.len() end`, the position of the first
    /// condition a row meets.
    Sequence(Vec<Condition>),
    /// `row_number() over (partition by .. order by ..)`.
    RowNumber(Vec<Expr>, Vec<Order>),
    Raw(Raw),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Arithmetic {
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Function {
    Date,
    Time,
    Year,
    Month,
    Day,
}

impl Function {
    /// The SQL name of the function, and of the date part PostgreSQL extracts or casts to.
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Date => "date",
            Self::Time => "time",
            Self::Year => "year",
            Self::Month => "month",
            Self::Day => "day",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Aggregate {
    Count,
    CountDistinct,
    Sum,
    /// `coalesce(sum(..), 0)`, which is 0 rather than NULL over no rows.
    SumOrZero,
    Avg,
    Min,
    Max,
}

impl Aggregate {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Count | Self::CountDistinct => "count",
            Self::Sum | Self::SumOrZero => "sum",
            Self::Avg => "avg",
            Self::Min => "min",
            Self::Max => "max",
        }
    }
}

/// The operator of a comparison, such as `col("votes").gt(100)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operator {
    /// `=`
    Eq,
    /// `<>`
    Ne,
    /// `<`
    Lt,
    /// `<=`
    Le,
    /// `>`
    Gt,
    /// `>=`
    Ge,
}

impl Expr {
    /// Whether this is a plain value, such as `0` or `"draft"`, rather than a column or SQL.
    pub(crate) const fn is_value(&self) -> bool {
        matches!(self.0, ExprKind::Value(_))
    }

    /// Whether this is SQL NULL, either untyped or as a null `Value`.
    pub(crate) const fn is_null_value(&self) -> bool {
        matches!(&self.0, ExprKind::Null) || matches!(&self.0, ExprKind::Value(value) if value.is_null())
    }

    /// Whether this runs a subquery.
    pub(crate) fn has_subquery(&self) -> bool {
        match &self.0 {
            ExprKind::Subquery(_) => true,
            ExprKind::Binary(left, _, right) | ExprKind::CosineDistance(left, right) => {
                left.has_subquery() || right.has_subquery()
            }
            ExprKind::Function(_, expr) | ExprKind::Aggregate(_, expr) | ExprKind::JsonLength(expr) => {
                expr.has_subquery()
            }
            ExprKind::Condition(condition) => condition.has_subquery(),
            ExprKind::Sequence(conditions) => conditions.iter().any(Condition::has_subquery),
            ExprKind::Column(_)
            | ExprKind::Json(_)
            | ExprKind::Value(_)
            | ExprKind::Excluded(_)
            | ExprKind::Relevance(_)
            | ExprKind::Null
            | ExprKind::Vector(_)
            | ExprKind::TextVector(_)
            | ExprKind::Random
            | ExprKind::RowNumber(..) => false,
            ExprKind::Raw(raw) => raw
                .parts
                .iter()
                .any(|part| matches!(part, RawPart::Expr(expr) if expr.has_subquery())),
        }
    }

    /// Compare with `=`, which holds when this expression equals `other`. Comparing with a NULL
    /// value, such as `None::<i64>`, matches the rows where this expression is NULL.
    pub fn eq(self, other: impl IntoExpr) -> Condition {
        self.compare(Operator::Eq, other)
    }

    /// Compare with [`eq`](Self::eq) when `value` is `Some`. For `None`, skip the filter
    /// instead of matching NULL.
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// let users = db::table("users").filter(col("active").eq_if_some(Some(false)));
    /// ```
    pub fn eq_if_some(self, value: Option<impl IntoExpr>) -> Option<Condition> {
        value.map(|value| self.eq(value))
    }

    /// Compare with `<>`, which holds when this expression doesn't equal `other`. Comparing with a
    /// NULL value, such as `None::<i64>`, matches the rows where this expression isn't NULL.
    pub fn ne(self, other: impl IntoExpr) -> Condition {
        self.compare(Operator::Ne, other)
    }

    /// Compare with `<`, which holds when this expression is less than `other`.
    pub fn lt(self, other: impl IntoExpr) -> Condition {
        self.compare(Operator::Lt, other)
    }

    /// Compare with `<=`, which holds when this expression is less than or equal to `other`.
    pub fn le(self, other: impl IntoExpr) -> Condition {
        self.compare(Operator::Le, other)
    }

    /// Compare with `>`, which holds when this expression is greater than `other`.
    pub fn gt(self, other: impl IntoExpr) -> Condition {
        self.compare(Operator::Gt, other)
    }

    /// Compare with `>=`, which holds when this expression is greater than or equal to `other`.
    pub fn ge(self, other: impl IntoExpr) -> Condition {
        self.compare(Operator::Ge, other)
    }

    fn compare(self, operator: Operator, other: impl IntoExpr) -> Condition {
        let other = other.into_expr();
        let is_null = other.is_null_value();
        match operator {
            Operator::Eq if is_null => self.is_null(),
            Operator::Ne if is_null => !self.is_null(),
            operator => Condition(ConditionKind::Compare(self, operator, other)),
        }
    }

    /// Check with `in (...)` that this expression is in a list of values, such as `[1, 2]` or
    /// `&ids`, or in the rows of a query. An empty list matches no rows.
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// let ids = vec![3, 7, 42];
    /// let listed = col("id").is_in(&ids);
    /// let authors = col("id").is_in(db::table("posts").select(["user_id"]));
    /// ```
    pub fn is_in(self, list: impl IntoList) -> Condition {
        list.__in(self)
    }

    /// Check with `not in (...)` that this expression is not in a list of values, such as `[1, 2]`
    /// or `&ids`, or in the rows of a query. An empty list matches every row.
    ///
    /// ```
    /// use laravel::db::col;
    ///
    /// let other = col("id").is_not_in([1, 2, 3]);
    /// ```
    pub fn is_not_in(self, list: impl IntoList) -> Condition {
        !self.is_in(list)
    }

    /// Check with `is null` that this expression is NULL. Use [`is_not_null`](Self::is_not_null)
    /// or negate the condition with `!` for `is not null`.
    pub fn is_null(self) -> Condition {
        Condition(ConditionKind::Null(self))
    }

    /// Check with `is not null` that this expression isn't NULL.
    pub fn is_not_null(self) -> Condition {
        !self.is_null()
    }

    /// Return a condition that holds when this expression and `other` differ, treating NULL as a
    /// value of its own.
    ///
    /// NULL is distinct from every other value, and not distinct from NULL. Negate the condition
    /// with `!` for an equality that matches NULL to NULL. It compiles to `is distinct from` on
    /// PostgreSQL, `is not` on SQLite, and `<=>` on MySQL.
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// let manager_id: Option<i64> = None;
    /// let changed = db::table("teams").filter(col("manager_id").is_distinct_from(manager_id));
    ///
    /// let same_parent = db::table("folders")
    ///     .filter(!col("parent_id").is_distinct_from(col("origin_parent_id")));
    /// ```
    pub fn is_distinct_from(self, other: impl IntoExpr) -> Condition {
        Condition(ConditionKind::Distinct(self, other.into_expr()))
    }

    /// Check with `between low and high` that this expression lies between the two bounds,
    /// inclusive. The bounds are expressions, so they may be columns.
    pub fn between(self, low: impl IntoExpr, high: impl IntoExpr) -> Condition {
        Condition(ConditionKind::Between(self, low.into_expr(), high.into_expr()))
    }

    /// Match a `like` pattern, such as `col("name").like("%taylor%")`.
    ///
    /// PostgreSQL compares the column as text with `ilike`, so the match ignores case. MySQL and
    /// SQLite use `like`, which ignores case with MySQL's default collations and for ASCII letters
    /// on SQLite.
    pub fn like(self, pattern: impl IntoExpr) -> Condition {
        Condition(ConditionKind::Like(
            self,
            pattern.into_expr(),
            Escape::Driver,
            Case::Insensitive,
        ))
    }

    /// Match a `like` pattern that tells upper and lower case apart, on every database and with
    /// any collation.
    ///
    /// PostgreSQL compares the column as text with `like`. MySQL and MariaDB compare it with the
    /// `utf8mb4_bin` collation, and SQLite turns the pattern into a `glob` pattern.
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// let codes = db::table("coupons").filter(col("code").like_case_sensitive("SUMMER%"));
    /// let lowercase = db::table("coupons").filter(!col("code").like_case_sensitive("%SUMMER%"));
    /// ```
    ///
    /// On SQLite, the pattern must be a text value, not a column or SQL. If it isn't, the query
    /// fails when it runs.
    pub fn like_case_sensitive(self, pattern: impl IntoExpr) -> Condition {
        Condition(ConditionKind::Like(
            self,
            pattern.into_expr(),
            Escape::Driver,
            Case::Sensitive,
        ))
    }

    /// Match rows where this expression starts with `text`.
    ///
    /// The `%`, `_`, and `\` characters in `text` match only themselves. Each database ignores case
    /// the same way it does for [`Self::like`].
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// let admins = db::table("users").filter(col("name").starts_with("Admin"));
    /// ```
    pub fn starts_with(self, text: impl AsRef<str>) -> Condition {
        self.like_text("", text.as_ref(), "%")
    }

    /// Match rows where this expression ends with `text`.
    ///
    /// As with [`Self::starts_with`], the `%`, `_`, and `\` characters in `text` match only
    /// themselves.
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// let team = db::table("users").filter(col("email").ends_with("@laravel.com"));
    /// ```
    pub fn ends_with(self, text: impl AsRef<str>) -> Condition {
        self.like_text("%", text.as_ref(), "")
    }

    /// Match rows where this expression contains `text`.
    ///
    /// As with [`Self::starts_with`], the `%`, `_`, and `\` characters in `text` match only
    /// themselves.
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// let matches = db::table("posts").filter(col("title").contains("100%"));
    /// ```
    pub fn contains(self, text: impl AsRef<str>) -> Condition {
        self.like_text("%", text.as_ref(), "%")
    }

    /// Match literal text with [`contains`](Self::contains) when supplied, or skip the filter for `None`.
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// let search = Some(String::from("100%"));
    /// let posts = db::table("posts").filter(col("title").contains_if_some(&search));
    /// ```
    pub fn contains_if_some<S: AsRef<str>>(self, text: impl Borrow<Option<S>>) -> Option<Condition> {
        text.borrow().as_ref().map(|text| self.contains(text))
    }

    /// A `like` match of `prefix`, `text`, and `suffix`, where `%` and `_` in `text` match only themselves.
    pub(crate) fn like_text(self, prefix: &str, text: &str, suffix: &str) -> Condition {
        let mut pattern = String::with_capacity(prefix.len() + text.len() + suffix.len());
        pattern.push_str(prefix);
        for character in text.chars() {
            if matches!(character, '\\' | '%' | '_') {
                pattern.push('\\');
            }
            pattern.push(character);
        }
        pattern.push_str(suffix);
        Condition(ConditionKind::Like(
            self,
            pattern.into_expr(),
            Escape::Backslash,
            Case::Insensitive,
        ))
    }

    /// Return a condition that holds when the JSON value at this column's path contains `value`.
    ///
    /// A scalar `value` matches an equal value, or an array that has an element equal to it. An
    /// array `value` matches when the JSON value contains every one of its elements. Negate the
    /// condition with `!`. When the path is missing or NULL, the condition doesn't match, so its
    /// negation does. On PostgreSQL, MySQL, and MariaDB, `value` may also be a JSON object,
    /// matching any JSON object that contains all of its key-value pairs.
    ///
    /// # Errors
    ///
    /// Returns an error on SQLite when the query runs if `value` is a JSON object or an array
    /// containing objects or arrays.
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// let english = db::table("users").filter(col("options->languages").json_contains("en"));
    ///
    /// let both = db::table("users")
    ///     .filter(col("options->languages").json_contains(["en", "de"]));
    ///
    /// let not_admin = db::table("users").filter(!col("roles").json_contains("admin"));
    /// ```
    pub fn json_contains<'a>(self, value: impl Into<Value<'a>>) -> Condition {
        Condition(ConditionKind::JsonContains(self, value.into().into_owned()))
    }

    /// Return a condition that holds when the last key of this column's JSON path exists, even
    /// when the key holds JSON null. An index such as `options->languages[1]` checks that the
    /// array has that element.
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// let configured = db::table("users").filter(col("options->theme").json_has_key());
    /// let unconfigured = db::table("users").filter(!col("options->theme").json_has_key());
    /// ```
    ///
    /// If the column has no JSON path, the query fails when it runs.
    pub fn json_has_key(self) -> Condition {
        Condition(ConditionKind::JsonHasKey(self))
    }

    /// Return the number of elements in the JSON array at this column's path.
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// let multilingual = db::table("users")
    ///     .filter(col("options->languages").json_length().gt(1));
    /// ```
    #[must_use]
    pub fn json_length(self) -> Self {
        Self(ExprKind::JsonLength(Box::new(self)))
    }

    /// Return the cosine distance between this vector column and `embedding`.
    ///
    /// The distance is 0 when the vectors point in the same direction, 1 when they're
    /// perpendicular, and up to 2 when they point in opposite directions. It works on PostgreSQL
    /// with the pgvector extension and on MariaDB 11.7 or later. A NULL vector has no distance, and
    /// ordering by the distance puts those rows last in both directions.
    ///
    /// You may filter, order, and select with the distance as with any other expression:
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// let embedding: Vec<f32> = vec![0.12, -0.53, 0.88];
    /// let distance = col("embedding").cosine_distance(&embedding);
    /// let documents = db::table("documents")
    ///     .select(("title", distance.clone().alias("distance")))
    ///     .filter(distance.clone().le(0.3))
    ///     .order_by(distance)
    ///     .limit(10);
    /// ```
    #[must_use]
    pub fn cosine_distance(self, embedding: impl IntoVector) -> Self {
        Self(ExprKind::CosineDistance(Box::new(self), Box::new(vector(embedding))))
    }

    /// Return the date part of a date and time.
    #[must_use]
    pub fn date(self) -> Self {
        self.function(Function::Date)
    }

    /// Return the time part of a date and time.
    #[must_use]
    pub fn time(self) -> Self {
        self.function(Function::Time)
    }

    /// Return the year of a date, as an integer.
    #[must_use]
    pub fn year(self) -> Self {
        self.function(Function::Year)
    }

    /// Return the month of a date, as an integer from 1 to 12.
    #[must_use]
    pub fn month(self) -> Self {
        self.function(Function::Month)
    }

    /// Return the day of the month of a date, as an integer from 1 to 31.
    #[must_use]
    pub fn day(self) -> Self {
        self.function(Function::Day)
    }

    fn function(self, function: Function) -> Self {
        Self(ExprKind::Function(function, Box::new(self)))
    }

    /// Return a condition that holds when this date and time is earlier than
    /// [`laravel::now()`](crate::now).
    ///
    /// `is_past` reads the clock when you call it, so a test must
    /// [travel](crate::Application::travel) before it builds the condition. Negate the condition
    /// with `!` to match now or later. A NULL value is neither in the past nor in the future, so
    /// the negated condition leaves it out too.
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// # fn example() {
    /// let overdue = db::table("invoices").filter(col("due_at").is_past());
    /// let started = db::table("events").filter(!col("starts_at").is_future());
    /// # }
    /// ```
    ///
    /// # Panics
    ///
    /// Panics outside the application, as [`laravel::now()`](crate::now) does.
    #[track_caller]
    pub fn is_past(self) -> Condition {
        self.lt(crate::now())
    }

    /// Return a condition that holds when this date and time is later than
    /// [`laravel::now()`](crate::now). Negate the condition with `!` to match now or earlier. As
    /// with [`Self::is_past`], a NULL value matches neither condition.
    ///
    /// # Panics
    ///
    /// Panics outside the application, as [`laravel::now()`](crate::now) does.
    #[track_caller]
    pub fn is_future(self) -> Condition {
        self.gt(crate::now())
    }

    /// Return a condition that holds when this date and time falls on
    /// [today](crate::time::today) in UTC, which is the timezone of the application's clock. Like
    /// [`Self::is_past`], it reads the clock when you call it.
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// # fn example() {
    /// let todays_orders = db::table("orders").filter(col("created_at").is_today());
    /// let upcoming = db::table("events").filter(!col("starts_at").is_before_today());
    /// # }
    /// ```
    ///
    /// # Panics
    ///
    /// Panics outside the application, as [`laravel::now()`](crate::now) does.
    #[track_caller]
    pub fn is_today(self) -> Condition {
        self.date().eq(crate::time::today())
    }

    /// Return a condition that holds when this date and time falls on a day before
    /// [today](crate::time::today) in UTC. Negate the condition with `!` to match today or later.
    ///
    /// # Panics
    ///
    /// Panics outside the application, as [`laravel::now()`](crate::now) does.
    #[track_caller]
    pub fn is_before_today(self) -> Condition {
        self.date().lt(crate::time::today())
    }

    /// Return a condition that holds when this date and time falls on a day after
    /// [today](crate::time::today) in UTC. Negate the condition with `!` to match today or
    /// earlier.
    ///
    /// # Panics
    ///
    /// Panics outside the application, as [`laravel::now()`](crate::now) does.
    #[track_caller]
    pub fn is_after_today(self) -> Condition {
        self.date().gt(crate::time::today())
    }

    /// Count the non-NULL values of this expression with `count(...)`. `col("*").count()` counts
    /// rows.
    #[must_use]
    pub fn count(self) -> Self {
        self.aggregate(Aggregate::Count)
    }

    /// Count the different non-NULL values of this expression with `count(distinct ...)`.
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// let buyers = db::table("orders").select([col("user_id").count_distinct().alias("buyers")]);
    /// ```
    #[must_use]
    pub fn count_distinct(self) -> Self {
        self.aggregate(Aggregate::CountDistinct)
    }

    /// Add up the values of this expression with `sum(...)`.
    #[must_use]
    pub fn sum(self) -> Self {
        self.aggregate(Aggregate::Sum)
    }

    /// Add up the values of this expression like [`Self::sum`], but as 0 when there are none.
    pub(crate) fn sum_or_zero(self) -> Self {
        self.aggregate(Aggregate::SumOrZero)
    }

    /// Average the values of this expression with `avg(...)`.
    #[must_use]
    pub fn avg(self) -> Self {
        self.aggregate(Aggregate::Avg)
    }

    /// Return the smallest value of this expression with `min(...)`.
    #[must_use]
    pub fn min(self) -> Self {
        self.aggregate(Aggregate::Min)
    }

    /// Return the largest value of this expression with `max(...)`.
    #[must_use]
    pub fn max(self) -> Self {
        self.aggregate(Aggregate::Max)
    }

    fn aggregate(self, aggregate: Aggregate) -> Self {
        Self(ExprKind::Aggregate(aggregate, Box::new(self)))
    }

    /// Select this expression under another name, such as
    /// `col("created_at").max().alias("last_posted_at")`.
    pub fn alias(self, alias: impl Into<String>) -> Selection {
        Selection {
            expr: self,
            alias: Some(alias.into()),
        }
    }

    /// Order by this expression in ascending order.
    pub fn asc(self) -> Order {
        self.order(Direction::Asc)
    }

    /// Order by this expression in descending order.
    pub fn desc(self) -> Order {
        self.order(Direction::Desc)
    }

    /// Order by this expression in the given direction, such as one parsed from a request.
    pub fn order(self, direction: Direction) -> Order {
        Order {
            expr: self,
            direction,
            nullable: false,
        }
    }
}

macro_rules! arithmetic {
    ($($trait:ident $method:ident $operator:ident),*) => { $(
        impl<R: IntoExpr> std::ops::$trait<R> for Expr {
            type Output = Expr;

            fn $method(self, rhs: R) -> Expr {
                Expr(ExprKind::Binary(Box::new(self), Arithmetic::$operator, Box::new(rhs.into_expr())))
            }
        }
    )* };
}

arithmetic!(Add add Add, Sub sub Subtract, Mul mul Multiply, Div div Divide, Rem rem Remainder);

impl From<Raw> for Expr {
    fn from(raw: Raw) -> Self {
        Self(ExprKind::Raw(raw))
    }
}

/// A condition that rows must meet.
///
/// Combine conditions with `&` for and, `|` for or, and `!` for not. The operators group as SQL
/// does, so `a & b | c` means `(a and b) or c`. The right side of `&` and `|` may also be a
/// boolean expression or raw SQL, such as `col("active")` or `db::raw!(..)`, and raw SQL may also
/// come first, as in `db::raw!("views > {views}") & col("votes").gt(5)`.
///
/// `filter`, `having`, [`any`], and [`all`] also take an `Option<Condition>`. A `None` adds no
/// condition, so optional filters need no branching.
///
/// ```
/// use laravel::db::{self, col};
///
/// let role: Option<&str> = None;
/// let visible = col("published").eq(true) & !col("deleted_at").is_null();
/// let promoted = visible.clone() & col("featured") | db::raw!("pinned_until > current_timestamp");
/// let filter = db::all([Some(visible), role.map(|role| col("role").eq(role))]);
/// ```
#[derive(Clone, Debug)]
pub struct Condition(pub(crate) ConditionKind);

/// Negation exists only as `Not`, so the compiler chooses `not in`, `is not null`, and similar forms.
#[derive(Clone, Debug)]
pub(crate) enum ConditionKind {
    /// Empty means true.
    All(Vec<Condition>),
    /// Empty means false.
    Any(Vec<Condition>),
    Not(Box<Condition>),
    Compare(Expr, Operator, Expr),
    CompareRow(Vec<(Expr, Expr)>, Operator),
    In(Expr, List),
    Null(Expr),
    Distinct(Expr, Expr),
    Between(Expr, Expr, Expr),
    Like(Expr, Expr, Escape, Case),
    Exists(Arc<Select>),
    JsonContains(Expr, Value<'static>),
    JsonHasKey(Expr),
    Search(Search),
    Expr(Expr),
    /// A condition on a model's column, with the Rust value it compares the column with, which a
    /// find-or-create's create reads.
    Typed(Box<Condition>, Arc<dyn Any + Send + Sync>),
}

/// A `column = value` comparison of a condition, with the comparison's Rust value when a typed
/// column built it.
pub(crate) struct Equality<'a> {
    pub(crate) qualifiers: &'a [String],
    pub(crate) column: &'a str,
    pub(crate) value: Expr,
    pub(crate) typed: Option<Arc<dyn Any + Send + Sync>>,
}

impl<'a> Equality<'a> {
    fn new(column: &'a ColumnRef, name: &'a str, value: Expr) -> Self {
        Self {
            qualifiers: &column.qualifiers,
            column: name,
            value,
            typed: None,
        }
    }
}

/// What escapes `%` and `_` in a `like` pattern.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Escape {
    /// The driver's default: `\\` on MySQL and PostgreSQL, and nothing on SQLite.
    Driver,
    /// `\\` on every driver.
    Backslash,
}

/// Whether a `like` match tells upper and lower case apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Case {
    /// PostgreSQL ignores case, and MySQL and SQLite follow their collations.
    Insensitive,
    Sensitive,
}

#[derive(Clone, Debug)]
pub(crate) enum List {
    Items(Vec<Expr>),
    Subquery(Arc<Select>),
}

impl Condition {
    /// Whether the condition runs a subquery, such as a relation's `exists`.
    pub(crate) fn has_subquery(&self) -> bool {
        match &self.0 {
            ConditionKind::Exists(_) | ConditionKind::In(_, List::Subquery(_)) => true,
            ConditionKind::All(conditions) | ConditionKind::Any(conditions) => {
                conditions.iter().any(Self::has_subquery)
            }
            ConditionKind::Not(condition) | ConditionKind::Typed(condition, _) => condition.has_subquery(),
            ConditionKind::Compare(left, _, right)
            | ConditionKind::Distinct(left, right)
            | ConditionKind::Like(left, right, ..) => left.has_subquery() || right.has_subquery(),
            ConditionKind::CompareRow(pairs, _) => pairs
                .iter()
                .any(|(left, right)| left.has_subquery() || right.has_subquery()),
            ConditionKind::In(expr, List::Items(items)) => expr.has_subquery() || items.iter().any(Expr::has_subquery),
            ConditionKind::Between(expr, low, high) => expr.has_subquery() || low.has_subquery() || high.has_subquery(),
            ConditionKind::Null(expr)
            | ConditionKind::JsonContains(expr, _)
            | ConditionKind::JsonHasKey(expr)
            | ConditionKind::Expr(expr) => expr.has_subquery(),
            ConditionKind::Search(_) => false,
        }
    }

    /// The `column = value` comparisons that this condition ANDs together at its top level, as each
    /// column's qualifiers and name with its value. `column is null` counts as `column = null`,
    /// because `eq(None)` builds it.
    pub(crate) fn equalities(&self) -> Vec<Equality<'_>> {
        match &self.0 {
            ConditionKind::All(conditions) => conditions.iter().flat_map(Self::equalities).collect(),
            ConditionKind::Typed(condition, typed) => condition
                .equalities()
                .into_iter()
                .map(|equality| Equality {
                    typed: Some(Arc::clone(typed)),
                    ..equality
                })
                .collect(),
            ConditionKind::Compare(Expr(ExprKind::Column(column)), Operator::Eq, value @ Expr(ExprKind::Value(_))) => {
                column
                    .named()
                    .map(|name| Equality::new(column, name, value.clone()))
                    .into_iter()
                    .collect()
            }
            ConditionKind::Null(Expr(ExprKind::Column(column))) => column
                .named()
                .map(|name| Equality::new(column, name, Expr(ExprKind::Null)))
                .into_iter()
                .collect(),
            _ => Vec::new(),
        }
    }

    /// This condition, with `value`, the Rust value that it compares a model's column with.
    pub(crate) fn typed(self, value: Arc<dyn Any + Send + Sync>) -> Self {
        Self(ConditionKind::Typed(Box::new(self), value))
    }

    const fn always() -> Self {
        Self(ConditionKind::All(Vec::new()))
    }

    /// A condition that no row meets.
    pub(crate) const fn never() -> Self {
        Self(ConditionKind::Any(Vec::new()))
    }

    /// Compare two equal-length tuples lexicographically, as in `(a, b) < (?, ?)`.
    pub(crate) const fn compare_row(pairs: Vec<(Expr, Expr)>, operator: Operator) -> Self {
        Self(ConditionKind::CompareRow(pairs, operator))
    }
}

/// `row_number() over (partition by .. order by ..)`, which numbers each partition's rows from 1.
pub(crate) const fn row_number(partition: Vec<Expr>, order: Vec<Order>) -> Expr {
    Expr(ExprKind::RowNumber(partition, order))
}

impl<T: Into<Self>> std::ops::BitAnd<T> for Condition {
    type Output = Self;

    fn bitand(self, rhs: T) -> Self {
        let rhs = rhs.into();
        let mut conditions = match self.0 {
            ConditionKind::All(conditions) => conditions,
            kind => vec![Self(kind)],
        };
        match rhs.0 {
            ConditionKind::All(more) => conditions.extend(more),
            kind => conditions.push(Self(kind)),
        }

        Self(ConditionKind::All(conditions))
    }
}

impl<T: Into<Self>> std::ops::BitOr<T> for Condition {
    type Output = Self;

    fn bitor(self, rhs: T) -> Self {
        let rhs = rhs.into();
        let mut conditions = match self.0 {
            ConditionKind::Any(conditions) => conditions,
            kind => vec![Self(kind)],
        };
        match rhs.0 {
            ConditionKind::Any(more) => conditions.extend(more),
            kind => conditions.push(Self(kind)),
        }

        Self(ConditionKind::Any(conditions))
    }
}

impl std::ops::Not for Condition {
    type Output = Self;

    fn not(self) -> Self {
        match self.0 {
            ConditionKind::Not(inner) => *inner,
            kind => Self(ConditionKind::Not(Box::new(Self(kind)))),
        }
    }
}

impl<T: Into<Self>> std::ops::BitAndAssign<T> for Condition {
    fn bitand_assign(&mut self, rhs: T) {
        *self = std::mem::replace(self, Self::always()) & rhs;
    }
}

impl<T: Into<Self>> std::ops::BitOrAssign<T> for Condition {
    fn bitor_assign(&mut self, rhs: T) {
        *self = std::mem::replace(self, Self::always()) | rhs;
    }
}

/// A type that `filter`, `having`, [`any`], and [`all`] accept. It may be a condition, a boolean
/// expression, raw SQL, or an `Option` of one of these. A `None` adds no condition, so optional
/// filters need no branching.
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't be a condition",
    label = "expected a condition",
    note = "build one with a comparison such as `col(\"votes\").gt(100)`, or wrap SQL in `db::raw!(..)`"
)]
pub trait IntoCondition {
    /// Return the condition, or `None` when there is no condition to add.
    fn into_condition(self) -> Option<Condition>;
}

impl IntoCondition for Condition {
    fn into_condition(self) -> Option<Condition> {
        Some(self)
    }
}

impl IntoCondition for Expr {
    fn into_condition(self) -> Option<Condition> {
        Some(self.into())
    }
}

impl IntoCondition for Raw {
    fn into_condition(self) -> Option<Condition> {
        Some(self.into())
    }
}

impl<C: IntoCondition> IntoCondition for Option<C> {
    fn into_condition(self) -> Option<Condition> {
        self.and_then(IntoCondition::into_condition)
    }
}

/// Use a boolean expression as a condition, such as a boolean column in `filter(col("active"))`.
impl From<Expr> for Condition {
    fn from(expr: Expr) -> Self {
        Self(ConditionKind::Expr(expr))
    }
}

impl From<Raw> for Condition {
    fn from(raw: Raw) -> Self {
        Self(ConditionKind::Expr(raw.into()))
    }
}

impl<T: Into<Condition>> std::ops::BitAnd<T> for Raw {
    type Output = Condition;

    fn bitand(self, rhs: T) -> Condition {
        Condition::from(self) & rhs
    }
}

impl<T: Into<Condition>> std::ops::BitOr<T> for Raw {
    type Output = Condition;

    fn bitor(self, rhs: T) -> Condition {
        Condition::from(self) | rhs
    }
}

impl std::ops::Not for Raw {
    type Output = Condition;

    fn not(self) -> Condition {
        !Condition::from(self)
    }
}

/// Raw SQL with the values and expressions it captured, which [`db::raw!`](crate::db::raw) returns.
#[derive(Clone, Debug)]
pub struct Raw {
    pub(crate) parts: Vec<RawPart>,
    /// A `{...values}` expansion had no values, which running the query reports.
    pub(crate) empty_list: bool,
}

#[derive(Clone, Debug)]
pub(crate) enum RawPart {
    Sql(SqlStr),
    Expr(Expr),
}

impl Raw {
    pub(super) fn exprs_mut(&mut self) -> impl Iterator<Item = &mut Expr> {
        self.parts.iter_mut().filter_map(|part| match part {
            RawPart::Expr(expr) => Some(expr),
            RawPart::Sql(_) => None,
        })
    }

    /// Select this SQL under a name.
    pub fn alias(self, alias: impl Into<String>) -> Selection {
        Expr::from(self).alias(alias)
    }

    /// Order by this SQL in ascending order.
    pub fn asc(self) -> Order {
        Expr::from(self).asc()
    }

    /// Order by this SQL in descending order. Set the direction with this method instead of
    /// writing it in the SQL, because the builder adds a direction after the SQL.
    ///
    /// ```
    /// use laravel::db;
    ///
    /// let query = db::table("orders").order_by(db::raw!("total - discount").desc());
    /// ```
    pub fn desc(self) -> Order {
        Expr::from(self).desc()
    }

    #[doc(hidden)]
    pub const fn __template() -> Self {
        Self {
            parts: Vec::new(),
            empty_list: false,
        }
    }

    #[doc(hidden)]
    pub fn __verbatim(sql: SqlStr) -> Self {
        Self {
            parts: vec![RawPart::Sql(sql)],
            empty_list: false,
        }
    }

    #[doc(hidden)]
    pub fn __sql(&mut self, sql: &'static str) {
        if !sql.is_empty() {
            self.parts.push(RawPart::Sql(sql.into_sql_str()));
        }
    }

    #[doc(hidden)]
    pub fn __value(&mut self, value: impl IntoExpr) {
        self.parts.push(RawPart::Expr(value.into_expr()));
    }

    #[doc(hidden)]
    pub const fn __end_list(&mut self, empty: bool) {
        self.empty_list |= empty;
    }
}

/// A type that a query accepts where it takes a value. Strings, numbers, and other values become
/// bound parameters. Expressions, raw SQL, conditions, and queries pass through unchanged.
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't be used as a value in a query",
    label = "expected a value or an expression",
    note = "use `col(..)` for a column, `db::raw!(..)` for SQL, or a type that converts into `db::Value`"
)]
pub trait IntoExpr {
    /// Convert the value into an expression.
    fn into_expr(self) -> Expr;
}

impl<'a, T: Into<Value<'a>>> IntoExpr for T {
    fn into_expr(self) -> Expr {
        Expr(ExprKind::Value(self.into().into_owned()))
    }
}

impl IntoExpr for Expr {
    fn into_expr(self) -> Expr {
        self
    }
}

impl IntoExpr for Raw {
    fn into_expr(self) -> Expr {
        self.into()
    }
}

impl IntoExpr for Condition {
    fn into_expr(self) -> Expr {
        Expr(ExprKind::Condition(Box::new(self)))
    }
}

/// Accept references to these expressions, because `db::raw!` captures by reference.
macro_rules! borrowed_exprs {
    ($([$($generic:ident),*] $type:ty),+ $(,)?) => { $(
        impl<$($generic),*> $crate::db::IntoExpr for &$type {
            fn into_expr(self) -> $crate::db::Expr {
                self.clone().into_expr()
            }
        }
        impl<$($generic),*> $crate::db::IntoExpr for &&$type {
            fn into_expr(self) -> $crate::db::Expr {
                (*self).into_expr()
            }
        }
    )+ };
}
pub(crate) use borrowed_exprs;

borrowed_exprs!([] Expr, [] Raw, [] Condition, [] Option<Expr>, [M] Builder<M>);

/// `None` writes SQL `null`, so an optional expression such as `embedding.map(db::vector)` writes
/// either the expression or NULL.
impl IntoExpr for Option<Expr> {
    fn into_expr(self) -> Expr {
        self.unwrap_or(Expr(ExprKind::Null))
    }
}

/// A query in a value position becomes a subquery that returns one value.
impl<M> IntoExpr for Builder<M> {
    fn into_expr(self) -> Expr {
        Expr(ExprKind::Subquery(Arc::new(self.select)))
    }
}

/// A type that a query accepts where it takes a column. Strings parse as column names, and
/// expressions pass through unchanged.
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't name a column",
    label = "expected a column name or an expression",
    note = "pass a name such as `\"users.email\"`, or an expression such as `col(..)` or `db::raw!(..)`"
)]
pub trait IntoColumn {
    /// Convert the value into a column expression.
    fn into_column(self) -> Expr;
}

impl IntoColumn for &str {
    fn into_column(self) -> Expr {
        col(self)
    }
}

impl IntoColumn for String {
    fn into_column(self) -> Expr {
        col(self)
    }
}

impl IntoColumn for &String {
    fn into_column(self) -> Expr {
        col(self)
    }
}

impl IntoColumn for Expr {
    fn into_column(self) -> Expr {
        self
    }
}

impl IntoColumn for Raw {
    fn into_column(self) -> Expr {
        self.into()
    }
}

/// A column that [`Builder::in_order_of`] orders by, for values of type `V`.
///
/// A column name or an expression accepts values of any type. A model column accepts only values
/// of its own type, as its comparisons do.
///
/// ```no_run
/// # use laravel::model::model;
/// # #[model] pub struct Issue { pub id: i64, pub status: String }
/// let issues = Issue::query().in_order_of(Issue::status, ["open", "closed"]);
/// ```
///
/// A value of another type doesn't compile:
///
/// ```compile_fail
/// # use laravel::model::model;
/// # #[model] pub struct Issue { pub id: i64, pub status: String }
/// let issues = Issue::query().in_order_of(Issue::id, ["open", "closed"]);
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't name a column",
    label = "expected a column name, an expression, or a model column",
    note = "pass a name such as `\"status\"`, an expression such as `col(..)`, or a model column"
)]
pub trait InOrderOfColumn<V> {
    #[doc(hidden)]
    fn __into_column(self) -> Expr;
}

macro_rules! untyped_in_order_of_columns {
    ($($column:ty),*) => { $(
        impl<V> InOrderOfColumn<V> for $column {
            fn __into_column(self) -> Expr {
                self.into_column()
            }
        }
    )* };
}

untyped_in_order_of_columns!(&str, String, &String, Expr, Raw);

/// A column that [`latest`](Builder::latest) and [`oldest`](Builder::oldest) order by.
///
/// On a [`db::table`](super::table) query, the column is a name or an expression, as
/// [`order_by`](Builder::order_by) takes. On a model query, it is a column of the query's model,
/// such as `Post::created_at`. The query of a `#[belongs_to_many]`
/// relation's related models also accepts a column of its [`JoinRow`](crate::model::JoinRow),
/// such as `Membership::created_at`.
///
/// ```no_run
/// # use laravel::model::model;
/// # #[model] pub struct Post { pub id: i64, pub created_at: laravel::time::Timestamp }
/// use laravel::db;
///
/// let events = db::table("events").latest("created_at");
/// let active = db::table("posts").latest(db::raw!("coalesce(updated_at, created_at)"));
/// let posts = Post::query().latest(Post::created_at);
/// ```
///
/// A model query doesn't take a column name:
///
/// ```compile_fail
/// # use laravel::model::model;
/// # #[model] pub struct Post { pub id: i64, pub created_at: laravel::time::Timestamp }
/// let posts = Post::query().latest("created_at");
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't order this query by recency",
    label = "expected a column of the query's model or of a join row, or a column name or expression on a `db::table` query",
    note = "on a model query, pass the model's column, such as `Post::created_at`"
)]
pub trait OrderColumn<M> {
    #[doc(hidden)]
    fn __order(self, direction: Direction) -> Order;
}

macro_rules! untyped_order_columns {
    ($($column:ty),*) => { $(
        impl OrderColumn<()> for $column {
            fn __order(self, direction: Direction) -> Order {
                self.into_column().order(direction)
            }
        }
    )* };
}

untyped_order_columns!(&str, String, Expr, Raw);

/// A type that [`Expr::is_in`] accepts as its list, which may be a collection of values or a
/// query.
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't be the list of `is_in`",
    label = "expected a list of values or a query",
    note = "pass an array, a `Vec`, a slice, or a reference to one, or a query such as `db::table(..)`"
)]
pub trait IntoList {
    #[doc(hidden)]
    fn __in(self, expr: Expr) -> Condition;
}

impl<I: IntoIterator<Item: IntoExpr>> IntoList for I {
    fn __in(self, expr: Expr) -> Condition {
        let items = self.into_iter().map(IntoExpr::into_expr).collect();
        Condition(ConditionKind::In(expr, List::Items(items)))
    }
}

impl<M> IntoList for Builder<M> {
    fn __in(self, expr: Expr) -> Condition {
        Condition(ConditionKind::In(expr, List::Subquery(Arc::new(self.select))))
    }
}

/// One item of a select list. A string names a column and may give it an alias, such as
/// `"users.name as author"`.
#[derive(Clone, Debug)]
pub struct Selection {
    pub(crate) expr: Expr,
    pub(crate) alias: Option<String>,
}

impl Selection {
    /// The name the database returns this selection under, when it has one.
    pub(crate) fn output_name(&self) -> Option<&str> {
        match (&self.alias, &self.expr.0) {
            (Some(alias), _) => Some(alias),
            (None, ExprKind::Column(column)) => column.named(),
            _ => None,
        }
    }
}

impl From<&str> for Selection {
    fn from(name: &str) -> Self {
        match split_alias(name) {
            (name, Some(alias)) => col(name).alias(alias),
            (name, None) => col(name).into(),
        }
    }
}

impl From<String> for Selection {
    fn from(name: String) -> Self {
        name.as_str().into()
    }
}

impl<T: Clone + Into<Selection>> From<&T> for Selection {
    fn from(item: &T) -> Self {
        item.clone().into()
    }
}

impl From<Expr> for Selection {
    fn from(expr: Expr) -> Self {
        Self { expr, alias: None }
    }
}

impl From<Raw> for Selection {
    fn from(raw: Raw) -> Self {
        Expr::from(raw).into()
    }
}

/// Split `name as alias`, matching `as` in any case.
fn split_alias(text: &str) -> (&str, Option<&str>) {
    match text.to_ascii_lowercase().rfind(" as ") {
        Some(index) => (text[..index].trim(), Some(text[index + 4..].trim())),
        None => (text.trim(), None),
    }
}

/// A type that a query accepts as a select list. It may be an array or `Vec` of one item type, or
/// a tuple that mixes item types.
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't be a select list",
    label = "expected an array of names or a tuple of items",
    note = "pass names such as `[\"id\", \"name\"]`, or a tuple to mix names and expressions, such as `(\"id\", col(\"votes\").sum().alias(\"total\"))`"
)]
pub trait IntoSelections {
    /// Convert the value into select list items.
    fn into_selections(self) -> Vec<Selection>;
}

impl<T: Into<Selection>, const N: usize> IntoSelections for [T; N] {
    fn into_selections(self) -> Vec<Selection> {
        self.into_iter().map(Into::into).collect()
    }
}

impl<T: Into<Selection>> IntoSelections for Vec<T> {
    fn into_selections(self) -> Vec<Selection> {
        self.into_iter().map(Into::into).collect()
    }
}

impl<'a, T> IntoSelections for &'a [T]
where
    &'a T: Into<Selection>,
{
    fn into_selections(self) -> Vec<Selection> {
        self.iter().map(Into::into).collect()
    }
}

impl<'a, T, const N: usize> IntoSelections for &'a [T; N]
where
    &'a T: Into<Selection>,
{
    fn into_selections(self) -> Vec<Selection> {
        self.as_slice().into_selections()
    }
}

impl<'a, T> IntoSelections for &'a Vec<T>
where
    &'a T: Into<Selection>,
{
    fn into_selections(self) -> Vec<Selection> {
        self.as_slice().into_selections()
    }
}

macro_rules! selection_tuples {
    ($(($($item:ident),+)),+) => { $(
        impl<$($item: Into<Selection>),+> IntoSelections for ($($item,)+) {
            #[expect(non_snake_case, reason = "the bindings reuse the type parameter names")]
            fn into_selections(self) -> Vec<Selection> {
                let ($($item,)+) = self;
                vec![$($item.into()),+]
            }
        }
    )+ };
}

selection_tuples!(
    (A),
    (A, B),
    (A, B, C),
    (A, B, C, D),
    (A, B, C, D, E),
    (A, B, C, D, E, F),
    (A, B, C, D, E, F, G),
    (A, B, C, D, E, F, G, H),
    (A, B, C, D, E, F, G, H, I),
    (A, B, C, D, E, F, G, H, I, J),
    (A, B, C, D, E, F, G, H, I, J, K),
    (A, B, C, D, E, F, G, H, I, J, K, L)
);

/// A sort direction.
///
/// Parse a direction from a request with `"desc".parse()`, which ignores case. Any text other than
/// `asc` or `desc` fails with an error that responds with a 400.
///
/// ```
/// use laravel::db::{Direction, col};
///
/// let direction: Direction = "DESC".parse()?;
/// let order = col("created_at").order(direction);
/// # Ok::<_, laravel::Error>(())
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    /// Smallest values first.
    Asc,
    /// Largest values first.
    Desc,
}

impl FromStr for Direction {
    type Err = crate::Error;

    fn from_str(direction: &str) -> crate::Result<Self> {
        if direction.eq_ignore_ascii_case("asc") {
            Ok(Self::Asc)
        } else if direction.eq_ignore_ascii_case("desc") {
            Ok(Self::Desc)
        } else {
            Err(crate::abort_with(400, "The sort direction must be asc or desc."))
        }
    }
}

/// One item of an `order by`, which is either a column name in ascending order or an expression
/// with a direction.
#[derive(Clone, Debug)]
pub struct Order {
    pub(crate) expr: Expr,
    pub(crate) direction: Direction,
    /// Whether the ordered model column's type can hold NULL, which a cursor can't place.
    pub(crate) nullable: bool,
}

impl From<&str> for Order {
    fn from(name: &str) -> Self {
        col(name).asc()
    }
}

impl From<String> for Order {
    fn from(name: String) -> Self {
        col(name).asc()
    }
}

impl From<Expr> for Order {
    fn from(expr: Expr) -> Self {
        expr.asc()
    }
}

impl From<Raw> for Order {
    fn from(raw: Raw) -> Self {
        Expr::from(raw).asc()
    }
}

/// A table that a query reads from or joins. It may be a table name with an optional alias, such
/// as `"users as u"`, a subquery from [`sub`](crate::db::sub), or raw SQL. A query from
/// [`union`](crate::db::union) reads from the rows of its queries.
#[derive(Clone, Debug)]
pub struct Source(pub(crate) SourceKind);

impl Source {
    pub(super) fn qualifier(&self) -> Option<String> {
        match &self.0 {
            SourceKind::Table { alias: Some(alias), .. } | SourceKind::Subquery { alias, .. } => Some(alias.clone()),
            SourceKind::Table { name, .. } => Some(name.to_string()),
            SourceKind::Union { queries, .. } => Some(union_alias(queries).to_owned()),
            SourceKind::Raw(_) => None,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum SourceKind {
    Table {
        name: TableName,
        alias: Option<String>,
    },
    Subquery {
        query: Arc<Select>,
        alias: String,
    },
    /// The rows of `queries`, which [`union`](crate::db::union) and
    /// [`union_all`](crate::db::union_all) build. Each query keeps its own clauses.
    Union {
        all: bool,
        queries: Vec<Arc<Select>>,
    },
    Raw(Raw),
}

/// The name a union reads under as a derived table: its first query's table, so that the first
/// query's qualified columns, such as a model's `"songs"."plays"`, still name its columns.
pub(crate) fn union_alias(queries: &[Arc<Select>]) -> &str {
    match queries.first().map(|query| &query.from.0) {
        Some(SourceKind::Table { alias: Some(alias), .. } | SourceKind::Subquery { alias, .. }) => alias,
        Some(SourceKind::Table { name, alias: None }) => &name.name,
        Some(SourceKind::Union { queries, .. }) => union_alias(queries),
        Some(SourceKind::Raw(_)) | None => "union",
    }
}

impl From<&str> for Source {
    fn from(text: &str) -> Self {
        let (name, alias) = split_alias(text);
        Self(SourceKind::Table {
            name: TableName::parse(name),
            alias: alias.map(str::to_owned),
        })
    }
}

impl From<String> for Source {
    fn from(text: String) -> Self {
        text.as_str().into()
    }
}

impl From<Raw> for Source {
    fn from(raw: Raw) -> Self {
        Self(SourceKind::Raw(raw))
    }
}

/// Column names and the values to write to them, in order. Build them with
/// [`values!`](crate::db::values) or with [`Values::set`].
///
/// ```
/// use laravel::db::{Values, col};
///
/// let values = Values::new().set("name", "Taylor").set("votes", col("votes") + 1);
/// ```
#[derive(Clone, Debug, Default)]
pub struct Values(pub(crate) Vec<(Target, Expr)>);

impl Values {
    /// Return an empty set of values.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set `column` to `value`, replacing any earlier value for the same column. In an update, a
    /// JSON path such as `"options->theme"` sets one key inside a JSON column.
    #[must_use]
    pub fn set(mut self, column: impl AsRef<str>, value: impl IntoExpr) -> Self {
        self.put(Target::parse(column.as_ref()), value.into_expr());
        self
    }

    /// Set each of `other`'s columns, replacing a column this already has.
    pub(crate) fn merge(&mut self, other: &Self) {
        for (column, value) in &other.0 {
            self.put(column.clone(), value.clone());
        }
    }

    fn put(&mut self, column: Target, value: Expr) {
        match self.0.iter_mut().find(|(existing, _)| *existing == column) {
            Some((_, existing)) => *existing = value,
            None => self.0.push((column, value)),
        }
    }

    /// Whether `other` sets the same columns, in the same order, so the two can be rows of one insert.
    pub(crate) fn same_columns(&self, other: &Self) -> bool {
        self.0.len() == other.0.len() && self.0.iter().zip(&other.0).all(|((left, _), (right, _))| left == right)
    }

    /// How many columns these values set.
    pub(crate) const fn len(&self) -> usize {
        self.0.len()
    }

    /// The value set for `column`, a plain column name.
    pub(crate) fn get(&self, column: &str) -> Option<&Expr> {
        self.0.iter().find_map(|(existing, value)| match existing {
            Target::Column(col) if col.qualifiers.is_empty() && col.named() == Some(column) => Some(value),
            _ => None,
        })
    }

    /// Set a plain `column` using `value` unless it's already set.
    pub(crate) fn set_if_missing<E: IntoExpr>(&mut self, column: &str, value: impl FnOnce() -> E) {
        if self.get(column).is_none() {
            self.0.push((Target::parse(column), value().into_expr()));
        }
    }

    pub(crate) fn conditions(&self) -> impl Iterator<Item = Condition> {
        self.0
            .iter()
            .map(|(column, value)| Expr::from(column.clone()).eq(value.clone()))
    }
}
