//! Pages that start after a cursor, which holds the ordered values of the last row of the previous
//! page.

use std::borrow::Cow;

use base64::Engine as _;
use base64::engine::DecodePaddingMode;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use serde::{Serialize, Serializer};
use serde_json::{Map, Value as Json};

use super::{Paginate, Urls, pending};
use crate::db::{Builder, Row, Value};
use crate::error::ErrorInternals as _;

/// URL-safe base64 that writes no padding and reads a cursor with or without it.
const CURSOR: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::URL_SAFE,
    GeneralPurposeConfig::new()
        .with_encode_padding(false)
        .with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// A page of items that starts after the last item of the previous page, or before the first item
/// of the next page. A query's [`cursor_paginate`](crate::db::Builder::cursor_paginate) returns
/// one.
///
/// A cursor is URL-safe base64 text that holds the values of one row's ordered columns. If the
/// request has no cursor, or its text isn't a cursor of the query's ordering, the query fetches the
/// first page.
///
/// A `CursorPaginator` serializes with its items under `data`, along with `path`, `per_page`,
/// `next_cursor`, `next_page_url`, `prev_cursor`, and `prev_page_url`.
#[derive(Clone, Debug)]
pub struct CursorPaginator<T> {
    items: Vec<T>,
    per_page: u64,
    /// The cursor this page was fetched after, or `None` for the first page.
    cursor: Option<Cursor>,
    /// The cursor as the request wrote it.
    requested: Option<String>,
    /// Whether the query found a row past the page, in the direction the page was fetched.
    has_more: bool,
    /// The cursors that point before the first item and after the last item.
    edges: Option<(Cursor, Cursor)>,
    urls: Urls,
}

impl<T> CursorPaginator<T> {
    /// Return the items on this page.
    pub fn items(&self) -> &[T] {
        &self.items
    }

    /// Return the items on this page by value.
    pub fn into_items(self) -> Vec<T> {
        self.items
    }

    /// Replace each item with the value that `map` returns for it, such as a response struct for a
    /// model.
    pub fn map<U>(self, map: impl FnMut(T) -> U) -> CursorPaginator<U> {
        CursorPaginator {
            items: self.items.into_iter().map(map).collect(),
            per_page: self.per_page,
            cursor: self.cursor,
            requested: self.requested,
            has_more: self.has_more,
            edges: self.edges,
            urls: self.urls,
        }
    }

    /// Return the number of items that a page holds.
    pub const fn per_page(&self) -> u64 {
        self.per_page
    }

    /// Return whether this is the first page.
    pub fn on_first_page(&self) -> bool {
        match &self.cursor {
            None => true,
            Some(cursor) => !cursor.points_to_next && !self.has_more,
        }
    }

    /// Return whether another page follows this one.
    pub fn has_more_pages(&self) -> bool {
        match &self.cursor {
            None => self.has_more,
            Some(cursor) => !cursor.points_to_next || self.has_more,
        }
    }

    /// Return the cursor of the previous page, or `None` on the first page.
    pub fn previous_cursor(&self) -> Option<String> {
        let (first, _) = self.edges.as_ref().filter(|_| !self.on_first_page())?;
        Some(first.encode())
    }

    /// Return the cursor of the next page, or `None` on the last page.
    pub fn next_cursor(&self) -> Option<String> {
        let (_, last) = self.edges.as_ref().filter(|_| self.has_more_pages())?;
        Some(last.encode())
    }

    /// Return the query parameter name used in generated page URLs, such as `"cursor"`.
    pub fn cursor_name(&self) -> &str {
        &self.urls.name
    }

    /// Return the URL of the previous page, or `None` on the first page.
    pub fn previous_page_url(&self) -> Option<String> {
        self.previous_cursor().map(|cursor| self.urls.url(&cursor))
    }

    /// Return the URL of the next page, or `None` on the last page.
    pub fn next_page_url(&self) -> Option<String> {
        self.next_cursor().map(|cursor| self.urls.url(&cursor))
    }

    /// Keep the current request's query parameters, such as filters, in the page URLs.
    #[must_use]
    pub fn with_query_string(mut self) -> Self {
        self.urls.with_query_string();
        self
    }

