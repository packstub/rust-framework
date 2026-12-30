//! Pagination. The `laravel::pagination` module of the `laravel-rust` package documents it.

#[cfg(feature = "database")]
use std::fmt;
#[cfg(feature = "database")]
use std::future::IntoFuture;

#[cfg(feature = "database")]
use futures_util::future::BoxFuture;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Serialize, Serializer};

use crate::context::{Context, Internals};

#[cfg(feature = "database")]
mod cursor;
#[cfg(feature = "database")]
mod query;

#[cfg(feature = "database")]
pub(crate) use self::cursor::cursor_paginate;
#[cfg(feature = "database")]
pub use self::cursor::{CursorPaginator, IntoCursor};

/// The characters a query component keeps unencoded: letters, digits, and `-_.~`.
const QUERY_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');

/// A page of items, with the total number of items and a link to every page. A query's
/// [`paginate`](crate::db::Builder::paginate) counts the matching rows and then fetches one page.
///
/// A `Paginator` serializes with its items under `data`, along with `current_page`, `last_page`,
/// `per_page`, `total`, `from`, `to`, `path`, `first_page_url`, `last_page_url`, `prev_page_url`,
/// `next_page_url`, and `links`.
///
/// `from` and `to` are the 1-based positions of the page's first and last items, or `null` on an
/// empty page. `links` is a list of `{ url, label, page, active }` entries to render. The list
/// holds the previous page, the pages around the current page, the first two and last two pages,
/// and the next page. A `...` entry with a `null` URL stands for the pages that the list leaves
/// out.
#[derive(Clone, Debug)]
pub struct Paginator<T> {
    items: Vec<T>,
    total: u64,
    pages: Pages,
    on_each_side: u64,
}

/// A page of items that knows only whether another page follows.
///
/// A query's [`simple_paginate`](crate::db::Builder::simple_paginate) fetches one row more than
/// the page holds instead of counting every row, which suits large tables and "load more" lists.
///
/// A `SimplePaginator` serializes like a [`Paginator`], but without `last_page`, `total`,
/// `last_page_url`, and `links`, and with `current_page_url`.
#[derive(Clone, Debug)]
pub struct SimplePaginator<T> {
    items: Vec<T>,
    has_more: bool,
    pages: Pages,
}

/// Databases take offsets and limits as signed 64-bit integers.
#[cfg(feature = "database")]
const MAX_ROWS: u64 = i64::MAX as u64;

#[cfg(feature = "database")]
fn limit_with_extra_row(per_page: u64) -> u64 {
    per_page.saturating_add(1).min(MAX_ROWS)
}

#[cfg(feature = "database")]
fn trim_page<T>(items: &mut Vec<T>, per_page: u64) -> bool {
    let limit = usize::try_from(per_page).unwrap_or(usize::MAX);
    let has_more = items.len() > limit;
    items.truncate(limit);
    has_more
}

/// Return the page that the current request asks for in its `page` query parameter, for building a
/// [`Paginator`] yourself.
///
/// `current_page` reads the parameter the same way [`paginate`](crate::db::Builder::paginate)
/// does. If the parameter is missing, or isn't a whole number of at least 1, the page is 1. Pages
/// stop at `u32::MAX`, so an offset such as `(page - 1) * 15` can't overflow.
///
/// ```
/// assert_eq!(laravel::pagination::current_page(), 1);
/// ```
pub fn current_page() -> u64 {
    page_number(Urls::current("page").requested())
}

/// The last page a paginator can hold. It keeps the offset of every page within what a database
/// takes, for any page size under two billion.
const MAX_PAGE: u64 = u32::MAX as u64;

fn page_number(requested: Option<&str>) -> u64 {
    requested
        .and_then(|page| page.parse::<u64>().ok())
        .map_or(1, |page| page.clamp(1, MAX_PAGE))
}

/// Which page a paginator holds.
#[derive(Clone, Debug)]
struct Pages {
    current: u64,
    per_page: u64,
    urls: Urls,
}

impl Pages {
    /// The page that `requested` names. A page that isn't a whole number of at least 1 is page 1,
    /// and a page past `MAX_PAGE` is that page.
    fn new(urls: Urls, requested: Option<&str>, per_page: u64) -> Self {
        Self {
            current: page_number(requested),
            per_page: per_page.max(1),
            urls,
        }
    }

    /// The 0-based index of the page's first item.
    const fn offset(&self) -> u64 {
        (self.current - 1).saturating_mul(self.per_page)
    }

