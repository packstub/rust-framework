use std::sync::{Arc, Mutex};

use laravel::config::database::ConnectionConfig;
use laravel::db::{self, col, values};
use laravel::http::Json;
use laravel::inertia::{ProvidesScrollMetadata, ScrollMetadata};
use laravel::model::{BelongsTo, model};
use laravel::pagination::{CursorPaginator, Paginator};
use laravel::testing::prelude::*;
use laravel::time::Timestamp;
use serde::Serialize;
use serde_json::{Value, json};

#[model]
pub struct Author {
    pub id: i64,
    pub name: String,
}

#[model]
pub struct Book {
    pub id: i64,
    pub author_id: i64,
    pub title: String,
    #[belongs_to]
    pub author: BelongsTo<Author>,
}

#[derive(db::FromRow, Serialize)]
struct Row {
    title: String,
}

#[derive(Serialize)]
struct Listing {
    view: &'static str,
    sort: Option<&'static str>,
}

#[model]
pub struct Article {
    pub id: i64,
    pub author_id: i64,
    pub title: String,
    pub published_at: Timestamp,
    #[belongs_to]
    pub author: BelongsTo<Author>,
}

#[model]
pub struct Note {
    pub id: i64,
    pub pinned_at: Option<Timestamp>,
}

#[derive(db::FromRow)]
struct Doubled {
    doubled: i64,
}

#[derive(db::FromRow)]
struct Busiest {
    author_id: i64,
    articles: i64,
}

#[derive(Debug, db::FromRow, Serialize)]
struct Headline {
    id: i64,
    title: String,
    published_at: Timestamp,
}

fn app() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            let mut connection = ConnectionConfig::new("sqlite::memory:");
            connection.max_connections = 1;
            config.database.default = "app".into();
            config.database.add_connection("app", connection);
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/books/manual", async || {
                    let page = laravel::pagination::current_page();
                    Json(Paginator::new(vec![page], 10, 3, page))
                });
                route.get("/books", async || {
                    let books = db::table("books")
                        .select(["title"])
                        .order_by("id")
                        .paginate::<Row>(3)
                        .await?;
                    Ok::<_, laravel::Error>(Json(books))
                });
                route.get("/books/filtered", async || {
                    let books = db::table("books")
                        .select(["title"])
                        .order_by("id")
                        .paginate::<Row>(3)
                        .await?
                        .with_query_string()
                        .appends(Listing {
                            view: "grid list",
                            sort: None,
                        });
                    Ok::<_, laravel::Error>(Json(books))
                });
                route.get("/books/appended", async || {
                    let books = db::table("books")
                        .select(["title"])
                        .order_by("id")
                        .paginate::<Row>(3)
                        .await?
                        .appends([("view", "grid")])
                        .with_query_string();
                    Ok::<_, laravel::Error>(Json(books))
                });
                route.get("/books/models", async || {
                    let books = Book::query()
                        .with(Book::author)
                        .order_by(Book::id.desc())
                        .limit(1)
                        .paginate(2)
                        .page_name("shelf")
                        .await?;
                    Ok::<_, laravel::Error>(Json(books))
                });
                route.get("/articles", async || {
                    let articles = Article::query()
                        .order_by(Article::published_at.desc())
                        .order_by(Article::id.desc())
                        .cursor_paginate(2)
                        .cursor(None::<String>)
                        .await?
                        .with_query_string();
                    Ok::<_, laravel::Error>(Json(articles))
                });
                route.get("/books/simple", async || {
                    let books = Book::query().order_by(Book::id).simple_paginate(3).await?;
                    Ok::<_, laravel::Error>(Json(books))
                });
                route.get("/books/every", async || {
                    let books = db::table("books")
                        .select(["title"])
                        .order_by("id")
                        .paginate::<Row>(u64::MAX)
                        .await?;
                    Ok::<_, laravel::Error>(Json(books))
                });
                route.get("/books/every/simple", async || {
                    let books = Book::query().order_by(Book::id).simple_paginate(u64::MAX).await?;
                    Ok::<_, laravel::Error>(Json(books))
                });
            });
        })
        .create()
}