    /// Add query parameters to the page URLs. Pass key-value pairs, such as `[("view", "grid")]`,
    /// or a struct, such as the request's filters. A `None` value adds no parameter.
    ///
    /// # Panics
    /// Panics when `query` isn't a list of pairs or a struct of single values. For example, a field
    /// that holds a struct or a list panics.
    #[must_use]
    #[track_caller]
    pub fn appends(mut self, query: impl Serialize) -> Self {
        self.urls.append(&query);
        self
    }

    /// Build the page URLs from `path`, such as `/admin/users`, instead of from the request's URL.
    #[must_use]
    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.urls.path = path.into();
        self
    }
}

impl<T: Serialize> Serialize for CursorPaginator<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Page<'a, T> {
            data: &'a [T],
            path: &'a str,
            per_page: u64,
            next_cursor: Option<String>,
            next_page_url: Option<String>,
            prev_cursor: Option<String>,
            prev_page_url: Option<String>,
        }

        let next_cursor = self.next_cursor();
        let prev_cursor = self.previous_cursor();
        Page {
            data: &self.items,
            path: &self.urls.path,
            per_page: self.per_page,
            next_page_url: next_cursor.as_deref().map(|cursor| self.urls.url(cursor)),
            next_cursor,
            prev_page_url: prev_cursor.as_deref().map(|cursor| self.urls.url(cursor)),
            prev_cursor,
        }
        .serialize(serializer)
    }
}

impl<T> laravel_core::http::Paginated for CursorPaginator<T> {
    fn page_param(&self) -> &str {
        self.cursor_name()
    }

    fn previous_page_url(&self) -> Option<String> {
        Self::previous_page_url(self)
    }

    fn next_page_url(&self) -> Option<String> {
        Self::next_page_url(self)
    }
}

#[cfg(feature = "inertia")]
impl<T> ::inertia::ProvidesScrollMetadata for CursorPaginator<T> {
    fn scroll_metadata(&self) -> ::inertia::ScrollMetadata {
        let current = self.requested.clone().filter(|_| !self.on_first_page());

        ::inertia::ScrollMetadata::cursors(&self.urls.name, self.previous_cursor(), self.next_cursor(), current)
    }
}

/// Where a page starts: the ordered columns' values of a row, and whether the page holds the rows
/// after that row or the rows before it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Cursor {
    values: Vec<(String, Value<'static>)>,
    points_to_next: bool,
}

impl Cursor {
    /// URL-safe base64 of a JSON object with each column's value and `_pointsToNextItems`. A value
    /// that JSON has no type for, such as a timestamp, is an object that names its type, so it
    /// binds as that type again.
    fn encode(&self) -> String {
        let mut object = Map::new();
        for (column, value) in &self.values {
            object.insert(column.clone(), to_json(value));
        }
        object.insert("_pointsToNextItems".to_owned(), Json::Bool(self.points_to_next));

        CURSOR.encode(Json::Object(object).to_string())
    }

    /// The cursor `encode` wrote, or `None` when `encoded` isn't one.
    fn decode(encoded: &str) -> Option<Self> {
        let json = CURSOR.decode(encoded).ok()?;
        let Json::Object(mut object) = serde_json::from_slice(&json).ok()? else {
            return None;
        };
        let Json::Bool(points_to_next) = object.remove("_pointsToNextItems")? else {
            return None;
        };
        let values = object
            .into_iter()
            .map(|(column, value)| Some((column, from_json(value)?)))
            .collect::<Option<_>>()?;

        Some(Self { values, points_to_next })
    }

    fn value(&self, column: &str) -> Option<&Value<'static>> {
        self.values
            .iter()
            .find(|(name, _)| name == column)
            .map(|(_, value)| value)
    }
}