    /// The offset of the page's first row, or `None` when it's past any row a table can hold.
    #[cfg(feature = "database")]
    fn fetched_offset(&self) -> Option<u64> {
        Some(self.offset()).filter(|offset| *offset <= MAX_ROWS)
    }

    fn url(&self, page: u64) -> String {
        self.urls.url(&page.max(1).to_string())
    }

    /// The 1-based positions of the first and last items of a page with `count` items.
    fn range(&self, count: usize) -> (Option<u64>, Option<u64>) {
        if count == 0 {
            return (None, None);
        }
        let from = self.offset() + 1;

        (Some(from), Some(from + count as u64 - 1))
    }
}

/// How a paginator builds the URLs of its other pages: the query parameter `name`, set to a page
/// number or a cursor, added to `path`.
#[derive(Clone, Debug)]
struct Urls {
    name: String,
    path: String,
    /// The query parameters that page URLs carry, beside the page.
    query: Vec<(String, String)>,
    /// The current request's query parameters, for `with_query_string`.
    request_query: Vec<(String, String)>,
}

impl Urls {
    /// URLs from the current request's URL, or from the application's URL outside a request.
    fn current(name: &str) -> Self {
        let context = Context::current();
        let (path, request_query) = match context.as_ref().and_then(Context::request) {
            Some(request) => (
                laravel_core::http::url::join(request.origin(), request.path()),
                serde_urlencoded::from_str::<Vec<(String, String)>>(request.query()).unwrap_or_default(),
            ),
            None => (context.as_ref().map_or("/", Context::origin).to_owned(), Vec::new()),
        };

        Self {
            name: name.to_owned(),
            path,
            query: Vec::new(),
            request_query,
        }
    }

    /// The current request's value for the query parameter `name`.
    fn requested(&self) -> Option<&str> {
        self.request_query
            .iter()
            .find(|(key, _)| *key == self.name)
            .map(|(_, value)| value.as_str())
    }

    fn url(&self, page: &str) -> String {
        let fragment_start = self.path.find('#').unwrap_or(self.path.len());
        let (base, fragment) = self.path.split_at(fragment_start);
        let mut url = base.to_owned();
        let mut separator = if base.contains('?') { '&' } else { '?' };
        let parameters = self.query.iter().map(|(key, value)| (key.as_str(), value.as_str()));
        for (key, value) in parameters.chain([(self.name.as_str(), page)]) {
            url.push(separator);
            url.extend(utf8_percent_encode(key, QUERY_COMPONENT));
            url.push('=');
            url.extend(utf8_percent_encode(value, QUERY_COMPONENT));
            separator = '&';
        }
        url.push_str(fragment);

        url
    }

    #[track_caller]
    fn append(&mut self, query: &impl Serialize) {
        let encoded = serde_urlencoded::to_string(query)
            .unwrap_or_else(|error| panic!("`appends` takes key-value pairs or a struct of single values: {error}"));
        let pairs: Vec<(String, String)> =
            serde_urlencoded::from_str(&encoded).expect("`serde_urlencoded` reads what it writes");
        self.replace(pairs);
    }

    fn with_query_string(&mut self) {
        let pairs = std::mem::take(&mut self.request_query);
        self.replace(pairs);
    }

    /// Add `pairs` to page URLs, replacing the values that an earlier call set for their keys. A
    /// key may repeat within `pairs`, as in `tags[]=a&tags[]=b`.
    fn replace(&mut self, mut pairs: Vec<(String, String)>) {
        pairs.retain(|(key, _)| *key != self.name);
        self.query
            .retain(|(existing, _)| pairs.iter().all(|(key, _)| key != existing));
        self.query.extend(pairs);
    }
}

impl<T> Paginator<T> {
    /// Create a paginator for one page of items, out of `total` items.
    ///
    /// The page URLs start from the current request's URL, or from the application's URL outside a
    /// request. Page numbers run from 1 to `u32::MAX`, and a page holds at least 1 item.
    ///
    /// ```
    /// use laravel::pagination::Paginator;
    ///
    /// let page = Paginator::new(vec!["Taylor", "Abigail"], 12, 2, 3);
    ///
    /// assert_eq!(page.last_page(), 6);
    /// assert!(page.has_more_pages());
    /// ```
    pub fn new(items: Vec<T>, total: u64, per_page: u64, current_page: u64) -> Self {
        let page = current_page.to_string();
        Self::of(items, total, Pages::new(Urls::current("page"), Some(&page), per_page))
    }