/// Seven books by two authors, in title order A to G.
async fn seed(app: &Application) {
    app.scope(async || {
        let connection = db::default_connection()?;
        connection
            .schema()
            .create("authors", |table| {
                table.id();
                table.string("name");
            })
            .await?;
        connection
            .schema()
            .create("books", |table| {
                table.id();
                table.big_integer("author_id");
                table.string("title");
            })
            .await?;
        db::table("authors")
            .insert([values! { name: "Ursula" }, values! { name: "Octavia" }])
            .await?;
        let books: Vec<_> = ["A", "B", "C", "D", "E", "F", "G"]
            .into_iter()
            .enumerate()
            .map(|(index, title)| values! { author_id: index as i64 % 2 + 1, title: title })
            .collect();
        db::table("books").insert(books).await?;

        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap();
}

fn titles(page: &Value) -> Vec<&str> {
    page["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|book| book["title"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn a_query_reads_its_page_from_the_request_and_links_every_page() {
    let app = app();
    seed(&app).await;

    let page = app.get("/books?page=2&sort=title").await.assert_ok().json();

    assert_eq!(
        page,
        json!({
            "current_page": 2,
            "data": [{ "title": "D" }, { "title": "E" }, { "title": "F" }],
            "first_page_url": "http://localhost/books?page=1",
            "from": 4,
            "last_page": 3,
            "last_page_url": "http://localhost/books?page=3",
            "links": [
                { "url": "http://localhost/books?page=1", "label": "&laquo; Previous", "page": 1, "active": false },
                { "url": "http://localhost/books?page=1", "label": "1", "page": 1, "active": false },
                { "url": "http://localhost/books?page=2", "label": "2", "page": 2, "active": true },
                { "url": "http://localhost/books?page=3", "label": "3", "page": 3, "active": false },
                { "url": "http://localhost/books?page=3", "label": "Next &raquo;", "page": 3, "active": false },
            ],
            "next_page_url": "http://localhost/books?page=3",
            "path": "http://localhost/books",
            "per_page": 3,
            "prev_page_url": "http://localhost/books?page=1",
            "to": 6,
            "total": 7,
        })
    );
}

#[tokio::test]
async fn the_last_page_holds_the_remaining_rows_and_links_no_next_page() {
    let app = app();
    seed(&app).await;

    let page = app.get("/books?page=3").await.assert_ok().json();

    assert_eq!(titles(&page), ["G"]);
    assert_eq!((page["from"].clone(), page["to"].clone()), (json!(7), json!(7)));
    assert_eq!(page["next_page_url"], Value::Null);
    assert_eq!(
        page["links"][4],
        json!({ "url": null, "label": "Next &raquo;", "page": null, "active": false })
    );
}

#[tokio::test]
async fn a_page_that_isnt_a_whole_number_of_at_least_one_is_the_first_page() {
    let app = app();
    seed(&app).await;

    for page in ["0", "-2", "two", "2.5", ""] {
        let response = app.get(format!("/books?page={page}")).await.assert_ok().json();
        assert_eq!(response["current_page"], 1, "page={page}");
        assert_eq!(titles(&response), ["A", "B", "C"], "page={page}");
        let manual = app.get(format!("/books/manual?page={page}")).await.assert_ok().json();
        assert_eq!(manual["data"], json!([1]), "page={page}");
    }
    let manual = app.get("/books/manual?page=3").await.assert_ok().json();
    assert_eq!(
        (manual["data"].clone(), manual["current_page"].clone()),
        (json!([3]), json!(3))
    );
}

#[tokio::test]
async fn a_page_past_the_last_page_is_empty() {
    let app = app();
    seed(&app).await;

    let page = app.get("/books?page=9").await.assert_ok().json();

    assert_eq!(titles(&page), Vec::<&str>::new());
    assert_eq!((page["from"].clone(), page["to"].clone()), (Value::Null, Value::Null));
    assert_eq!(page["prev_page_url"], "http://localhost/books?page=8");

    // Pages stop at `u32::MAX`, so a page past it is an empty page too...
    for path in [
        "/books?page=4000000000000000000",
        "/books/simple?page=4000000000000000000",
    ] {
        let far = app.get(path).await.assert_ok().json();
        assert_eq!(far["data"], serde_json::json!([]), "{path}");
    }
}

#[tokio::test]
async fn the_largest_page_size_puts_every_row_on_the_first_page() {
    let app = app();
    seed(&app).await;

    // Limits and offsets past the largest a database takes, an `i64`, aren't query errors...
    for path in ["/books/every", "/books/every/simple"] {
        let first = app.get(path).await.assert_ok().json();
        assert_eq!(first["data"].as_array().map(Vec::len), Some(7), "{path}");

        let second = app.get(format!("{path}?page=2")).await.assert_ok().json();
        assert_eq!(second["data"], json!([]), "{path}");
    }
}

#[tokio::test]
async fn a_manual_paginator_holds_the_largest_page_a_request_can_ask_for() {
    let app = app();

    for page in ["9223372036854775807", "18446744073709551615", "4294967296"] {
        let manual = app.get(format!("/books/manual?page={page}")).await.assert_ok().json();

        assert_eq!(
            (manual["current_page"].clone(), manual["from"].clone()),
            (json!(4_294_967_295_u64), json!(12_884_901_883_u64)),
            "page={page}"
        );
    }
}

#[tokio::test]
async fn page_urls_keep_the_query_string_when_asked() {
    let app = app();
    seed(&app).await;

    let page = app
        .get("/books/filtered?filter%5Bauthor%5D=Ursula%20K&page=2&view=table")
        .await
        .assert_ok()
        .json();

    assert_eq!(
        page["next_page_url"],
        "http://localhost/books/filtered?filter%5Bauthor%5D=Ursula%20K&view=grid%20list&page=3"
    );

    let page = app
        .get("/books/appended?view=table&tags%5B%5D=a&tags%5B%5D=b&page=2")
        .await
        .assert_ok()
        .json();
    assert_eq!(
        page["next_page_url"], "http://localhost/books/appended?view=table&tags%5B%5D=a&tags%5B%5D=b&page=3",
        "the request's value replaces the appended one, as a later `appends` would"
    );
}

#[test]
fn next_page_urls_keep_the_fragment_after_the_query() {
    let page = Paginator::new(vec![1], 2, 1, 1).with_path("/users#list");
    assert_eq!(page.next_page_url().as_deref(), Some("/users?page=2#list"));

    let page = page.with_path("/users#list?details");
    assert_eq!(page.next_page_url().as_deref(), Some("/users?page=2#list?details"));

    let page = page.with_path("/users?sort=name#list").appends([("role", "admin")]);
    assert_eq!(
        page.next_page_url().as_deref(),
        Some("/users?sort=name&role=admin&page=2#list")
    );
}

#[tokio::test]
async fn a_model_query_counts_without_its_limit_and_loads_relations_into_the_page() {
    let app = app();
    seed(&app).await;

    let (page, statements) = statements(&app, async || app.get("/books/models?shelf=2&page=4").await.json()).await;

    assert_eq!(titles(&page), ["E", "D"]);
    assert_eq!(page["data"][0]["author"]["name"], "Ursula");
    assert_eq!(page["data"][1]["author"]["name"], "Octavia");
    assert_eq!(page["total"], 7);
    assert_eq!(page["last_page"], 4);
    assert_eq!(page["next_page_url"], "http://localhost/books/models?shelf=3");
    assert_eq!(statements.len(), 3, "count, page, and author queries: {statements:?}");
}

#[tokio::test]
async fn nothing_to_paginate_runs_only_the_count() {
    let app = app();
    seed(&app).await;
    app.scope(async || db::table("books").delete().await).await.unwrap();

    let (page, statements) = statements(&app, async || app.get("/books").await.json()).await;

    assert_eq!(page["data"], json!([]));
    assert_eq!(page["last_page"], 1);
    assert_eq!(page["last_page_url"], "http://localhost/books?page=1");
    assert_eq!(statements.len(), 1, "{statements:?}");
}

#[tokio::test]
async fn a_simple_page_knows_whether_another_page_follows_without_counting() {
    let app = app();
    seed(&app).await;
    app.scope(async || db::table("books").filter(col("title").eq("G")).delete().await)
        .await
        .unwrap();

    let (first, statements) = statements(&app, async || app.get("/books/simple").await.json()).await;
    let last = app.get("/books/simple?page=2").await.json();

    assert_eq!(statements.len(), 1, "{statements:?}");
    assert_eq!(
        first,
        json!({
            "current_page": 1,
            "current_page_url": "http://localhost/books/simple?page=1",
            "data": [
                { "id": 1, "author_id": 1, "title": "A" },
                { "id": 2, "author_id": 2, "title": "B" },
                { "id": 3, "author_id": 1, "title": "C" },
            ],
            "first_page_url": "http://localhost/books/simple?page=1",
            "from": 1,
            "next_page_url": "http://localhost/books/simple?page=2",
            "path": "http://localhost/books/simple",
            "per_page": 3,
            "prev_page_url": null,
            "to": 3,
        })
    );
    assert_eq!(titles(&last), ["D", "E", "F"]);
    assert_eq!(last["next_page_url"], Value::Null);
}

#[test]
fn links_leave_out_the_pages_far_from_the_current_page() {
    let labels = |page: Paginator<()>| {
        let page = serde_json::to_value(page).unwrap();
        let labels: Vec<String> = page["links"]
            .as_array()
            .unwrap()
            .iter()
            .map(|link| {
                link["label"]
                    .as_str()
                    .unwrap()
                    .replace(" &raquo;", "")
                    .replace("&laquo; ", "")
            })
            .collect();
        labels.join(" ")
    };
    let page = |current| Paginator::new(Vec::<()>::new(), 200, 10, current);

    assert_eq!(labels(page(10)), "Previous 1 2 ... 7 8 9 10 11 12 13 ... 19 20 Next");
    assert_eq!(labels(page(7)), "Previous 1 2 3 4 5 6 7 8 9 10 ... 19 20 Next");
    assert_eq!(labels(page(8)), "Previous 1 2 ... 5 6 7 8 9 10 11 ... 19 20 Next");
    assert_eq!(labels(page(14)), "Previous 1 2 ... 11 12 13 14 15 16 17 18 19 20 Next");
    assert_eq!(
        labels(page(10).on_each_side(1)),
        "Previous 1 2 ... 9 10 11 ... 19 20 Next"
    );
    assert_eq!(
        labels(Paginator::new(vec![(); 10], 130, 10, 1)),
        "Previous 1 2 3 4 5 6 7 8 9 10 11 12 13 Next"
    );
}

#[test]
fn a_paginator_describes_its_pages_to_inertias_infinite_scroll() {
    let middle = Paginator::new(vec![1, 2], 6, 2, 2).scroll_metadata();
    let last = Paginator::new(vec![5, 6], 6, 2, 3).scroll_metadata();

    assert_eq!(middle, ScrollMetadata::pages("page", 2, 3));
    assert_eq!((last.previous_page, last.next_page), (Some(json!(2)), None));
}

/// The SQL of every query that runs while `run` does.
async fn statements<T>(app: &Application, run: impl AsyncFnOnce() -> T) -> (T, Vec<String>) {
    let statements = Arc::new(Mutex::new(Vec::new()));
    let listening = Arc::new(Mutex::new(true));
    app.scope(async || {
        let statements = Arc::clone(&statements);
        let listening = Arc::clone(&listening);
        db::listen(move |query| {
            if *listening.lock().unwrap() {
                statements.lock().unwrap().push(query.sql.clone());
            }
        });
    })
    .await;
    let result = run().await;
    *listening.lock().unwrap() = false;
    let statements = statements.lock().unwrap().clone();

    (result, statements)
}

fn cursor_app(connection: ConnectionConfig) -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(move |config, _| {
            config.database.default = "app".into();
            config.database.add_connection("app", connection);
        })
        .create()
}

/// Five articles, newest first: E, then D and C published at the same second, then B, then A.
async fn seed_articles() -> laravel::Result<()> {
    let connection = db::default_connection()?;
    connection.schema().drop_if_exists("articles").await?;
    connection.schema().drop_if_exists("authors").await?;
    connection
        .schema()
        .create("authors", |table| {
            table.id();
            table.string("name");
        })
        .await?;
    connection
        .schema()
        .create("articles", |table| {
            table.id();
            table.big_integer("author_id");
            table.string("title");
            table.timestamp("published_at");
        })
        .await?;
    db::table("authors").insert(values! { name: "Ursula" }).await?;
    let at = |time: &str| time.parse::<Timestamp>().unwrap();
    let articles: Vec<_> = [
        ("A", at("2026-01-01T09:00:00Z")),
        ("B", at("2026-01-02T09:00:00Z")),
        ("C", at("2026-01-03T09:00:00Z")),
        ("D", at("2026-01-03T09:00:00Z")),
        ("E", at("2026-01-04T09:00:00Z")),
    ]
    .into_iter()
    .map(|(title, published_at)| values! { author_id: 1, title: title, published_at: published_at })
    .collect();
    db::table("articles").insert(articles).await?;

    Ok(())
}

fn headlines() -> db::Builder {
    db::table("articles")
        .select(["id", "title", "published_at"])
        .order_by(col("published_at").desc())
        .order_by(col("id").desc())
}

fn titles_of<T>(page: &CursorPaginator<T>, title: fn(&T) -> &str) -> Vec<String> {
    page.items().iter().map(|item| title(item).to_owned()).collect()
}

fn title(headline: &Headline) -> &str {
    &headline.title
}

fn article_title(article: &Article) -> &str {
    &article.title
}

/// Page forward through the articles, then back from the last page, on the connection the
/// application uses.
async fn cursor_contract(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        seed_articles().await?;

        let first = headlines().cursor_paginate::<Headline>(2).await?;
        assert_eq!(titles_of(&first, title), ["E", "D"]);
        assert_eq!(first.previous_cursor(), None);

        let second = headlines()
            .cursor_paginate::<Headline>(2)
            .cursor(first.next_cursor())
            .await?;
        assert_eq!(
            titles_of(&second, title),
            ["C", "B"],
            "D and C share a time, so `id` orders them"
        );
        assert_eq!(
            first.scroll_metadata(),
            ScrollMetadata::cursors("cursor", None, first.next_cursor(), None)
        );
        assert_eq!(
            second.scroll_metadata(),
            ScrollMetadata::cursors(
                "cursor",
                second.previous_cursor(),
                second.next_cursor(),
                first.next_cursor()
            )
        );

        let last = headlines()
            .cursor_paginate::<Headline>(2)
            .cursor(second.next_cursor().unwrap())
            .await?;
        assert_eq!(titles_of(&last, title), ["A"]);
        assert_eq!(last.next_cursor(), None);
        assert!(!last.has_more_pages());

        let back = headlines()
            .cursor_paginate::<Headline>(2)
            .cursor(last.previous_cursor().unwrap())
            .await?;
        assert_eq!(titles_of(&back, title), ["C", "B"]);
        assert!(back.next_cursor().is_some());
        let start = headlines()
            .cursor_paginate::<Headline>(2)
            .cursor(back.previous_cursor().unwrap())
            .await?;
        assert_eq!(titles_of(&start, title), ["E", "D"]);
        assert!(start.on_first_page());
        assert_eq!(start.previous_cursor(), None);
        assert!(start.next_cursor().is_some());

        let connection = db::default_connection()?;
        connection.schema().drop_if_exists("files").await?;
        connection
            .schema()
            .create("files", |table| {
                table.binary("hash");
            })
            .await?;
        let [low, middle, high] = [vec![0x00_u8, 0xff], vec![0x9f, 0x86], vec![0xba, 0x78]];
        db::table("files")
            .insert([&high, &low, &middle].map(|hash| values! { hash: hash.clone() }))
            .await?;
        let files = db::table("files").select(["hash"]).order_by("hash");
        let first = files.cursor_paginate::<Vec<u8>>(2).await?;
        let next = files.cursor_paginate::<Vec<u8>>(2).cursor(first.next_cursor()).await?;
        assert_eq!(first.items(), [low, middle]);
        assert_eq!(next.items(), [high], "a cursor holds a binary column's bytes");
        assert_eq!(next.next_cursor(), None);

        let articles = Article::query().with(Article::author).cursor_paginate(3).await?;
        let rest = Article::query()
            .with(Article::author)
            .cursor_paginate(3)
            .cursor(articles.next_cursor().unwrap())
            .await?;
        assert_eq!(
            titles_of(&articles, article_title),
            ["A", "B", "C"],
            "an unordered model query pages by its key"
        );
        assert_eq!(titles_of(&rest, article_title), ["D", "E"]);
        assert_eq!(rest.items()[1].author.name, "Ursula");

        // Ordering by a joined column aliases it for the cursor so it can't shadow model columns...
        let by_author = || {
            Article::query()
                .join("authors", col("authors.id").eq(col("articles.author_id")))
                .order_by(col("authors.name"))
                .order_by(Article::id.desc())
        };
        let first = by_author().cursor_paginate(3).await?;
        let next = by_author().cursor_paginate(3).cursor(first.next_cursor().unwrap()).await?;
        assert_eq!(titles_of(&first, article_title), ["E", "D", "C"]);
        assert_eq!(titles_of(&next, article_title), ["B", "A"]);

        // `WHERE` can't name a select alias, so the cursor compares the aliased expression...
        let doubled = db::table("articles")
            .select(("id", (col("id") * 2).alias("doubled")))
            .order_by(col("doubled").desc());
        let first = doubled.cursor_paginate::<Doubled>(2).await?;
        let next = doubled
            .cursor_paginate::<Doubled>(2)
            .cursor(first.next_cursor().unwrap())
            .await?;
        assert_eq!(next.items().iter().map(|row| row.doubled).collect::<Vec<_>>(), [6, 4]);

        // A grouped query compares in `HAVING`, where an aggregate can appear...
        db::table("articles")
            .insert(values! { author_id: 2, title: "F", published_at: "2026-01-05T09:00:00Z".parse::<Timestamp>().unwrap() })
            .await?;
        let busiest = db::table("articles")
            .select(("author_id", col("*").count().alias("articles")))
            .group_by(["author_id"])
            .order_by(col("articles").desc())
            .order_by("author_id");
        let first = busiest.cursor_paginate::<Busiest>(1).await?;
        let next = busiest
            .cursor_paginate::<Busiest>(1)
            .cursor(first.next_cursor().unwrap())
            .await?;
        assert_eq!((first.items()[0].author_id, first.items()[0].articles), (1, 5));
        assert_eq!((next.items()[0].author_id, next.items()[0].articles), (2, 1));
        assert_eq!(next.next_cursor(), None);

        // A distinct model query counts distinct models, not distinct joined rows...
        db::table("authors").insert(values! { name: "Octavia" }).await?;
        let authors = Author::query()
            .join("articles", col("articles.author_id").eq(col("authors.id")))
            .distinct()
            .order_by(Author::id)
            .paginate(10)
            .await?;
        assert_eq!((authors.total(), authors.items().len()), (2, 2));

        Ok(())
    })
    .await
}