/// `value` as JSON, with each type JSON lacks under a key that names it.
fn to_json(value: &Value<'static>) -> Json {
    let tagged = |tag: &str, value: String| Json::Object(Map::from_iter([(tag.to_owned(), Json::String(value))]));

    match value {
        Value::Boolean(Some(value)) => Json::Bool(*value),
        Value::SmallInteger(Some(value)) => Json::from(*value),
        Value::Integer(Some(value)) => Json::from(*value),
        Value::BigInteger(Some(value)) => Json::from(*value),
        Value::UnsignedInteger(Some(value)) => Json::from(*value),
        Value::Real(Some(value)) => Json::from(*value),
        Value::Double(Some(value)) => Json::from(*value),
        Value::Text(Some(value)) => Json::String(value.to_string()),
        Value::Date(Some(value)) => tagged("date", value.to_string()),
        Value::Time(Some(value)) => tagged("time", value.to_string()),
        Value::DateTime(Some(value)) => tagged("datetime", value.to_string()),
        Value::Timestamp(Some(value)) => tagged("timestamp", value.to_string()),
        Value::Decimal(Some(value)) => tagged("decimal", value.to_string()),
        Value::Uuid(Some(value)) => tagged("uuid", value.to_string()),
        Value::Ulid(Some(value)) => tagged("ulid", value.to_string()),
        Value::Binary(Some(value)) => tagged("binary", CURSOR.encode(value)),
        _ => Json::Null,
    }
}

/// The value `to_json` wrote, or `None` for JSON it doesn't write.
fn from_json(json: Json) -> Option<Value<'static>> {
    Some(match json {
        Json::Null => return None,
        Json::Bool(value) => value.into(),
        Json::Number(number) => match (number.as_i64(), number.as_u64()) {
            (Some(value), _) => value.into(),
            (None, Some(value)) => value.into(),
            (None, None) => number.as_f64()?.into(),
        },
        Json::String(value) => Value::Text(Some(Cow::Owned(value))),
        Json::Object(object) => {
            let (tag, Json::String(value)) = object.into_iter().next()? else {
                return None;
            };
            match tag.as_str() {
                "date" => value.parse::<crate::time::civil::Date>().ok()?.into(),
                "time" => value.parse::<crate::time::civil::Time>().ok()?.into(),
                "datetime" => value.parse::<crate::time::civil::DateTime>().ok()?.into(),
                "timestamp" => value.parse::<crate::time::Timestamp>().ok()?.into(),
                "decimal" => value.parse::<crate::numeric::Decimal>().ok()?.into(),
                "uuid" => value.parse::<crate::str::Uuid>().ok()?.into(),
                "ulid" => value.parse::<crate::str::Ulid>().ok()?.into(),
                "binary" => CURSOR.decode(value).ok()?.into(),
                _ => return None,
            }
        }
        Json::Array(_) => return None,
    })
}

/// Prepare the query and its row mapper together. Only map the rows that belong to the page,
/// since mapping the extra row could load its relations.
pub(crate) fn cursor_paginate<M, T, F, Fut>(
    query: Builder<M>,
    per_page: u64,
    prepare: impl FnOnce(Builder<M>) -> crate::Result<(Builder, F)> + Send + 'static,
) -> Paginate<CursorPaginator<T>>
where
    M: 'static,
    T: Send + 'static,
    F: FnOnce(Vec<Row>) -> Fut + Send + 'static,
    Fut: Future<Output = crate::Result<Vec<T>>> + Send,
{
    let location = query.call_site();
    pending("cursor", move |urls, requested| {
        let per_page = per_page.max(1);
        let cursor = requested.as_deref().and_then(Cursor::decode);
        Box::pin(async move {
            let mut orders = query::orders(&query).map_err(|message| crate::error::fail(message).at(location))?;
            for order in &mut orders {
                order.position = query.page_key_position(&order.expr).await?;
            }
            // A cursor from another ordering can't place a row, so it reads as the first page...
            let cursor = cursor.filter(|cursor| orders.iter().all(|order| cursor.value(&order.key).is_some()));
            let requested = requested.filter(|_| cursor.is_some());
            let backwards = cursor.as_ref().is_some_and(|cursor| !cursor.points_to_next);
            let page = query::page(query, &orders, cursor.as_ref(), backwards, per_page);
            let (page, map) = prepare(page)?;

            let mut rows = page.into_query().select().await?;
            query::check_not_null(&rows, &orders).map_err(|error| error.at(location))?;
            let has_more = super::trim_page(&mut rows, per_page);
            if backwards {
                rows.reverse();
            }

            let edges = match (rows.first(), rows.last()) {
                (Some(first), Some(last)) => Some((
                    query::cursor_at(first, &orders, false).map_err(|error| error.at(location))?,
                    query::cursor_at(last, &orders, true).map_err(|error| error.at(location))?,
                )),
                _ => None,
            };

            Ok(CursorPaginator {
                items: map(rows).await?,
                per_page,
                cursor,
                requested,
                has_more,
                edges,
                urls,
            })
        })
    })
}