    const fn of(items: Vec<T>, total: u64, pages: Pages) -> Self {
        Self {
            items,
            total,
            pages,
            on_each_side: 3,
        }
    }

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
    pub fn map<U>(self, map: impl FnMut(T) -> U) -> Paginator<U> {
        Paginator {
            items: self.items.into_iter().map(map).collect(),
            total: self.total,
            pages: self.pages,
            on_each_side: self.on_each_side,
        }
    }

    /// Return the page number, starting at 1.
    pub const fn current_page(&self) -> u64 {
        self.pages.current
    }

    /// Return the number of the last page. When there are no items, the last page is 1.
    pub fn last_page(&self) -> u64 {
        self.total.div_ceil(self.pages.per_page).max(1)
    }

    /// Return the number of items that a page holds.
    pub const fn per_page(&self) -> u64 {
        self.pages.per_page
    }

    /// Return the number of items across all pages.
    pub const fn total(&self) -> u64 {
        self.total
    }

    /// Return whether another page follows this one.
    pub fn has_more_pages(&self) -> bool {
        self.current_page() < self.last_page()
    }

    /// Return the URL of page `page`.
    pub fn url(&self, page: u64) -> String {
        self.pages.url(page)
    }

    /// Return the query parameter name used in generated page URLs, such as `"page"`.
    pub fn page_name(&self) -> &str {
        &self.pages.urls.name
    }

    /// Return the URL of the previous page, or `None` on the first page.
    pub fn previous_page_url(&self) -> Option<String> {
        (self.current_page() > 1).then(|| self.url(self.current_page() - 1))
    }

    /// Return the URL of the next page, or `None` on the last page.
    pub fn next_page_url(&self) -> Option<String> {
        self.has_more_pages().then(|| self.url(self.current_page() + 1))
    }

    /// Keep the current request's query parameters, such as filters and sorting, in the page URLs.
    #[must_use]
    pub fn with_query_string(mut self) -> Self {
        self.pages.urls.with_query_string();
        self
    }

    /// Add query parameters to the page URLs. Pass key-value pairs, such as `[("view", "grid")]`,
    /// or a struct, such as the request's filters. A `None` value adds no parameter.
    ///
    /// ```
    /// use laravel::pagination::Paginator;
    ///
    /// let page = Paginator::new(vec!["Taylor"], 30, 15, 1)
    ///     .appends([("view", Some("grid")), ("sort", None)]);
    ///
    /// assert_eq!(page.next_page_url().unwrap(), "/?view=grid&page=2");
    /// ```
    ///
    /// # Panics
    /// Panics when `query` isn't a list of pairs or a struct of single values. For example, a field
    /// that holds a struct or a list panics.
    #[must_use]
    #[track_caller]
    pub fn appends(mut self, query: impl Serialize) -> Self {
        self.pages.urls.append(&query);
        self
    }

    /// Build the page URLs from `path`, such as `/admin/users`, instead of from the request's URL.
    #[must_use]
    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.pages.urls.path = path.into();
        self
    }

    /// Set how many pages on each side of the current page `links` includes. The default is 3.
    #[must_use]
    pub const fn on_each_side(mut self, count: u64) -> Self {
        self.on_each_side = count;
        self
    }

    /// The page links to render: the previous page, the pages around the current page with the
    /// first and last two pages, and the next page. `...` stands for the pages left out.
    fn links(&self) -> Vec<Link> {
        let current = self.current_page();
        let mut links = vec![Link::Page {
            url: self.previous_page_url(),
            label: format!("&laquo; {}", crate::lang::translate("Previous")),
            page: (current > 1).then(|| current - 1),
            active: false,
        }];
        for (index, range) in self.windows().into_iter().enumerate() {
            if index > 0 {
                links.push(Link::Gap);
            }
            links.extend(range.map(|page| Link::Page {
                url: Some(self.url(page)),
                label: page.to_string(),
                page: Some(page),
                active: page == current,
            }));
        }
        links.push(Link::Page {
            url: self.next_page_url(),
            label: format!("{} &raquo;", crate::lang::translate("Next")),
            page: self.has_more_pages().then(|| current + 1),
            active: false,
        });

        links
    }

    /// The runs of page numbers that `links` shows, with a gap between each run.
    #[expect(clippy::single_range_in_vec_init, reason = "each range is one run of page links")]
    fn windows(&self) -> Vec<std::ops::RangeInclusive<u64>> {
        let (current, last, side) = (self.current_page(), self.last_page(), self.on_each_side);
        if last < side * 2 + 8 {
            return vec![1..=last];
        }
        let window = side + 4;
        let start = 1..=2;
        let finish = last - 1..=last;

        if current <= window {
            vec![1..=window + side, finish]
        } else if current > last - window {
            vec![start, last + 1 - (window + side)..=last]
        } else {
            vec![start, current - side..=current + side, finish]
        }
    }
}