#[tokio::test]
async fn borrowed_cursor_inputs_fetch_the_same_page() -> laravel::Result<()> {
    let mut connection = ConnectionConfig::new("sqlite::memory:");
    connection.max_connections = 1;
    cursor_app(connection)
        .scope(async || {
            seed_articles().await?;
            let first = headlines().cursor_paginate::<Headline>(2).await?;
            let cursor = first.next_cursor().unwrap();

            let borrowed = headlines().cursor_paginate::<Headline>(2).cursor(&cursor).await?;
            let optional = headlines()
                .cursor_paginate::<Headline>(2)
                .cursor(Some(cursor.as_str()))
                .await?;
            let reset = headlines()
                .cursor_paginate::<Headline>(2)
                .cursor(None::<String>)
                .await?;

            assert_eq!(titles_of(&borrowed, title), ["C", "B"]);
            assert_eq!(titles_of(&optional, title), ["C", "B"]);
            assert_eq!(titles_of(&reset, title), ["E", "D"]);
            assert!(!cursor.is_empty());
            Ok(())
        })
        .await
}

#[tokio::test]
async fn cursor_pages_follow_the_ordering_both_ways_on_sqlite() -> laravel::Result<()> {
    let mut connection = ConnectionConfig::new("sqlite::memory:");
    connection.max_connections = 1;
    cursor_contract(cursor_app(connection)).await
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn cursor_pages_follow_the_ordering_both_ways_on_postgres() -> laravel::Result<()> {
    cursor_contract(cursor_app(ConnectionConfig::new(std::env::var(
        "LARAVEL_TEST_POSTGRES_URL",
    )?)))
    .await
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable MySQL or MariaDB database"]
async fn cursor_pages_follow_the_ordering_both_ways_on_mysql() -> laravel::Result<()> {
    cursor_contract(cursor_app(ConnectionConfig::new(
        crate::support::mysql_or_mariadb_url().await?,
    )))
    .await
}

#[tokio::test]
async fn a_cursor_page_reads_its_cursor_from_the_request_and_ignores_rows_added_before_it() {
    let app = app();
    app.scope(seed_articles).await.unwrap();

    let first = app.get("/articles?tag=rust").await.assert_ok().json();
    app.scope(async || {
        let row =
            values! { author_id: 1, title: "F", published_at: "2026-02-01T09:00:00Z".parse::<Timestamp>().unwrap() };
        db::table("articles").insert(row).await
    })
    .await
    .unwrap();
    let next = first["next_page_url"]
        .as_str()
        .unwrap()
        .strip_prefix("http://localhost")
        .unwrap();
    let second = app.get(next).await.assert_ok().json();

    assert_eq!(titles(&first), ["E", "D"]);
    assert_eq!(titles(&second), ["C", "B"]);
    assert_eq!(first["prev_cursor"], Value::Null);
    assert_eq!(first["prev_page_url"], Value::Null);
    assert_eq!(first["path"], "http://localhost/articles");
    assert_eq!(first["per_page"], 2);
    assert!(next.starts_with(&format!(
        "/articles?tag=rust&cursor={}",
        first["next_cursor"].as_str().unwrap()
    )));
    assert!(second["prev_page_url"].as_str().unwrap().contains("tag=rust&cursor="));

    // A cursor without every ordered column, or with a NULL in one, can't place a row...
    for cursor in [
        "",
        "nonsense",
        "eyJpZCI6MX0",
        "eyJwdWJsaXNoZWRfYXQiOm51bGwsImlkIjozLCJfcG9pbnRzVG9OZXh0SXRlbXMiOnRydWV9",
    ] {
        let page = app.get(format!("/articles?cursor={cursor}")).await.assert_ok().json();
        assert_eq!(titles(&page), ["F", "E"], "cursor={cursor}");
    }
}

#[tokio::test]
async fn cursor_pagination_needs_ordered_columns_it_can_read_back() {
    let mut connection = ConnectionConfig::new("sqlite::memory:");
    connection.max_connections = 1;
    let app = cursor_app(connection);

    let errors = app
        .scope(async || {
            seed_articles().await?;
            let unordered = db::table("articles").cursor_paginate::<Headline>(2).await.unwrap_err();
            let expression = db::table("articles")
                .order_by(db::random())
                .cursor_paginate::<Headline>(2)
                .await
                .unwrap_err();
            let unselected = db::table("articles")
                .select(["title"])
                .order_by("id")
                .cursor_paginate::<String>(2)
                .await
                .unwrap_err();
            let aliased = db::table("articles")
                .select(["id", "title as headline"])
                .order_by("title")
                .order_by("id")
                .cursor_paginate::<(i64, String)>(2)
                .await
                .unwrap_err();
            let same_name = db::table("articles")
                .join("authors", col("authors.id").eq(col("articles.author_id")))
                .order_by(col("authors.id"))
                .order_by(col("articles.id"))
                .cursor_paginate::<(i64, i64)>(2)
                .await
                .unwrap_err();
            let other_table = db::table("articles")
                .join("authors", col("authors.id").eq(col("articles.author_id")))
                .select(["authors.id", "articles.title"])
                .order_by(col("articles.id"))
                .cursor_paginate::<(i64, String)>(2)
                .await
                .unwrap_err();

            Ok::<_, laravel::Error>(
                [unordered, expression, unselected, aliased, same_name, other_table].map(|error| error.to_string()),
            )
        })
        .await
        .unwrap();

    assert_eq!(
        errors,
        [
            "`cursor_paginate` needs an `order_by`, so each row has one place in the order",
            "`cursor_paginate` orders by columns only, such as `\"created_at\"`",
            "`cursor_paginate` reads `id` from each row, so select it",
            "`cursor_paginate` reads `title` from each row, but the query selects it as `headline`, so order by `headline`",
            "`cursor_paginate` orders by `authors.id` and `articles.id`, which each row holds as `id`; select one with an alias, such as `\"articles.id as articles_id\"`, and order by the alias",
            "`cursor_paginate` orders by `articles.id`, but each row's `id` is `authors.id`; select `articles.id` with an alias and order by the alias",
        ]
    );
}

#[tokio::test]
async fn cursor_pagination_fails_on_a_null_in_an_ordered_column_instead_of_skipping_rows() {
    let mut connection = ConnectionConfig::new("sqlite::memory:");
    connection.max_connections = 1;
    let app = cursor_app(connection);

    let error = app
        .scope(async || {
            let connection = db::default_connection()?;
            connection
                .schema()
                .create("scores", |table| {
                    table.id();
                    table.big_integer("score").nullable();
                })
                .await?;
            db::table("scores")
                .insert([values! { score: Some(3) }, values! { score: None::<i64> }])
                .await?;

            db::table("scores")
                .order_by("score")
                .order_by("id")
                .cursor_paginate::<(i64, Option<i64>)>(5)
                .await
                .map(|_| ())
        })
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "`cursor_paginate` can't order by `score`, which is NULL in a row; order by columns that can't be NULL"
    );
}

#[tokio::test]
async fn a_model_cursor_ordered_by_an_option_column_fails_before_any_query() {
    let mut connection = ConnectionConfig::new("sqlite::memory:");
    connection.max_connections = 1;
    let app = cursor_app(connection);

    // The `notes` table doesn't exist, so a query would fail with another error...
    let error = app
        .scope(async || {
            Note::query()
                .order_by(Note::pinned_at.desc())
                .order_by(Note::id.desc())
                .cursor_paginate(15)
                .await
                .map(|_| ())
        })
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "`cursor_paginate` can't order by `pinned_at`, an `Option` column, because a cursor can't place a NULL; order by columns that can't be NULL"
    );
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn cursor_paginate_orders_by_native_postgres_enum_across_pages() -> laravel::Result<()> {
    use laravel::db::{self, col, values};

    #[derive(db::FromRow)]
    struct TaskRow {
        priority: String,
    }

    let url = std::env::var("LARAVEL_TEST_POSTGRES_URL")?;
    let app = cursor_app(ConnectionConfig::new(url));

    app.scope(async || {
        let connection = db::default_connection()?;
        connection
            .query(
                "DROP TABLE IF EXISTS laravel_enum_tasks;
                 DROP TYPE IF EXISTS laravel_task_priority;
                 CREATE TYPE laravel_task_priority AS ENUM ('low', 'medium', 'high');
                 CREATE TABLE laravel_enum_tasks (id BIGSERIAL PRIMARY KEY, priority laravel_task_priority NOT NULL)",
            )
            .unprepared()
            .await?;

        for priority in ["low", "low", "medium", "high"] {
            connection
                .table("laravel_enum_tasks")
                .insert(values! { priority: priority })
                .await?;
        }

        let first = connection
            .table("laravel_enum_tasks")
            .order_by(col("priority").asc())
            .order_by(col("id").asc())
            .cursor_paginate::<TaskRow>(2)
            .await?;
        assert_eq!(
            first.items().iter().map(|r| r.priority.as_str()).collect::<Vec<_>>(),
            ["low", "low"]
        );

        let second = connection
            .table("laravel_enum_tasks")
            .order_by(col("priority").asc())
            .order_by(col("id").asc())
            .cursor_paginate::<TaskRow>(2)
            .cursor(first.next_cursor())
            .await?;
        assert_eq!(
            second.items().iter().map(|r| r.priority.as_str()).collect::<Vec<_>>(),
            ["medium", "high"]
        );
        assert!(second.next_cursor().is_none());

        connection
            .query("DROP TABLE laravel_enum_tasks; DROP TYPE laravel_task_priority")
            .unprepared()
            .await?;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn cursor_paginate_uses_row_comparison_for_same_direction_and_bounds_mixed_directions() -> laravel::Result<()> {
    #[derive(db::FromRow)]
    struct Item {
        id: i64,
        bucket: i64,
        rank: i64,
    }

    let mut connection = ConnectionConfig::new("sqlite::memory:");
    connection.max_connections = 1;
    let app = cursor_app(connection);

    app.scope(async || {
        let connection = db::default_connection()?;
        connection
            .query(
                "CREATE TABLE cursor_items (
                    id INTEGER PRIMARY KEY,
                    active INTEGER NOT NULL,
                    bucket INTEGER NOT NULL,
                    rank INTEGER NOT NULL
                )",
            )
            .unprepared()
            .await?;

        for id in 1_i64..=12 {
            connection
                .table("cursor_items")
                .insert(values! {
                    id: id,
                    active: i64::from(id % 3 != 0),
                    bucket: (id - 1) / 4,
                    rank: (id - 1) % 2,
                })
                .await?;
        }

        let same = || {
            connection
                .table("cursor_items")
                .filter(col("active").eq(1))
                .order_by(col("bucket").desc())
                .order_by(col("rank").desc())
                .order_by(col("id").desc())
        };
        let first = same().cursor_paginate::<Item>(3).await?;
        let first_ids: Vec<_> = first
            .items()
            .iter()
            .map(|item| (item.id, item.bucket, item.rank))
            .collect();
        assert_eq!(first_ids, [(10, 2, 1), (11, 2, 0), (8, 1, 1)]);

        let second = same().cursor_paginate::<Item>(3).cursor(first.next_cursor()).await?;
        let second_ids: Vec<_> = second.items().iter().map(|item| item.id).collect();
        assert_eq!(second_ids, [7, 5, 4]);

        let back = same()
            .cursor_paginate::<Item>(3)
            .cursor(second.previous_cursor())
            .await?;
        assert_eq!(back.items().iter().map(|item| item.id).collect::<Vec<_>>(), [10, 11, 8]);

        let mixed = || {
            connection
                .table("cursor_items")
                .filter(col("active").eq(1))
                .order_by(col("bucket").desc())
                .order_by(col("rank").asc())
                .order_by(col("id").asc())
        };
        let mixed_first = mixed().cursor_paginate::<Item>(3).await?;
        assert_eq!(
            mixed_first.items().iter().map(|item| item.id).collect::<Vec<_>>(),
            [11, 10, 5]
        );
        let mixed_second = mixed()
            .cursor_paginate::<Item>(3)
            .cursor(mixed_first.next_cursor())
            .await?;
        assert_eq!(
            mixed_second.items().iter().map(|item| item.id).collect::<Vec<_>>(),
            [7, 8, 1]
        );
        let mixed_back = mixed()
            .cursor_paginate::<Item>(3)
            .cursor(mixed_second.previous_cursor())
            .await?;
        assert_eq!(
            mixed_back.items().iter().map(|item| item.id).collect::<Vec<_>>(),
            [11, 10, 5]
        );

        Ok(())
    })
    .await
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn cursor_paginate_reads_only_the_page_deep_in_the_order_on_postgres() -> laravel::Result<()> {
    #[derive(db::FromRow)]
    struct OrderRow {
        id: i64,
    }

    let url = std::env::var("LARAVEL_TEST_POSTGRES_URL")?;
    let app = cursor_app(ConnectionConfig::new(url));

    app.scope(async || {
        let connection = db::default_connection()?;
        connection
            .query(
                "DROP TABLE IF EXISTS laravel_cursor_orders;
                 CREATE TABLE laravel_cursor_orders (
                     id BIGSERIAL PRIMARY KEY,
                     placed_at TIMESTAMP NOT NULL,
                     note TEXT NOT NULL
                 );
                 CREATE INDEX laravel_cursor_orders_placed_at_id_idx ON laravel_cursor_orders (placed_at, id);
                 INSERT INTO laravel_cursor_orders (placed_at, note)
                 SELECT TIMESTAMP '2025-01-01 00:00:00' + (n / 1000) * INTERVAL '1 minute', 'note'
                 FROM generate_series(1, 10000) AS n;
                 ANALYZE laravel_cursor_orders;

                 DROP TABLE IF EXISTS laravel_cursor_mixed_orders;
                 CREATE TABLE laravel_cursor_mixed_orders (
                     id BIGSERIAL PRIMARY KEY,
                     placed_at TIMESTAMP NOT NULL,
                     note TEXT NOT NULL
                 );
                 CREATE INDEX laravel_cursor_mixed_orders_idx ON laravel_cursor_mixed_orders (placed_at DESC, id ASC);
                 INSERT INTO laravel_cursor_mixed_orders (placed_at, note)
                 SELECT TIMESTAMP '2025-01-01 00:00:00' + n * INTERVAL '1 minute', 'note'
                 FROM generate_series(1, 10000) AS n;
                 ANALYZE laravel_cursor_mixed_orders;",
            )
            .unprepared()
            .await?;

        // Build a real cursor standing at row 5,000, inside a 1,000-row batch that shares one timestamp.
        let seed = connection
            .table("laravel_cursor_orders")
            .filter(col("id").le(5000))
            .order_by(col("placed_at").desc())
            .order_by(col("id").desc())
            .cursor_paginate::<OrderRow>(1)
            .await?;
        let cursor = seed.next_cursor().expect("row 5000 has rows after it");

        let stats = async |table: &str| -> laravel::Result<i64> {
            Ok(connection
                .query(
                    "SELECT COALESCE(seq_tup_read + idx_tup_fetch, 0) FROM pg_stat_xact_user_tables WHERE relname = $1",
                )
                .bind(table)
                .select_one_as::<i64>()
                .await?
                .unwrap_or(0))
        };

        let previous_cursor = connection
            .transaction(async |_| {
                let before = stats("laravel_cursor_orders").await?;
                let page = connection
                    .table("laravel_cursor_orders")
                    .order_by(col("placed_at").desc())
                    .order_by(col("id").desc())
                    .cursor_paginate::<OrderRow>(10)
                    .cursor(&cursor)
                    .await?;
                let ids: Vec<_> = page.items().iter().map(|row| row.id).collect();
                assert_eq!(ids, (4990..=4999).rev().collect::<Vec<_>>());

                let read = stats("laravel_cursor_orders").await? - before;
                assert!(
                    read <= 12,
                    "reading a page of 10 read {read} rows, want at most 12 rather than scanning tied or earlier rows"
                );

                Ok(page.previous_cursor().expect("forward page has a previous cursor"))
            })
            .await?;

        connection
            .transaction(async |_| {
                let before = stats("laravel_cursor_orders").await?;
                let page = connection
                    .table("laravel_cursor_orders")
                    .order_by(col("placed_at").desc())
                    .order_by(col("id").desc())
                    .cursor_paginate::<OrderRow>(10)
                    .cursor(&previous_cursor)
                    .await?;
                let ids: Vec<_> = page.items().iter().map(|row| row.id).collect();
                assert_eq!(ids, (5000..=5009).rev().collect::<Vec<_>>());

                let read = stats("laravel_cursor_orders").await? - before;
                assert!(
                    read <= 12,
                    "reading a backward page of 10 read {read} rows, want at most 12"
                );

                Ok(())
            })
            .await?;

        // Mixed sort directions bound the first column so PostgreSQL still starts the scan at the cursor.
        let mixed_seed = connection
            .table("laravel_cursor_mixed_orders")
            .filter(col("id").le(5000))
            .order_by(col("placed_at").desc())
            .order_by(col("id").asc())
            .cursor_paginate::<OrderRow>(1)
            .await?;
        let mixed_cursor = mixed_seed.next_cursor().expect("row 5000 has rows after it");

        connection
            .transaction(async |_| {
                let before = stats("laravel_cursor_mixed_orders").await?;
                let page = connection
                    .table("laravel_cursor_mixed_orders")
                    .order_by(col("placed_at").desc())
                    .order_by(col("id").asc())
                    .cursor_paginate::<OrderRow>(10)
                    .cursor(&mixed_cursor)
                    .await?;
                let ids: Vec<_> = page.items().iter().map(|row| row.id).collect();
                assert_eq!(ids, (4990..=4999).rev().collect::<Vec<_>>());

                let read = stats("laravel_cursor_mixed_orders").await? - before;
                assert!(
                    read <= 12,
                    "reading a mixed-direction page of 10 read {read} rows, want at most 12"
                );

                Ok(())
            })
            .await?;

        connection
            .query("DROP TABLE laravel_cursor_orders; DROP TABLE laravel_cursor_mixed_orders;")
            .unprepared()
            .await?;
        Ok(())
    })
    .await
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable database"]
async fn cursor_paginate_keeps_parenthesized_or_range_scan_on_mysql() -> laravel::Result<()> {
    #[derive(db::FromRow)]
    struct OrderRow {
        id: i64,
    }

    let url = std::env::var("LARAVEL_TEST_MYSQL_URL")?;
    let app = cursor_app(ConnectionConfig::new(url));

    app.scope(async || {
        let connection = db::default_connection()?;
        connection
            .query(
                "DROP TABLE IF EXISTS laravel_mysql_cursor_orders;
                 CREATE TABLE laravel_mysql_cursor_orders (
                     id BIGINT PRIMARY KEY,
                     active BOOLEAN NOT NULL,
                     placed_at DATETIME NOT NULL,
                     INDEX laravel_mysql_cursor_orders_idx (placed_at, id)
                 ) ENGINE=InnoDB;",
            )
            .unprepared()
            .await?;

        for id in 1_i64..=12 {
            let minute = (id - 1) / 4;
            let placed_at: laravel::time::civil::DateTime = format!("2025-01-01T00:0{minute}:00").parse().unwrap();
            connection
                .table("laravel_mysql_cursor_orders")
                .insert(values! {
                    id: id,
                    active: id % 2 == 0,
                    placed_at: placed_at,
                })
                .await?;
        }

        let query = || {
            connection
                .table("laravel_mysql_cursor_orders")
                .filter(col("active").eq(true))
                .order_by(col("placed_at").desc())
                .order_by(col("id").desc())
        };

        let first = query().cursor_paginate::<OrderRow>(2).await?;
        assert_eq!(first.items().iter().map(|row| row.id).collect::<Vec<_>>(), [12, 10]);

        let second = query()
            .cursor_paginate::<OrderRow>(2)
            .cursor(first.next_cursor())
            .await?;
        assert_eq!(second.items().iter().map(|row| row.id).collect::<Vec<_>>(), [8, 6]);

        let back = query()
            .cursor_paginate::<OrderRow>(2)
            .cursor(second.previous_cursor())
            .await?;
        assert_eq!(back.items().iter().map(|row| row.id).collect::<Vec<_>>(), [12, 10]);

        let mixed = || {
            connection
                .table("laravel_mysql_cursor_orders")
                .filter(col("active").eq(true))
                .order_by(col("placed_at").desc())
                .order_by(col("id").asc())
        };
        let mixed_first = mixed().cursor_paginate::<OrderRow>(2).await?;
        assert_eq!(
            mixed_first.items().iter().map(|row| row.id).collect::<Vec<_>>(),
            [10, 12]
        );

        let mixed_second = mixed()
            .cursor_paginate::<OrderRow>(2)
            .cursor(mixed_first.next_cursor())
            .await?;
        assert_eq!(
            mixed_second.items().iter().map(|row| row.id).collect::<Vec<_>>(),
            [6, 8]
        );

        connection
            .query("DROP TABLE laravel_mysql_cursor_orders")
            .unprepared()
            .await?;
        Ok(())
    })
    .await
}