impl<T> Paginate<CursorPaginator<T>> {
    /// Fetch the page after or before `cursor`, such as a cursor from a JSON body, instead of the
    /// page that the request's cursor names.
    ///
    /// Passing `None` reads the request's cursor. If the text isn't a cursor of the query's
    /// ordering, the query fetches the first page.
    pub fn cursor(mut self, cursor: impl IntoCursor) -> Self {
        self.requested = cursor.into_cursor();
        self
    }

    /// Read the cursor from the query parameter `name` instead of `cursor`, and write it to that
    /// parameter in the page URLs. With different names, one page may show two paginated lists.
    pub fn cursor_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }
}

/// Owned or borrowed cursor text that [`Paginate::cursor`] accepts.
pub trait IntoCursor {
    /// Convert the text into an owned cursor, or `None` to use the request's cursor.
    fn into_cursor(self) -> Option<String>;
}

impl IntoCursor for String {
    fn into_cursor(self) -> Option<String> {
        Some(self)
    }
}

impl IntoCursor for &str {
    fn into_cursor(self) -> Option<String> {
        Some(self.to_owned())
    }
}

impl IntoCursor for &String {
    fn into_cursor(self) -> Option<String> {
        self.as_str().into_cursor()
    }
}

impl<T: Into<String>> IntoCursor for Option<T> {
    fn into_cursor(self) -> Option<String> {
        self.map(Into::into)
    }
}

impl<T: AsRef<str>> IntoCursor for &Option<T> {
    fn into_cursor(self) -> Option<String> {
        self.as_ref().map(|cursor| cursor.as_ref().to_owned())
    }
}

mod query {
    use super::Cursor;
    use crate::db::{
        Builder, ColumnName, Condition, DatabaseError, Direction, Expr, ExprKind, Operator, Row, Selection,
    };

    /// A column the page is ordered by.
    pub(super) struct Ordered {
        /// The name the cursor holds the column's value under: the column as the ordering names
        /// it, such as `posts.id`, so two tables' `id` columns stay apart.
        pub(super) key: String,
        /// The name the row holds the column's value under.
        column: String,
        pub(super) position: Option<usize>,
        /// What the ordering names, which may be a select alias.
        pub(super) expr: Expr,
        /// What the cursor compares, with an alias replaced by the expression it names.
        compared: Expr,
        direction: Direction,
        /// Why a row lacks the column, for the error when one does.
        missing: String,
    }