impl<T> SimplePaginator<T> {
    /// The page of `items`, fetched with one item more than the page holds, which tells whether
    /// another page follows.
    #[cfg(feature = "database")]
    fn of(mut items: Vec<T>, pages: Pages) -> Self {
        let has_more = trim_page(&mut items, pages.per_page);

        Self { items, has_more, pages }
    }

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
    pub fn map<U>(self, map: impl FnMut(T) -> U) -> SimplePaginator<U> {
        SimplePaginator {
            items: self.items.into_iter().map(map).collect(),
            has_more: self.has_more,
            pages: self.pages,
        }
    }

    /// Return the page number, starting at 1.
    pub const fn current_page(&self) -> u64 {
        self.pages.current
    }

    /// Return the number of items that a page holds.
    pub const fn per_page(&self) -> u64 {
        self.pages.per_page
    }

    /// Return whether another page follows this one.
    pub const fn has_more_pages(&self) -> bool {
        self.has_more
    }

    /// Return the URL of page `page`.
    pub fn url(&self, page: u64) -> String {
        self.pages.url(page)
    }

    /// Return the query parameter name used in generated page URLs, such as `"page"`.
    pub fn page_name(&self) -> &str {
        &self.pages.urls.name
    }

    /// Return the URL of the previous page, or `None` on the first page.
    pub fn previous_page_url(&self) -> Option<String> {
        (self.current_page() > 1).then(|| self.url(self.current_page() - 1))
    }

    /// Return the URL of the next page, or `None` on the last page.
    pub fn next_page_url(&self) -> Option<String> {
        self.has_more.then(|| self.url(self.current_page() + 1))
    }

    /// Keep the current request's query parameters, such as filters and sorting, in the page URLs.
    #[must_use]
    pub fn with_query_string(mut self) -> Self {
        self.pages.urls.with_query_string();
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
        self.pages.urls.append(&query);
        self
    }

    /// Build the page URLs from `path`, such as `/admin/users`, instead of from the request's URL.
    #[must_use]
    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.pages.urls.path = path.into();
        self
    }
}

/// An entry of a paginator's `links`.
enum Link {
    Page {
        url: Option<String>,
        label: String,
        page: Option<u64>,
        active: bool,
    },
    /// The pages between two runs of links.
    Gap,
}

impl Serialize for Link {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Page<'a> {
            url: &'a Option<String>,
            label: &'a str,
            page: Option<u64>,
            active: bool,
        }
        #[derive(Serialize)]
        struct Gap {
            url: Option<String>,
            label: &'static str,
            active: bool,
        }

        match self {
            Self::Page {
                url,
                label,
                page,
                active,
            } => Page {
                url,
                label,
                page: *page,
                active: *active,
            }
            .serialize(serializer),
            Self::Gap => Gap {
                url: None,
                label: "...",
                active: false,
            }
            .serialize(serializer),
        }
    }
}

impl<T: Serialize> Serialize for Paginator<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Page<'a, T> {
            current_page: u64,
            data: &'a [T],
            first_page_url: String,
            from: Option<u64>,
            last_page: u64,
            last_page_url: String,
            links: Vec<Link>,
            next_page_url: Option<String>,
            path: &'a str,
            per_page: u64,
            prev_page_url: Option<String>,
            to: Option<u64>,
            total: u64,
        }

        let (from, to) = self.pages.range(self.items.len());
        Page {
            current_page: self.current_page(),
            data: &self.items,
            first_page_url: self.url(1),
            from,
            last_page: self.last_page(),
            last_page_url: self.url(self.last_page()),
            links: self.links(),
            next_page_url: self.next_page_url(),
            path: &self.pages.urls.path,
            per_page: self.per_page(),
            prev_page_url: self.previous_page_url(),
            to,
            total: self.total,
        }
        .serialize(serializer)
    }
}

