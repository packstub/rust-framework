//! The pagination methods of a query that has no model, such as one from
//! [`db::table`](crate::db::table).

use super::{CursorPaginator, Paginate, Paginator, SimplePaginator};
use crate::db::{Builder, FromRow, Row, read};

impl Builder {
    /// Count the matching rows, then fetch the requested page of `per_page` rows and map each row
    /// with [`FromRow`].
    ///
    /// The page number comes from the current request's `page` query parameter, and a `per_page`
    /// of 0 fetches 1 row per page. When no row matches, `paginate` runs only the count. Order the
    /// query so that each row appears on exactly one page.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::db::{self, col};
    ///
    /// #[derive(db::FromRow, serde::Serialize)]
    /// struct User {
    ///     id: i64,
    ///     name: String,
    /// }
    ///
    /// let users = db::table("users")
    ///     .filter(col("active").eq(true))
    ///     .order_by("name")
    ///     .paginate::<User>(15)
    ///     .await?;
    ///
    /// let admins = db::table("users")
    ///     .order_by("name")
    ///     .paginate::<User>(15)
    ///     .page_name("admins")
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Fails when the query's connection can't be resolved, when a query fails, or when a row
    /// doesn't map into `T`.
    #[track_caller]
    pub fn paginate<T: FromRow + Send + 'static>(&self, per_page: u64) -> Paginate<Paginator<T>> {
        let query = self.clone().called_at(self.call_site());
        super::paginate(query, per_page, |page| Box::pin(page.get::<T>()))
    }

    /// Fetch the requested page of `per_page` rows and map each row with [`FromRow`], without
    /// counting every matching row.
    ///
    /// `simple_paginate` fetches one row more than the page holds, to learn whether another page
    /// follows. It reads the page number from the request, as [`Self::paginate`] does.
    ///
    /// # Errors
    /// Fails when the query's connection can't be resolved, when the query fails, or when a row
    /// doesn't map into `T`.
    #[track_caller]
    pub fn simple_paginate<T: FromRow + Send + 'static>(&self, per_page: u64) -> Paginate<SimplePaginator<T>> {
        let query = self.clone().called_at(self.call_site());
        super::simple_paginate(query, per_page, |page| Box::pin(page.get::<T>()))
    }

    /// Fetch the page of `per_page` rows after the current request's `cursor` query parameter,
    /// and map each row with [`FromRow`].
    ///
    /// A page's cursor holds the values of the ordered columns of its last row, so the next page
    /// starts after that row without counting or skipping rows. Rows inserted while a reader pages
    /// through the results don't shift the pages.
    ///
    /// Order the query by columns that can't be NULL and that together hold a different value for
    /// each row, such as `created_at` and then `id`, and select those columns. An ordered column
    /// may be a select alias. If the request has no cursor, or its text isn't a cursor of this
    /// ordering, the query fetches the first page.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::db::{self, col};
    ///
    /// #[derive(db::FromRow, serde::Serialize)]
    /// struct Post {
    ///     id: i64,
    ///     title: String,
    /// }
    ///
    /// let posts = db::table("posts")
    ///     .order_by(col("id").desc())
    ///     .cursor_paginate::<Post>(15)
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Fails when the query has no `order_by`, orders by an expression that isn't a column or an
    /// alias, doesn't select an ordered column, or has a `union`. Also fails when a fetched row
    /// holds NULL in an ordered column, when the query's connection can't be resolved, when the
    /// query fails, or when a row doesn't map into `T`.
    #[track_caller]
    pub fn cursor_paginate<T: FromRow + Send + 'static>(&self, per_page: u64) -> Paginate<CursorPaginator<T>> {
        let query = self.clone().called_at(self.call_site());
        let connection = self.connection_name();
        super::cursor_paginate(query, per_page, move |page| {
            let map = move |rows: Vec<Row>| {
                std::future::ready(rows.iter().map(|row| read(row, connection.as_ref())).collect())
            };
            Ok((page, map))
        })
    }
}