    /// The query's ordering. Each item must be a column or a select alias, so each row's value can
    /// be read back for its cursor.
    pub(super) fn orders<M>(query: &Builder<M>) -> Result<Vec<Ordered>, String> {
        if matches!(query.select.from.0, crate::db::SourceKind::Union { .. }) {
            return Err("`cursor_paginate` can't page through a `union`".to_owned());
        }
        if query.select.order_by.is_empty() {
            return Err("`cursor_paginate` needs an `order_by`, so each row has one place in the order".to_owned());
        }

        let orders = query
            .select
            .order_by
            .iter()
            .map(|order| {
                let column = Selection::from(order.expr.clone())
                    .output_name()
                    .map(str::to_owned)
                    .ok_or("`cursor_paginate` orders by columns only, such as `\"created_at\"`")?;
                let key = qualified(&order.expr).unwrap_or_else(|| column.clone());
                check_source(query, &order.expr, &key, &column)?;
                if order.nullable {
                    return Err(format!(
                        "`cursor_paginate` can't order by `{column}`, an `Option` column, because a cursor can't place a NULL; order by columns that can't be NULL"
                    ));
                }
                // `WHERE` and `HAVING` can't name a select alias, so compare the expression...
                let compared = aliased(query, &order.expr).unwrap_or_else(|| order.expr.clone());
                let missing = missing(query, &column);

                Ok(Ordered {
                    key,
                    column,
                    position: None,
                    expr: order.expr.clone(),
                    compared,
                    direction: order.direction,
                    missing,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;

        for (index, order) in orders.iter().enumerate() {
            if let Some(other) = orders[..index].iter().find(|other| other.column == order.column) {
                return Err(format!(
                    "`cursor_paginate` orders by `{}` and `{}`, which each row holds as `{}`; select one with an alias, such as `\"{} as {}\"`, and order by the alias",
                    other.key,
                    order.key,
                    order.column,
                    order.key,
                    order.key.replace('.', "_"),
                ));
            }
        }

        Ok(orders)
    }

    /// `expr` as the ordering names it, such as `posts.id`, when it's a column.
    fn qualified(expr: &Expr) -> Option<String> {
        let ExprKind::Column(column) = &expr.0 else {
            return None;
        };
        let ColumnName::Named(name) = &column.name else {
            return None;
        };

        Some(
            column
                .qualifiers
                .iter()
                .chain([name])
                .cloned()
                .collect::<Vec<_>>()
                .join("."),
        )
    }

    /// Fail when the ordering names a table's column, but the row holds another value under its
    /// name, such as `posts.created_at` when the ordering names `topics.created_at`.
    fn check_source<M>(query: &Builder<M>, expr: &Expr, key: &str, column: &str) -> Result<(), String> {
        let ExprKind::Column(ordered) = &expr.0 else {
            return Ok(());
        };
        if ordered.qualifiers.is_empty() {
            return Ok(());
        }
        let other = query.select.columns.iter().find(|selection| {
            let same = matches!(
                &selection.expr.0,
                ExprKind::Column(selected)
                    if selected.name == ordered.name
                        && (selected.qualifiers.is_empty() || selected.qualifiers == ordered.qualifiers)
            );
            !same && selection.output_name() == Some(column)
        });

        match other {
            Some(selection) => Err(format!(
                "`cursor_paginate` orders by `{key}`, but each row's `{column}` is {}; select `{key}` with an alias and order by the alias",
                qualified(&selection.expr).map_or_else(|| "another value".to_owned(), |name| format!("`{name}`")),
            )),
            None => Ok(()),
        }
    }

    /// How to put `column` in each row, when the query's rows lack it: order by the alias the
    /// query selects it under, or select it.
    fn missing<M>(query: &Builder<M>, column: &str) -> String {
        let alias = query.select.columns.iter().find_map(|selection| {
            let alias = selection.alias.as_deref()?;
            let selected = Selection::from(selection.expr.clone());
            (selected.output_name() == Some(column)).then_some(alias)
        });

        match alias {
            Some(alias) => format!(
                "`cursor_paginate` reads `{column}` from each row, but the query selects it as `{alias}`, so order by `{alias}`"
            ),
            None if query.model_table.is_some() => format!(
                "`cursor_paginate` reads `{column}` from each row, so order by a column of the model or name the table, such as `authors.{column}`"
            ),
            None => format!("`cursor_paginate` reads `{column}` from each row, so select it"),
        }
    }

    /// The expression that `expr` names when it's an unqualified column with a select alias's name.
    fn aliased<M>(query: &Builder<M>, expr: &Expr) -> Option<Expr> {
        let ExprKind::Column(column) = &expr.0 else {
            return None;
        };
        let ColumnName::Named(name) = &column.name else {
            return None;
        };
        if !column.qualifiers.is_empty() {
            return None;
        }

        query
            .select
            .columns
            .iter()
            .find(|selection| selection.alias.as_deref() == Some(name.as_str()))
            .map(|selection| selection.expr.clone())
    }

    /// `query`, limited to one row more than a page, after `cursor` in the order, or before it
    /// when `backwards`. A grouped query compares in `HAVING`, where aggregates can appear.
    pub(super) fn page<M>(
        mut query: Builder<M>,
        orders: &[Ordered],
        cursor: Option<&Cursor>,
        backwards: bool,
        per_page: u64,
    ) -> Builder<M> {
        let direction = |order: &Ordered| match (order.direction, backwards) {
            (Direction::Asc, false) | (Direction::Desc, true) => Direction::Asc,
            _ => Direction::Desc,
        };
        if let Some(cursor) = cursor {
            let after = after(orders, cursor, &direction);
            query = if query.select.group_by.is_empty() {
                query.filter(after)
            } else {
                query.having(after)
            };
        }
        query.select.order_by = orders
            .iter()
            .map(|order| order.expr.clone().order(direction(order)))
            .collect();

        query
            .without_offset()
            .limit(super::super::limit_with_extra_row(per_page))
    }

    /// The rows past `cursor` in the order: those past its first column's value, or equal to it and
    /// past the rest.
    fn after(orders: &[Ordered], cursor: &Cursor, direction: &impl Fn(&Ordered) -> Direction) -> Condition {
        let (order, rest) = orders.split_first().expect("a cursor query has an ordering");
        let value = cursor
            .value(&order.key)
            .cloned()
            .expect("the cursor has every ordered column");
        let first_direction = direction(order);
        if rest.is_empty() {
            return match first_direction {
                Direction::Asc => order.compared.clone().gt(value),
                Direction::Desc => order.compared.clone().lt(value),
            };
        }
        if orders.iter().all(|other| direction(other) == first_direction) {
            let pairs = orders
                .iter()
                .map(|other| {
                    let value = cursor
                        .value(&other.key)
                        .cloned()
                        .expect("the cursor has every ordered column");
                    (other.compared.clone(), Expr(ExprKind::Value(value)))
                })
                .collect();
            let operator = match first_direction {
                Direction::Asc => Operator::Gt,
                Direction::Desc => Operator::Lt,
            };

            return Condition::compare_row(pairs, operator);
        }

        // Mixed directions rule out a row comparison. PostgreSQL can't start an index scan from...
        // a top-level OR, so bound the first column separately...
        let (bound, past) = match first_direction {
            Direction::Asc => (
                order.compared.clone().ge(value.clone()),
                order.compared.clone().gt(value.clone()),
            ),
            Direction::Desc => (
                order.compared.clone().le(value.clone()),
                order.compared.clone().lt(value.clone()),
            ),
        };

        bound & (past | (order.compared.clone().eq(value) & after(rest, cursor, direction)))
    }

    /// Fail when a row holds NULL in an ordered column. A cursor can't place such a row, so pages
    /// would skip rows.
    pub(super) fn check_not_null(rows: &[Row], orders: &[Ordered]) -> crate::Result<()> {
        for row in rows {
            for order in orders {
                if read(row, order)?.is_null() {
                    let message = format!(
                        "`cursor_paginate` can't order by `{}`, which is NULL in a row; order by columns that can't be NULL",
                        order.key
                    );
                    return Err(crate::error::fail(message));
                }
            }
        }

        Ok(())
    }

    fn read(row: &Row, order: &Ordered) -> crate::Result<crate::db::Value<'static>> {
        let column = order
            .position
            .map_or_else(|| order.column.as_str().into(), crate::db::ColumnIndex::Position);
        row.value(&column)
            .map_err(|error| match error.downcast_ref::<DatabaseError>() {
                Some(DatabaseError::ColumnNotFound(_)) => crate::error::fail(order.missing.clone()),
                _ => error.context(format!("`cursor_paginate` can't read `{}`", order.key)),
            })
    }

    /// The cursor at `row`, pointing at the rows after it, or before it.
    pub(super) fn cursor_at(row: &Row, orders: &[Ordered], points_to_next: bool) -> crate::Result<Cursor> {
        let values = orders
            .iter()
            .map(|order| Ok((order.key.clone(), read(row, order)?)))
            .collect::<crate::Result<_>>()?;

        Ok(Cursor { values, points_to_next })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cursor_keeps_the_type_of_each_value() {
        let cursor = Cursor {
            values: vec![
                (
                    "created_at".into(),
                    "2026-11-04T02:41:00Z".parse::<crate::time::Timestamp>().unwrap().into(),
                ),
                ("id".into(), 42_i64.into()),
                ("slug".into(), "a/b c".into()),
            ],
            points_to_next: false,
        };

        let encoded = cursor.encode();
        let json: Json = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(&encoded)
                .unwrap(),
        )
        .unwrap();

        assert_eq!(
            json,
            serde_json::json!({
                "created_at": { "timestamp": "2026-11-04T02:41:00Z" },
                "id": 42,
                "slug": "a/b c",
                "_pointsToNextItems": false,
            })
        );
        assert_eq!(Cursor::decode(&encoded), Some(cursor));
    }

    #[test]
    fn text_that_isnt_a_cursor_decodes_to_none() {
        for encoded in [
            "",
            "not a cursor",
            "eyJpZCI6MX0",
            "W10",
            "eyJfcG9pbnRzVG9OZXh0SXRlbXMiOiJ5ZXMifQ",
        ] {
            assert_eq!(Cursor::decode(encoded), None, "{encoded}");
        }
    }
}