impl<T: Serialize> Serialize for SimplePaginator<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Page<'a, T> {
            current_page: u64,
            current_page_url: String,
            data: &'a [T],
            first_page_url: String,
            from: Option<u64>,
            next_page_url: Option<String>,
            path: &'a str,
            per_page: u64,
            prev_page_url: Option<String>,
            to: Option<u64>,
        }

        let (from, to) = self.pages.range(self.items.len());
        Page {
            current_page: self.current_page(),
            current_page_url: self.url(self.current_page()),
            data: &self.items,
            first_page_url: self.url(1),
            from,
            next_page_url: self.next_page_url(),
            path: &self.pages.urls.path,
            per_page: self.per_page(),
            prev_page_url: self.previous_page_url(),
            to,
        }
        .serialize(serializer)
    }
}

impl<T> laravel_core::http::Paginated for Paginator<T> {
    fn page_param(&self) -> &str {
        self.page_name()
    }

    fn previous_page_url(&self) -> Option<String> {
        Self::previous_page_url(self)
    }

    fn next_page_url(&self) -> Option<String> {
        Self::next_page_url(self)
    }
}

impl<T> laravel_core::http::Paginated for SimplePaginator<T> {
    fn page_param(&self) -> &str {
        self.page_name()
    }

    fn previous_page_url(&self) -> Option<String> {
        Self::previous_page_url(self)
    }

    fn next_page_url(&self) -> Option<String> {
        Self::next_page_url(self)
    }
}

#[cfg(feature = "inertia")]
impl<T> ::inertia::ProvidesScrollMetadata for Paginator<T> {
    fn scroll_metadata(&self) -> ::inertia::ScrollMetadata {
        ::inertia::ScrollMetadata::pages(&self.pages.urls.name, self.current_page(), self.last_page())
    }
}

#[cfg(feature = "inertia")]
impl<T> ::inertia::ProvidesScrollMetadata for SimplePaginator<T> {
    fn scroll_metadata(&self) -> ::inertia::ScrollMetadata {
        let current = self.current_page();

        ::inertia::ScrollMetadata {
            page_name: self.pages.urls.name.clone(),
            previous_page: (current > 1).then(|| (current - 1).into()),
            next_page: self.has_more.then(|| (current + 1).into()),
            current_page: Some(current.into()),
        }
    }
}

/// A page of a query, which the query fetches when you `.await` it.
/// [`paginate`](crate::db::Builder::paginate),
/// [`simple_paginate`](crate::db::Builder::simple_paginate), and
/// [`cursor_paginate`](crate::db::Builder::cursor_paginate) return one.
#[cfg(feature = "database")]
#[must_use = "a query does nothing until it runs"]
pub struct Paginate<P> {
    name: String,
    /// The page number or cursor to fetch, instead of the request's.
    requested: Option<String>,
    fetch: Fetch<P>,
}

/// Fetch a page, given its URLs and the page number or cursor to fetch.
#[cfg(feature = "database")]
type Fetch<P> = Box<dyn FnOnce(Urls, Option<String>) -> BoxFuture<'static, crate::Result<P>> + Send>;

#[cfg(feature = "database")]
impl<P> fmt::Debug for Paginate<P> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Paginate")
            .field("name", &self.name)
            .field("requested", &self.requested)
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "database")]
impl<T> Paginate<Paginator<T>> {
    /// Fetch page `page`, such as a page number from a JSON body, instead of the page that the
    /// request asks for. Passing `None` fetches the page that the request asks for.
    pub fn page(mut self, page: impl Into<Option<u64>>) -> Self {
        self.requested = page.into().map(|page| page.to_string());
        self
    }

    /// Read the page number from the query parameter `name` instead of `page`, and write it to
    /// that parameter in the page URLs. With different names, one page may show two paginated
    /// lists.
    pub fn page_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }
}

#[cfg(feature = "database")]
impl<T> Paginate<SimplePaginator<T>> {
    /// Fetch page `page`, such as a page number from a JSON body, instead of the page that the
    /// request asks for. Passing `None` fetches the page that the request asks for.
    pub fn page(mut self, page: impl Into<Option<u64>>) -> Self {
        self.requested = page.into().map(|page| page.to_string());
        self
    }

    /// Read the page number from the query parameter `name` instead of `page`, and write it to
    /// that parameter in the page URLs. With different names, one page may show two paginated
    /// lists.
    pub fn page_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }
}

#[cfg(feature = "database")]
impl<P: Send + 'static> IntoFuture for Paginate<P> {
    type Output = crate::Result<P>;
    type IntoFuture = BoxFuture<'static, crate::Result<P>>;

    fn into_future(self) -> Self::IntoFuture {
        let urls = Urls::current(&self.name);
        let requested = self.requested.or_else(|| urls.requested().map(str::to_owned));

        (self.fetch)(urls, requested)
    }
}

/// Count the rows `query` matches, then fetch one page of them with `fetch`.
#[cfg(feature = "database")]
pub(crate) fn paginate<M, T, F>(query: crate::db::Builder<M>, per_page: u64, fetch: F) -> Paginate<Paginator<T>>
where
    M: 'static,
    T: Send + 'static,
    F: FnOnce(crate::db::Builder<M>) -> BoxFuture<'static, crate::Result<Vec<T>>> + Send + 'static,
{
    pending("page", move |urls, requested| {
        let pages = Pages::new(urls, requested.as_deref(), per_page);
        Box::pin(async move {
            // The page sets its own limit and offset, so the count leaves the query's out...
            let total = query.clone().without_limit().without_offset().count().await?;

            let items = match pages.fetched_offset() {
                Some(offset) if offset < total => {
                    fetch(query.offset(offset).limit(pages.per_page.min(MAX_ROWS))).await?
                }
                _ => Vec::new(),
            };

            Ok(Paginator::of(items, total, pages))
        })
    })
}

/// Fetch one page of the rows `query` matches with `fetch`, and one row more to learn whether
/// another page follows.
#[cfg(feature = "database")]
pub(crate) fn simple_paginate<M, T, F>(
    query: crate::db::Builder<M>,
    per_page: u64,
    fetch: F,
) -> Paginate<SimplePaginator<T>>
where
    M: 'static,
    T: Send + 'static,
    F: FnOnce(crate::db::Builder<M>) -> BoxFuture<'static, crate::Result<Vec<T>>> + Send + 'static,
{
    pending("page", move |urls, requested| {
        let pages = Pages::new(urls, requested.as_deref(), per_page);
        Box::pin(async move {
            let Some(offset) = pages.fetched_offset() else {
                return Ok(SimplePaginator::of(Vec::new(), pages));
            };
            let limit = limit_with_extra_row(pages.per_page);
            let items = fetch(query.offset(offset).limit(limit)).await?;

            Ok(SimplePaginator::of(items, pages))
        })
    })
}

/// A page of items that `fetch` returns with the total, given the offset and the limit of the
/// page, for framework crates whose pages don't come from a query, such as a search's. The page
/// links keep the request's whole query string. `laravel` doesn't export it.
#[cfg(feature = "database")]
pub fn paginate_with<T, F>(per_page: u64, fetch: F) -> Paginate<Paginator<T>>
where
    T: Send + 'static,
    F: FnOnce(u64, u64) -> BoxFuture<'static, crate::Result<(Vec<T>, u64)>> + Send + 'static,
{
    pending("page", move |mut urls, requested| {
        urls.with_query_string();
        let pages = Pages::new(urls, requested.as_deref(), per_page);
        Box::pin(async move {
            let offset = pages.offset().min(MAX_ROWS);
            let (items, total) = fetch(offset, pages.per_page.min(MAX_ROWS)).await?;

            Ok(Paginator::of(items, total, pages))
        })
    })
}

/// A page of items that `fetch` returns, given the offset and the limit of the page, as
/// [`paginate_with`] does. `fetch` gets one more than the page holds, to learn whether another
/// page follows. `laravel` doesn't export it.
#[cfg(feature = "database")]
pub fn simple_paginate_with<T, F>(per_page: u64, fetch: F) -> Paginate<SimplePaginator<T>>
where
    T: Send + 'static,
    F: FnOnce(u64, u64) -> BoxFuture<'static, crate::Result<Vec<T>>> + Send + 'static,
{
    pending("page", move |mut urls, requested| {
        urls.with_query_string();
        let pages = Pages::new(urls, requested.as_deref(), per_page);
        Box::pin(async move {
            let offset = pages.offset().min(MAX_ROWS);
            let items = fetch(offset, limit_with_extra_row(pages.per_page)).await?;

            Ok(SimplePaginator::of(items, pages))
        })
    })
}

#[cfg(feature = "database")]
fn pending<P>(
    name: &str,
    fetch: impl FnOnce(Urls, Option<String>) -> BoxFuture<'static, crate::Result<P>> + Send + 'static,
) -> Paginate<P> {
    Paginate {
        name: name.to_owned(),
        requested: None,
        fetch: Box::new(fetch),
    }
}
