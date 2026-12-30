//! The remote search engines, through the HTTP fake: each test asserts the exact requests an
//! engine sends and how Laravel reads the responses. The `live` module runs the same searches
//! against real servers.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use laravel::config::Env;
use laravel::config::database::ConnectionConfig;
use laravel::config::search::{
    EngineConfig, MeilisearchEmbedder, MeilisearchEngine, Search as SearchConfig, TurbopufferEngine, TypesenseEngine,
};
use laravel::db::{self, col};
use laravel::http::client::{self, Request};
use laravel::http::{Json, Request as HttpRequest};
use laravel::model::{BelongsTo, create, model, update};
use laravel::numeric::Decimal;
use laravel::search::{self, Searchable};
use laravel::str::Uuid;
use laravel::testing::prelude::*;
use serde_json::{Value, json};

use crate::search::{Author, SearchTerms};
use crate::search_semantic::Memo;

#[model(searchable)]
pub struct Article {
    pub id: i64,
    #[search(weight = 3)]
    pub title: String,
    #[search]
    pub body: String,
    #[search(filterable)]
    pub published: bool,
    #[search(filterable, sortable)]
    pub rank: i64,
}

impl Searchable for Article {}

#[model(searchable(document = NoteDocument))]
pub struct Note {
    pub id: i64,
    pub author_id: i64,
    pub title: String,
    #[belongs_to]
    pub author: BelongsTo<Author>,
}

#[derive(search::Document)]
pub struct NoteDocument {
    #[search(weight = 2)]
    title: String,
    #[search(filterable)]
    author: String,
}

impl From<&Note> for NoteDocument {
    fn from(note: &Note) -> Self {
        Self {
            title: note.title.clone(),
            author: note.author.name.clone(),
        }
    }
}

impl Searchable for Note {
    fn indexed(query: db::Builder<Self>) -> db::Builder<Self> {
        query.with(Note::author)
    }
}

/// A model with a UUID key, which an index keeps and a filter compares as a `Uuid`.
#[model(searchable)]
pub struct Ticket {
    pub id: Uuid,
    #[search]
    pub title: String,
}

impl Searchable for Ticket {}

/// A model with a `Decimal` price, as the database guide recommends for money.
#[model(searchable)]
pub struct Product {
    pub id: i64,
    #[search]
    pub name: String,
    #[search(filterable, sortable)]
    pub price: Decimal,
}

impl Searchable for Product {}

/// A filter on a UUID key takes a `Uuid`, which every engine compares with the key its index keeps.
async fn tickets_filter_on_their_keys() -> laravel::Result<()> {
    let login = Ticket::query()
        .filter(Ticket::title.eq("Broken login"))
        .first()
        .await?
        .expect("the login ticket");
    let found = async |condition: db::Condition| Ticket::search("broken").filter(condition).keys().await;
    assert_eq!(found(Ticket::id.eq(login.id)).await?, [login.id]);
    assert_eq!(found(Ticket::id.is_in([login.id])).await?, [login.id]);
    assert!(found(Ticket::id.ne(login.id)).await?.is_empty());

    Ok(())
}

/// A model with both a search document and embeddings: the document holds the author's name,
/// and the table's `embedding` column holds the embedding of the document's text.
#[model(searchable(document = DishDocument, embedding(dimensions = 4)))]
pub struct Dish {
    pub id: i64,
    pub author_id: i64,
    pub title: String,
    #[belongs_to]
    pub author: BelongsTo<Author>,
}

#[derive(search::Document)]
pub struct DishDocument {
    #[search]
    title: String,
    #[search(text, filterable)]
    author: String,
}

impl From<&Dish> for DishDocument {
    fn from(dish: &Dish) -> Self {
        Self {
            title: dish.title.clone(),
            author: dish.author.name.clone(),
        }
    }
}

impl Searchable for Dish {
    fn indexed(query: db::Builder<Self>) -> db::Builder<Self> {
        query.with(Dish::author)
    }
}

async fn app(directory: &crate::support::TempDir, engine: EngineConfig) -> Application {
    app_with(
        directory,
        SearchConfig {
            engine,
            ..SearchConfig::default()
        },
    )
    .await
}

async fn app_with(directory: &crate::support::TempDir, search: SearchConfig) -> Application {
    let url = format!("sqlite://{}?mode=rwc", directory.join("search.sqlite").display());
    app_on(ConnectionConfig::new(url), search).await
}

/// The query string of `/api/articles/one`: its terms, and whether to sort by key or find only
/// published articles.
#[laravel::query]
struct ArticleSearch {
    #[default]
    q: String,
    order: Option<String>,
    published: Option<String>,
}

async fn create_articles() -> laravel::Result<()> {
    db::default_connection()?
        .schema()
        .create("articles", |table| {
            table.id();
            table.string("title");
            table.text("body");
            table.boolean("published");
            table.big_integer("rank");
        })
        .await
}

async fn app_on(connection: ConnectionConfig, search: SearchConfig) -> Application {
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(move |config, _| {
            config.database.default = "primary".into();
            config.database.add_connection("primary", connection);
            config.set(search);
        })
        .with_services(|app| {
            app.search().embed_with(|texts: Vec<String>| async move {
                Ok(texts
                    .iter()
                    .map(|text| crate::search_semantic::keywords(text))
                    .collect())
            });
        })
        .with_routing(|routing, _| {
            routing.api(|route| {
                route.get("/articles", |request: HttpRequest| async move {
                    let SearchTerms { q: terms } = request.query().await?;
                    Ok::<_, laravel::Error>(Json(Article::search(terms).paginate(1000).await?))
                });
                route.get("/articles/one", |request: HttpRequest| async move {
                    let ArticleSearch { q, order, published } = request.query().await?;
                    let search = Article::search(q)
                        .when(order.is_some(), |search| search.order_by(Article::id.asc()))
                        .when(published.is_some(), |search| search.filter(Article::published.eq(true)));
                    Ok::<_, laravel::Error>(Json(search.paginate(1).await?))
                });
                route.get("/memos", |request: HttpRequest| async move {
                    let SearchTerms { q: terms } = request.query().await?;
                    Ok::<_, laravel::Error>(Json(Memo::search(terms).semantic().paginate(1).await?))
                });
            });
        })
        .create();
    app.scope(async || {
        crate::search_semantic::create_tables().await?;
        let connection = db::default_connection()?;
        connection
            .schema()
            .create("authors", |table| {
                table.id();
                table.string("name");
            })
            .await?;
        create_articles().await?;
        connection
            .schema()
            .create("tickets", |table| {
                table.uuid("id").primary();
                table.string("title");
            })
            .await?;
        connection
            .schema()
            .create("notes", |table| {
                table.id();
                table.big_integer("author_id");
                table.string("title");
            })
            .await?;
        let vectors = matches!(connection.driver(), db::Driver::Postgres | db::Driver::MariaDb);
        connection
            .schema()
            .create("dishes", |table| {
                table.id();
                table.big_integer("author_id");
                table.string("title");
                if vectors {
                    table.vector("embedding", 4).nullable();
                } else {
                    table.text("embedding").nullable();
                }
            })
            .await?;
        search::without_syncing(async || {
            create!(Author { name: "Taylor" }).await?;
            for (title, body, published, rank) in [
                ("Rust for web developers", "Ownership", true, 30),
                ("Go concurrency", "Channels and rust futures", true, 10),
                ("Rust drafts", "Unfinished", false, 5),
            ] {
                create!(Article {
                    title,
                    body,
                    published,
                    rank
                })
                .await?;
            }
            create!(Ticket { title: "Broken login" }).await?;
            create!(Ticket { title: "Slow search" }).await?;
            Ok(())
        })
        .await
    })
    .await
    .unwrap();

    app
}

fn meilisearch() -> EngineConfig {
    EngineConfig::Meilisearch(MeilisearchEngine {
        host: "http://meili.test".into(),
        key: Some("secret".into()),
        embedder: None,
    })
}

fn typesense() -> EngineConfig {
    EngineConfig::Typesense(typesense_settings())
}

fn typesense_settings() -> TypesenseEngine {
    TypesenseEngine {
        host: "typesense.test".into(),
        port: 8108,
        protocol: "http".into(),
        api_key: Some("xyz".into()),
        embedding_model: None,
        embedding_api_key: None,
    }
}

fn turbopuffer() -> EngineConfig {
    EngineConfig::Turbopuffer(turbopuffer_settings())
}

fn turbopuffer_settings() -> TurbopufferEngine {
    TurbopufferEngine {
        api_key: Some("tpuf".into()),
        region: "gcp-us-central1".into(),
        base_url: None,
        embedding_model: None,
    }
}

fn query(request: &Request) -> BTreeMap<String, String> {
    let url = url::Url::parse(request.url()).unwrap();
    url.query_pairs().into_owned().collect()
}

fn path(request: &Request) -> String {
    let url = url::Url::parse(request.url()).unwrap();
    format!("{} {}", request.method(), url.path())
}

fn titles(articles: &[Article]) -> Vec<&str> {
    articles.iter().map(|article| article.title.as_str()).collect()
}

#[tokio::test]
async fn meilisearch_writes_searches_and_derives_settings_from_the_marks() {
    let directory = crate::support::TempDir::new("search-meilisearch");
    let app = app(&directory, meilisearch()).await;
    app.scope(async || {
        let http = client::fake()
            .with(
                "meili.test/indexes/articles/search",
                json!({ "hits": [{ "id": 2 }, { "id": 99 }, { "id": 1 }], "totalHits": 3 }),
            )
            .with(
                "meili.test/indexes/articles",
                client::sequence().push(404).push(json!({ "uid": "articles" })),
            )
            // A new index's settings, the answer to the update, then the settings after it, in...
            // Meilisearch's own order...
            .with(
                "meili.test/indexes/articles/settings",
                client::sequence()
                    .push(json!({
                        "searchableAttributes": ["*"],
                        "filterableAttributes": [],
                        "sortableAttributes": [],
                        "rankingRules": ["words", "typo", "proximity", "attributeRank", "sort", "wordPosition", "exactness"],
                        "pagination": { "maxTotalHits": 1000 },
                    }))
                    .push(json!({ "taskUid": 2 }))
                    .push(json!({
                        "displayedAttributes": ["*"],
                        "searchableAttributes": ["title", "body"],
                        "filterableAttributes": ["rank", "id", "published"],
                        "sortableAttributes": ["rank", "id"],
                        "rankingRules": ["sort", "words", "typo", "proximity", "attributeRank", "wordPosition", "exactness"],
                    }))
                    .push(json!({ "taskUid": 3 })),
            )
            .with("meili.test/tasks/1", json!({ "uid": 1, "status": "succeeded" }))
            .with("meili.test/tasks/2", json!({ "uid": 2, "status": "succeeded" }))
            .with("meili.test/tasks/3", json!({ "uid": 3, "status": "succeeded" }))
            .with("*", json!({ "taskUid": 1 }))
            .prevent_stray_requests();

        let article = create!(Article {
            title: "Typesense notes",
            body: "Collections",
            published: true,
            rank: 7
        })
        .await?;
        let found = Article::search("rust")
            .filter(Article::published.eq(true))
            .filter(Article::rank.is_not_in([1, 2]))
            .order_by(Article::rank.desc())
            .options(json!({ "matchingStrategy": "all" }))
            .get()
            .await?;
        // The engine's order holds, and 99, whose row is gone, is dropped...
        assert_eq!(titles(&found), ["Go concurrency", "Rust for web developers"]);
        let page = Article::search("rust").paginate(2).await?;
        assert_eq!(page.total(), 3);
        article.delete().await?;
        app.command("search:index Article")
            .await
            .assert_successful()
            .assert_error_output_contains("Index `articles` synced.");
        app.command("search:index Article")
            .await
            .assert_successful()
            .assert_error_output_contains("Index `articles` synced.");

        let sent = http.sent();
        let summary: Vec<String> = sent.iter().map(path).collect();
        assert_eq!(
            summary,
            [
                "POST /indexes/articles/documents",
                "POST /indexes/articles/search",
                "POST /indexes/articles/search",
                "POST /indexes/articles/documents/delete-batch",
                "GET /indexes/articles",
                "POST /indexes",
                "GET /tasks/1",
                "GET /indexes/articles/settings",
                "PATCH /indexes/articles/settings",
                "GET /tasks/2",
                "GET /indexes/articles",
                "GET /indexes/articles/settings",
                "PATCH /indexes/articles/settings",
                "GET /tasks/3",
            ]
        );
        assert!(
            sent.iter()
                .all(|request| request.has_header("authorization", "Bearer secret"))
        );
        assert_eq!(query(&sent[0]), BTreeMap::from([("primaryKey".into(), "id".into())]));
        assert_eq!(
            sent[0].json::<Value>()?,
            json!([{ "id": 4, "title": "Typesense notes", "body": "Collections", "published": true, "rank": 7 }])
        );
        assert_eq!(
            sent[1].json::<Value>()?,
            json!({
                "q": "rust",
                "filter": "published = true AND rank NOT IN [1, 2]",
                "sort": ["rank:desc", "id:desc"],
                "hitsPerPage": 1000,
                "page": 1,
                "attributesToRetrieve": ["id"],
                "matchingStrategy": "all",
            })
        );
        assert_eq!(
            sent[2].json::<Value>()?,
            json!({ "q": "rust", "hitsPerPage": 2, "page": 1, "attributesToRetrieve": ["id"] })
        );
        assert_eq!(sent[3].json::<Value>()?, json!([4]));
        assert_eq!(
            sent[5].json::<Value>()?,
            json!({ "uid": "articles", "primaryKey": "id" })
        );
        assert_eq!(
            sent[8].json::<Value>()?,
            json!({
                "searchableAttributes": ["title", "body"],
                "filterableAttributes": ["id", "published", "rank"],
                "sortableAttributes": ["id", "rank"],
                "rankingRules": ["sort", "words", "typo", "proximity", "attributeRank", "wordPosition", "exactness"],
            })
        );
        assert_eq!(sent[8].json::<Value>()?, sent[12].json::<Value>()?, "each run sends every setting");
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap();
}

/// `search:index` sets up the configured OpenAI embedder as `laravel`, with the text fields in
/// field order as its template. Meilisearch masks the API key in its settings, so the key isn't
/// compared, and a second run with the same source, model, and template sends no embedder,
/// because a changed embedder embeds every document again.
#[tokio::test]
async fn meilisearch_sets_up_its_own_embedder_once() {
    let directory = crate::support::TempDir::new("search-meilisearch-embedder");
    let engine = EngineConfig::Meilisearch(MeilisearchEngine {
        host: "http://meili.test".into(),
        key: Some("secret".into()),
        embedder: Some(MeilisearchEmbedder::OpenAi {
            model: "text-embedding-3-small".into(),
            api_key: "sk-live-1234".into(),
        }),
    });
    let app = app(&directory, engine).await;
    app.scope(async || {
        let embedder = json!({
            "source": "openAi",
            "model": "text-embedding-3-small",
            "apiKey": "sk-live-1234",
            "documentTemplate": "{{doc.title}}\n\n{{doc.body}}",
        });
        let http = client::fake()
            .with("meili.test/indexes/articles/search", json!({ "hits": [], "totalHits": 0 }))
            .with("meili.test/indexes/articles", json!({ "uid": "articles" }))
            .with(
                "meili.test/indexes/articles/settings",
                client::sequence()
                    .push(json!({
                        "searchableAttributes": ["*"],
                        "filterableAttributes": [],
                        "sortableAttributes": [],
                        "rankingRules": ["words", "typo", "proximity", "attributeRank", "sort", "wordPosition", "exactness"],
                        "pagination": { "maxTotalHits": 1000 },
                        "embedders": {},
                    }))
                    .push(json!({ "taskUid": 2 }))
                    // Meilisearch masks the key and adds the defaults Laravel leaves out...
                    .push(json!({
                        "searchableAttributes": ["title", "body"],
                        "filterableAttributes": ["id", "published", "rank"],
                        "sortableAttributes": ["id", "rank"],
                        "rankingRules": ["sort", "words", "typo", "proximity", "attributeRank", "wordPosition", "exactness"],
                        "embedders": { "laravel": {
                            "source": "openAi",
                            "model": "text-embedding-3-small",
                            "apiKey": "sk-l…",
                            "documentTemplate": "{{doc.title}}\n\n{{doc.body}}",
                            "documentTemplateMaxBytes": 400,
                            "dimensions": 1536,
                        } },
                    }))
                    .push(json!({ "taskUid": 2 })),
            )
            .with("meili.test/tasks/2", json!({ "uid": 2, "status": "succeeded" }))
            .prevent_stray_requests();

        app.command("search:index Article")
            .await
            .assert_successful()
            .assert_error_output_contains("Index `articles` synced.");
        app.command("search:index Article")
            .await
            .assert_successful()
            .assert_error_output_contains("Index `articles` synced.");
        Article::search("pasta").semantic().get().await?;

        let sent = http.sent();
        let summary: Vec<String> = sent.iter().map(path).collect();
        assert_eq!(
            summary,
            [
                "GET /indexes/articles",
                "GET /indexes/articles/settings",
                "PATCH /indexes/articles/settings",
                "GET /tasks/2",
                "GET /indexes/articles",
                "GET /indexes/articles/settings",
                "PATCH /indexes/articles/settings",
                "GET /tasks/2",
                "POST /indexes/articles/search",
            ]
        );
        assert_eq!(sent[2].json::<Value>()?["embedders"], json!({ "laravel": embedder }));
        let second = sent[6].json::<Value>()?;
        assert_eq!(second["embedders"], Value::Null, "the embedder is set up, so it isn't sent");
        assert_eq!(second["searchableAttributes"], json!(["title", "body"]));
        let search = sent[8].json::<Value>()?;
        assert_eq!(search["hybrid"], json!({ "embedder": "laravel", "semanticRatio": 1.0 }));
        assert_eq!(search["vector"], Value::Null, "Meilisearch embeds the terms");
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap();
}

/// The Meilisearch embedder's variables that don't make one embedder stop the application from
/// starting, with an error that names the fix.
#[test]
fn meilisearch_embedder_variables_must_make_one_embedder() {
    use laravel::foundation::StartupError;

    let error = |vars: &[(&str, &str)]| {
        let mut env = vec![("SEARCH_ENGINE", "meilisearch")];
        env.extend_from_slice(vars);
        match Application::configure().replace_env(Env::from_iter(env)).try_create() {
            Err(StartupError::Env(error)) => error.to_string(),
            Err(error) => panic!("expected an environment error, got {error}"),
            Ok(_) => panic!("expected {vars:?} to stop startup"),
        }
    };

    assert!(
        error(&[
            ("MEILISEARCH_EMBEDDER", "posts"),
            ("MEILISEARCH_EMBEDDING_SOURCE", "huggingFace")
        ])
        .contains(
            "`MEILISEARCH_EMBEDDER` and `MEILISEARCH_EMBEDDING_SOURCE` are both set, but Meilisearch embeds with one \
             embedder"
        )
    );
    assert!(error(&[("MEILISEARCH_EMBEDDING_SOURCE", "ollama")])
        .contains("`MEILISEARCH_EMBEDDING_SOURCE` is set to `ollama`, which is invalid: it isn't an embedding source: use `huggingFace` or `openAi`"));
    assert!(error(&[("MEILISEARCH_EMBEDDING_SOURCE", "huggingFace")]).contains(
        "`MEILISEARCH_EMBEDDING_SOURCE` is set to `huggingFace`, but `MEILISEARCH_EMBEDDING_MODEL` isn't set: name the \
         model to embed with, such as `BAAI/bge-small-en-v1.5`"
    ));
    assert!(
        error(&[
            ("MEILISEARCH_EMBEDDING_SOURCE", "openAi"),
            ("MEILISEARCH_EMBEDDING_MODEL", "text-embedding-3-small"),
        ])
        .contains(
            "`MEILISEARCH_EMBEDDING_API_KEY` isn't set: set it to the OpenAI API key that Meilisearch embeds with"
        )
    );
}

#[tokio::test]
async fn meilisearch_quotes_text_and_returns_the_raw_response() {
    let directory = crate::support::TempDir::new("search-meilisearch-raw");
    let app = app(&directory, meilisearch()).await;
    app.scope(async || {
        let response = json!({ "hits": [], "totalHits": 0, "processingTimeMs": 1 });
        let http = client::fake().with("*", response.clone()).prevent_stray_requests();

        let raw = Article::search("rust")
            .filter(Article::rank.ge(1))
            .filter(Article::id.is_in([3, 4]))
            .limit(5)
            .raw()
            .await?;
        assert_eq!(raw, response);
        assert_eq!(
            http.sent()[0].json::<Value>()?,
            json!({
                "q": "rust",
                "filter": "rank >= 1 AND id IN [3, 4]",
                "hitsPerPage": 5,
                "page": 1,
                "attributesToRetrieve": ["id"],
            })
        );

        let error = Article::search("rust")
            .filter(Article::title.eq("x"))
            .get()
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "a search of `Article` can't filter on `title`, which isn't marked `#[search(filterable)]`; add \
             `filterable` to the `#[search(..)]` of `Article`'s `title` field"
        );

        // Meilisearch keeps the key sortable, so ordering by it needs no mark...
        Article::search("rust").order_by(Article::id.desc()).raw().await?;
        assert_eq!(http.sent()[1].json::<Value>()?["sort"], json!(["id:desc"]));

        Article::search("rust")
            .filter(col("rank").is_null())
            .filter(col("published").is_not_null())
            .raw()
            .await?;
        assert_eq!(
            http.sent()[2].json::<Value>()?["filter"],
            json!("rank IS NULL AND published IS NOT NULL")
        );

        for condition in [col("rank").is_in([Some(1), None]), col("rank").lt(None::<i64>)] {
            let error = Article::search("rust").filter(condition).raw().await.unwrap_err();
            assert!(error.to_string().contains("null"), "{error}");
        }
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap();
}

/// An engine's failure names the application's line that ran the search, not the framework's.
#[tokio::test]
async fn a_failed_search_points_at_the_line_that_ran_it() {
    let directory = crate::support::TempDir::new("search-outage");
    let app = app(&directory, meilisearch()).await;
    app.scope(async || {
        let _http = client::fake().with("*", 503).prevent_stray_requests();
        let errors = [
            Article::search("rust").get().await.map(|_| ()).unwrap_err(),
            Article::search("rust").keys().await.map(|_| ()).unwrap_err(),
            Article::search("rust").first().await.map(|_| ()).unwrap_err(),
            Article::search("rust").raw().await.map(|_| ()).unwrap_err(),
            Article::search("rust").paginate(2).await.map(|_| ()).unwrap_err(),
            Article::search("rust")
                .simple_paginate(2)
                .await
                .map(|_| ())
                .unwrap_err(),
        ];
        for error in errors {
            assert!(error.to_string().contains("503"), "{error}");
            assert_eq!(
                error.location().map(|location| location.file()),
                Some(file!()),
                "{error}"
            );
        }
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_decimal_field_is_indexed_filtered_and_sorted_as_a_number() {
    let directory = crate::support::TempDir::new("search-decimal");
    let app = app(&directory, typesense()).await;
    app.scope(async || {
        db::default_connection()?
            .schema()
            .create("products", |table| {
                table.id();
                table.string("name");
                table.decimal("price", 8, 2);
            })
            .await?;
        let http = client::fake()
            .with(
                "typesense.test:8108/collections/products/documents/import*",
                client::sequence()
                    .push(404)
                    .push(client::response().body("{\"success\":true}\n")),
            )
            .with(
                "typesense.test:8108/collections/products/documents/search*",
                json!({ "hits": [{ "document": { "id": "1" } }], "found": 1 }),
            )
            .with("*", json!({}))
            .prevent_stray_requests();

        create!(Product {
            name: "Desk lamp",
            price: "19.99".parse::<Decimal>()?
        })
        .await?;
        let found = Product::search("lamp")
            .filter(Product::price.le(Decimal::from(25)))
            .order_by(Product::price.asc())
            .keys()
            .await?;
        assert_eq!(found, [1]);

        let sent = http.sent();
        let fields = &sent[1].json::<Value>()?["fields"];
        assert_eq!(
            fields[1],
            json!({ "name": "price", "type": "float", "facet": true, "optional": false, "sort": true })
        );
        let line: Value = serde_json::from_slice(sent[2].body().strip_suffix(b"\n").unwrap())?;
        assert_eq!(line, json!({ "id": "1", "name": "Desk lamp", "price": 19.99 }));
        let search = query(&sent[3]);
        assert_eq!(search["filter_by"], "price:<=25.0");
        assert_eq!(search["sort_by"], "price:asc");
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn typesense_creates_the_collection_on_the_first_write_and_reads_text_keys() {
    let directory = crate::support::TempDir::new("search-typesense");
    let app = app(&directory, typesense()).await;
    app.scope(async || {
        let http = client::fake()
            .with(
                "typesense.test:8108/collections/articles/documents/import*",
                client::sequence()
                    .push(404)
                    .push(client::response().body("{\"success\":true}\n")),
            )
            .with(
                "typesense.test:8108/collections/articles/documents/search*",
                json!({ "hits": [{ "document": { "id": "2" } }, { "document": { "id": "1" } }], "found": 2 }),
            )
            .with("*", json!({}))
            .prevent_stray_requests();

        create!(Article {
            title: "Typesense notes, part `2`",
            body: "Collections",
            published: true,
            rank: 7
        })
        .await?;
        let found = Article::search("rust")
            .filter(Article::published.eq(true))
            .filter(Article::rank.ge(10))
            .filter(Article::id.is_not_in([3]))
            .latest(Article::rank)
            .get()
            .await?;
        assert_eq!(titles(&found), ["Go concurrency", "Rust for web developers"]);

        let sent = http.sent();
        let summary: Vec<String> = sent.iter().map(path).collect();
        assert_eq!(
            summary,
            [
                "POST /collections/articles/documents/import",
                "POST /collections",
                "POST /collections/articles/documents/import",
                "GET /collections/articles/documents/search",
            ]
        );
        assert!(sent.iter().all(|request| request.has_header("x-typesense-api-key", "xyz")));
        assert_eq!(query(&sent[0]), BTreeMap::from([("action".into(), "upsert".into())]));
        let line: Value = serde_json::from_slice(sent[2].body().strip_suffix(b"\n").unwrap())?;
        assert_eq!(
            line,
            json!({ "id": "4", "title": "Typesense notes, part `2`", "body": "Collections", "published": true, "rank": 7 })
        );
        assert_eq!(
            sent[1].json::<Value>()?,
            json!({
                "name": "articles",
                "fields": [
                    { "name": "title", "type": "string", "facet": false, "optional": false, "sort": false },
                    { "name": "body", "type": "string", "facet": false, "optional": false, "sort": false },
                    { "name": "published", "type": "bool", "facet": true, "optional": false, "sort": false },
                    { "name": "rank", "type": "int64", "facet": true, "optional": false, "sort": true },
                ],
            })
        );
        assert_eq!(
            query(&sent[3]),
            BTreeMap::from([
                ("q".into(), "rust".into()),
                ("query_by".into(), "title,body".into()),
                ("query_by_weights".into(), "3,1".into()),
                ("filter_by".into(), "published:=true && rank:>=10 && id:!=[`3`]".into()),
                ("sort_by".into(), "rank:desc".into()),
                ("include_fields".into(), "id".into()),
                ("page".into(), "1".into()),
                ("per_page".into(), "250".into()),
            ])
        );

        let error = Note::search("release").filter(col("author").ge("m")).get().await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "Typesense can't compare the text of `author` with `lt`, `le`, `gt`, or `ge`; filter `author` with \
             `eq` or `is_in`, or search with another engine"
        );
        for condition in [col("author").is_not_null(), col("author").is_not_in([Some("Ada"), None])] {
            let error = Note::search("release").filter(condition).raw().await.unwrap_err();
            assert_eq!(
                error.to_string(),
                "Typesense can't filter `author` by null; filter by an indexed boolean field instead"
            );
        }
        let error = Article::search("rust").order_by(Article::id.desc()).get().await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "Typesense can't order a search of `Article` by its key, because it keeps the key as each document's \
             text `id`, which it can't sort by; mark another field `#[search(sortable)]`, such as a timestamp, and \
             order by it"
        );
        assert_eq!(http.sent().len(), 4, "the refused search sent nothing");

        // Blank terms match every document, which Typesense asks for with `*`...
        Article::search(" ").keys().await?;
        assert_eq!(query(&http.sent()[4])["q"], "*");
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap();

    // Flushing deletes the documents and keeps the collection and its fields...
    let http = app
        .scope(async || {
            client::fake()
                .with("*", json!({ "num_deleted": 4 }))
                .prevent_stray_requests()
        })
        .await;
    app.command("search:flush Article").await.assert_successful();
    let sent = http.sent();
    assert_eq!(
        sent.iter().map(path).collect::<Vec<_>>(),
        ["DELETE /collections/articles/documents"]
    );
    assert_eq!(query(&sent[0]), BTreeMap::from([("truncate".into(), "true".into())]));
}

/// A hosted model, such as OpenAI's, embeds with the API key that `search:index` gives
/// Typesense in the `embedding` field's model configuration. Typesense masks the key when it
/// describes the collection, and refuses the same key sent again, so a second run sends nothing.
#[tokio::test]
async fn typesense_embeds_with_a_hosted_model_and_its_api_key() {
    let directory = crate::support::TempDir::new("search-typesense-hosted-model");
    let settings = TypesenseEngine::from_env(&Env::from_iter([
        ("TYPESENSE_HOST", "typesense.test"),
        ("TYPESENSE_API_KEY", "xyz"),
        ("TYPESENSE_EMBEDDING_MODEL", "openai/text-embedding-3-small"),
        ("TYPESENSE_EMBEDDING_API_KEY", "sk-live-1234"),
    ]));
    assert!(!format!("{settings:?}").contains("sk-live-1234"), "{settings:?}");
    let app = app(&directory, EngineConfig::Typesense(settings)).await;
    let http = app
        .scope(async || {
            client::fake()
                .with(
                    "typesense.test:8108/collections/articles",
                    client::sequence().push(404).push(json!({ "fields": [
                        { "name": "title", "type": "string" },
                        { "name": "body", "type": "string" },
                        { "name": "published", "type": "bool" },
                        { "name": "rank", "type": "int64" },
                        {
                            "name": "embedding",
                            "type": "float[]",
                            "embed": {
                                "from": ["title", "body"],
                                "model_config": { "model_name": "openai/text-embedding-3-small", "api_key": "sk-li*******" },
                            },
                        },
                    ] })),
                )
                .with("*", json!({}))
                .prevent_stray_requests()
        })
        .await;

    app.command("search:index Article").await.assert_successful();
    app.command("search:index Article").await.assert_successful();
    let sent = http.sent();
    assert_eq!(
        sent.iter().map(path).collect::<Vec<_>>(),
        [
            "GET /collections/articles",
            "POST /collections",
            "GET /collections/articles"
        ]
    );
    assert_eq!(
        sent[1].json::<Value>().unwrap()["fields"][4],
        json!({
            "name": "embedding",
            "type": "float[]",
            "embed": {
                "from": ["title", "body"],
                "model_config": { "model_name": "openai/text-embedding-3-small", "api_key": "sk-live-1234" },
            },
        })
    );
}

#[tokio::test]
async fn turbopuffer_ranks_by_weighted_bm25_and_orders_only_a_search_without_terms() {
    let directory = crate::support::TempDir::new("search-turbopuffer");
    let app = app(&directory, turbopuffer()).await;
    app.scope(async || {
        let http = client::fake()
            .with(
                "gcp-us-central1.turbopuffer.com/v2/namespaces/articles/query",
                |request: &Request| {
                    if request.json::<Value>().unwrap().get("aggregate_by").is_some() {
                        json!({ "aggregations": { "count": 2 } })
                    } else {
                        json!({ "rows": [{ "id": 1, "$dist": 2.5 }, { "id": 2, "$dist": 1.0 }] })
                    }
                },
            )
            .with("*", json!({ "status": "OK" }))
            .prevent_stray_requests();

        create!(Article {
            title: "Turbopuffer notes",
            body: "Namespaces",
            published: false,
            rank: 7
        })
        .await?;
        let page = Article::search("rust")
            .filter(Article::published.eq(true))
            .filter(Article::rank.ge(3))
            .paginate(2)
            .await?;
        assert_eq!(titles(page.items()), ["Rust for web developers", "Go concurrency"]);
        assert_eq!(page.total(), 2);
        // Only a page reads the total, so `keys` sends no count query...
        assert_eq!(Article::search("rust").keys().await?, [1, 2]);
        let error = Article::search("rust").order_by(Article::rank.asc()).get().await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "Turbopuffer can't order a search of `Article` with terms: it ranks it by its text's BM25 score or by \
             one attribute, not both; remove `order_by`, or search without terms"
        );
        // A search without terms ranks by one attribute, the key by default, and counts every row...
        // that passes the filters...
        Article::search(" ").order_by(Article::rank.desc()).paginate(2).await?;
        Article::search("").keys().await?;
        let error = Article::search("")
            .order_by(Article::rank.desc())
            .oldest(Article::id)
            .get()
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Turbopuffer orders a search of `Article` by one attribute, and the search has 2; order by one"
        );

        let sent = http.sent();
        assert!(sent.iter().all(|request| request.has_header("authorization", "Bearer tpuf")));
        assert_eq!(
            sent[0].json::<Value>()?,
            json!({
                "upsert_rows": [{ "id": 4, "title": "Turbopuffer notes", "body": "Namespaces", "published": false, "rank": 7 }],
                "schema": {
                    "id": "uint",
                    "title": { "type": "string", "full_text_search": true, "filterable": false },
                    "body": { "type": "string", "full_text_search": true, "filterable": false },
                    "published": "bool",
                    "rank": "int",
                },
            })
        );
        let filters = json!(["And", [["published", "Eq", true], ["rank", "Gte", 3]]]);
        assert_eq!(
            sent[1].json::<Value>()?,
            json!({
                "rank_by": ["Sum", [["Product", 3, ["Sum", [["title", "BM25", "rust"], ["title", "BM25", "rust", { "last_as_prefix": true }]]]], ["Sum", [["body", "BM25", "rust"], ["body", "BM25", "rust", { "last_as_prefix": true }]]]]],
                "filters": filters,
                "offset": 0,
                "limit": 2,
            })
        );
        assert_eq!(
            sent[2].json::<Value>()?,
            json!({
                "aggregate_by": { "count": ["Count"] },
                "filters": ["And", [
                    ["Or", [
                        ["title", "ContainsAnyToken", "rust", { "last_as_prefix": true }],
                        ["body", "ContainsAnyToken", "rust", { "last_as_prefix": true }],
                    ]],
                    filters,
                ]],
            })
        );
        assert_eq!(sent[3].json::<Value>()?["aggregate_by"], Value::Null);
        assert_eq!(
            sent[4].json::<Value>()?,
            json!({ "rank_by": ["rank", "desc"], "offset": 0, "limit": 2 })
        );
        assert_eq!(sent[5].json::<Value>()?, json!({ "aggregate_by": { "count": ["Count"] } }));
        assert_eq!(
            sent[6].json::<Value>()?,
            json!({ "rank_by": ["id", "asc"], "offset": 0, "limit": 1000 })
        );
        assert_eq!(sent.len(), 7, "the refused orders send nothing");
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap();
}

/// `search:index` adds the fields a Typesense collection is missing and leaves the others, sends
/// Turbopuffer's schema through a write, and sends Meilisearch every setting.
#[tokio::test]
async fn search_index_creates_missing_indexes_and_sends_the_settings() {
    let directory = crate::support::TempDir::new("search-index-typesense");
    let typesense = app(&directory, typesense()).await;
    typesense
        .scope(async || {
            // `rank` lost its `sort`, `published` is missing, and `legacy` is a field no mark...
            // names any more. The documents already in the collection lack `published`, so it's...
            // added as optional...
            let fields = json!([
                { "name": "title", "type": "string", "facet": false, "optional": false, "sort": false },
                { "name": "body", "type": "string", "facet": false, "optional": false, "sort": false },
                { "name": "rank", "type": "int64", "facet": true, "optional": false, "sort": false },
                { "name": "legacy", "type": "string", "facet": false, "optional": true, "sort": false },
            ]);
            let http = client::fake()
                .with(
                    "typesense.test:8108/collections/articles",
                    client::sequence()
                        .push(json!({ "name": "articles", "fields": fields }))
                        .push(json!({})),
                )
                .prevent_stray_requests();
            typesense
                .command("search:index Article")
                .await
                .assert_successful()
                .assert_error_output_contains("Index `articles` synced.");
            assert_eq!(
                http.sent()[1].json::<Value>()?,
                json!({ "fields": [
                    { "name": "published", "type": "bool", "facet": true, "optional": true, "sort": false },
                ] })
            );
            Ok::<_, laravel::Error>(())
        })
        .await
        .unwrap();

    let directory = crate::support::TempDir::new("search-index-turbopuffer");
    let turbopuffer = app(&directory, turbopuffer()).await;
    turbopuffer
        .scope(async || {
            let http = client::fake()
                .with(
                    "gcp-us-central1.turbopuffer.com/v2/namespaces/articles",
                    json!({ "status": "OK" }),
                )
                .prevent_stray_requests();
            turbopuffer
                .command("search:index Article")
                .await
                .assert_successful()
                .assert_error_output_contains("Index `articles` synced.");
            let sent = http.sent();
            assert_eq!(sent.len(), 1);
            let write = sent[0].json::<Value>()?;
            assert_eq!(write["create_namespace"], json!(true));
            assert_eq!(write["schema"]["rank"], json!("int"));
            Ok::<_, laravel::Error>(())
        })
        .await
        .unwrap();

    let directory = crate::support::TempDir::new("search-index-meilisearch");
    let meilisearch = app(&directory, meilisearch()).await;
    meilisearch
        .scope(async || {
            let http = client::fake()
                .with("meili.test/indexes/articles", json!({ "uid": "articles" }))
                .with(
                    "meili.test/indexes/articles/settings",
                    client::sequence()
                        .push(json!({
                            "searchableAttributes": ["title", "body"],
                            "filterableAttributes": ["id", "published", "rank"],
                            "sortableAttributes": ["id", "rank"],
                            "rankingRules": ["sort", "words"],
                            "embedders": { "laravel": { "source": "huggingFace", "model": "BAAI/bge-small-en-v1.5" } },
                        }))
                        .push(json!({ "taskUid": 3 })),
                )
                .with("meili.test/tasks/3", json!({ "uid": 3, "status": "succeeded" }))
                .prevent_stray_requests();
            meilisearch
                .command("search:index Article")
                .await
                .assert_successful()
                .assert_error_output_contains("Index `articles` synced.");
            assert_eq!(
                http.sent()[2].json::<Value>()?,
                json!({
                    "searchableAttributes": ["title", "body"],
                    "filterableAttributes": ["id", "published", "rank"],
                    "sortableAttributes": ["id", "rank"],
                    "rankingRules": ["sort", "words"],
                    "embedders": { "laravel": null },
                })
            );
            Ok::<_, laravel::Error>(())
        })
        .await
        .unwrap();
}

/// A search for a UUID is a text search like any other, so it finds the ticket whose title holds
/// the UUID, not the ticket the UUID is the key of.
#[tokio::test]
async fn a_search_for_a_uuid_matches_text_not_keys() {
    let directory = crate::support::TempDir::new("search-uuid");
    let app = app(&directory, EngineConfig::Database).await;
    app.scope(async || {
        let login = Ticket::query()
            .filter(Ticket::title.eq("Broken login"))
            .first()
            .await?
            .expect("the login ticket");
        let duplicate = create!(Ticket {
            title: format!("Duplicate of {}", login.id)
        })
        .await?;
        let found = async || Ticket::search(login.id.to_string()).keys().await;
        assert_eq!(found().await?, [duplicate.id]);
        tickets_filter_on_their_keys().await
    })
    .await
    .unwrap();
}

/// A search of an index that doesn't exist, such as one just flushed, finds nothing, and its `raw`
/// is `null`.
#[tokio::test]
async fn a_missing_index_finds_nothing() {
    for engine in [meilisearch(), typesense(), turbopuffer()] {
        let directory = crate::support::TempDir::new("search-missing-index");
        let app = app(&directory, engine).await;
        app.scope(async || {
            let _http = client::fake().with("*", 404).prevent_stray_requests();
            assert_eq!(Article::search("rust").raw().await?, Value::Null);
            assert!(Article::search("rust").get().await?.is_empty());
            Ok::<_, laravel::Error>(())
        })
        .await
        .unwrap();
    }
}

/// Semantic and hybrid searches on each engine, of memos that the application embeds and of
/// articles that the engine embeds. Storing an embedding needs vectors, so the memos live in
/// PostgreSQL.
#[cfg(feature = "database-postgres")]
mod meaning {
    use super::*;

    async fn app(database: &str, engine: EngineConfig) -> Application {
        let url = std::env::var("LARAVEL_TEST_POSTGRES_URL").expect("set `LARAVEL_TEST_POSTGRES_URL` to run this test");
        let connection = crate::support::fresh_database(&url, database).await.unwrap();
        app_on(
            connection,
            SearchConfig {
                engine,
                ..SearchConfig::default()
            },
        )
        .await
    }

    /// Seed the four memos of `search_semantic`, each embedded by its keywords, and a fifth without
    /// text, which has no embedding.
    async fn seed_memos() -> laravel::Result<Vec<Memo>> {
        let mut memos = crate::search_semantic::seed_memos().await?;
        memos.push(
            create!(Memo {
                title: " ",
                body: "",
                category: "dinner",
                views: 0
            })
            .await?,
        );

        Ok(memos)
    }

    fn memo_titles(memos: &[Memo]) -> Vec<&str> {
        memos.iter().map(|memo| memo.title.as_str()).collect()
    }

    /// Two dishes whose titles mean nothing to the keywords embedder, so only their authors'
    /// names place them: "Pasta Grannies" embeds as `[1, 0, 0, 1]`, and "Sweet Tooth Bakery" as
    /// `[0, 1, 0, 1]`, which is 0.5 similar to it.
    pub(super) async fn seed_dishes() -> laravel::Result<Vec<Dish>> {
        let grannies = create!(Author { name: "Pasta Grannies" }).await?;
        let bakery = create!(Author {
            name: "Sweet Tooth Bakery"
        })
        .await?;
        let lunch = create!(Dish {
            author_id: grannies.id,
            title: "Sunday lunch"
        })
        .await?;
        let baking = create!(Dish {
            author_id: bakery.id,
            title: "Sunday baking"
        })
        .await?;

        Ok(vec![lunch, baking])
    }

    pub(super) async fn dish_titles(query: search::Query<Dish>) -> laravel::Result<Vec<String>> {
        Ok(query.get().await?.into_iter().map(|dish| dish.title).collect())
    }

    /// The embedding of a model with a search document embeds the document's text, which
    /// includes the author's name, and a semantic search reads it from the model's column.
    #[tokio::test]
    #[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database with the pgvector extension available"]
    async fn a_model_with_a_document_embeds_the_documents_text() {
        let app = app("search_document_meaning", EngineConfig::Database).await;
        app.scope(async || {
            let dishes = seed_dishes().await?;
            let stored: Option<db::Vector> = db::table("dishes")
                .filter(db::col("id").eq(dishes[0].id))
                .value("embedding")
                .await?;
            assert_eq!(stored, Some(vec![1.0, 0.0, 0.0, 1.0].into()));
            assert_eq!(
                dish_titles(Dish::search("pasta grannies").semantic().min_similarity(0.6)).await?,
                ["Sunday lunch"]
            );
            assert_eq!(
                dish_titles(Dish::search("sweet").semantic().min_similarity(0.6)).await?,
                ["Sunday baking"]
            );
            Ok::<_, laravel::Error>(())
        })
        .await
        .unwrap();
    }

    /// The requests to `route`, such as `POST /multi-search`, in order.
    fn sent_to(http: &client::HttpFake, route: &str) -> Vec<Request> {
        http.sent()
            .into_iter()
            .filter(|request| path(request) == route)
            .collect()
    }

    const PASTA: [f64; 4] = [1.0, 0.0, 0.0, 1.0];

    #[tokio::test]
    #[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database with the pgvector extension available"]
    async fn meilisearch_searches_by_meaning_with_the_applications_embeddings_or_its_embedder() {
        let app = app(
            "search_meilisearch_meaning",
            EngineConfig::Meilisearch(MeilisearchEngine {
                host: "http://meili.test".into(),
                key: Some("secret".into()),
                embedder: Some(MeilisearchEmbedder::Named("articles-embedder".into())),
            }),
        )
        .await;
        app.scope(async || {
            let rules = json!(["words", "typo", "proximity", "attributeRank", "sort", "wordPosition", "exactness"]);
            // A new index's ranking rules, and the task of an update...
            let settings = |rules: Value| {
                move |request: &Request| match request.method().as_str() {
                    "GET" => json!({ "rankingRules": rules }),
                    _ => json!({ "taskUid": 1 }),
                }
            };
            let http = client::fake()
                // Meilisearch answers every search of the memos with its own order, and a...
                // filtered one with the desserts...
                .with("meili.test/indexes/memos/search", |request: &Request| {
                    if request.json::<Value>().unwrap().get("filter").is_some() {
                        json!({ "hits": [{ "id": 3 }, { "id": 2 }] })
                    } else {
                        json!({ "hits": [{ "id": 1 }, { "id": 3 }, { "id": 2 }] })
                    }
                })
                .with(
                    "meili.test/indexes/articles/search",
                    json!({ "hits": [{ "id": 2 }, { "id": 1 }] }),
                )
                .with("meili.test/indexes/memos", 404)
                .with("meili.test/indexes/articles", 404)
                .with("meili.test/indexes/memos/settings", settings(rules.clone()))
                .with("meili.test/indexes/articles/settings", settings(rules))
                .with("meili.test/tasks/1", json!({ "uid": 1, "status": "succeeded" }))
                .with("*", json!({ "taskUid": 1 }))
                .prevent_stray_requests();

            seed_memos().await?;
            // Meilisearch reads a userProvided embedder's vectors from `_vectors`, and a memo without...
            // text has a `null` one...
            let upserts = sent_to(&http, "POST /indexes/memos/documents");
            assert_eq!(
                upserts[0].json::<Value>()?,
                json!([{
                    "id": 1,
                    "title": "How I make carbonara",
                    "body": "Guanciale and eggs.",
                    "category": "dinner",
                    "_vectors": { "embedding": PASTA },
                }])
            );
            assert_eq!(upserts[4].json::<Value>()?[0]["_vectors"], json!({ "embedding": null }));

            // A semantic search keeps Meilisearch's order, and sends a ranking score threshold...
            // only when the search sets one...
            let found = Memo::search("pasta").semantic().limit(10).get().await?;
            assert_eq!(
                memo_titles(&found),
                ["How I make carbonara", "Spaghetti for dessert", "Chocolate cake"]
            );
            assert_eq!(
                sent_to(&http, "POST /indexes/memos/search")[0].json::<Value>()?,
                json!({
                    "q": "pasta",
                    "hitsPerPage": 10,
                    "page": 1,
                    "attributesToRetrieve": ["id"],
                    "vector": PASTA,
                    "hybrid": { "embedder": "embedding", "semanticRatio": 1.0 },
                })
            );

            // A hybrid search is one search whose semantic ratio is the semantic weight's share...
            let fused = Memo::search("pasta")
                .hybrid()
                .weights(1.0, 3.0)
                .filter(Memo::category.eq("dessert"))
                .get()
                .await?;
            assert_eq!(memo_titles(&fused), ["Spaghetti for dessert", "Chocolate cake"]);
            assert_eq!(
                sent_to(&http, "POST /indexes/memos/search")[1].json::<Value>()?,
                json!({
                    "q": "pasta",
                    "filter": "category = \"dessert\"",
                    "hitsPerPage": 1000,
                    "page": 1,
                    "attributesToRetrieve": ["id"],
                    "vector": PASTA,
                    "hybrid": { "embedder": "embedding", "semanticRatio": 0.75 },
                })
            );

            assert_eq!(
                Memo::search("pasta").hybrid().raw().await?["hits"],
                json!([{ "id": 1 }, { "id": 3 }, { "id": 2 }])
            );

            // Articles declare no embeddings, so Meilisearch embeds the terms with its own embedder...
            let found = Article::search("rust").semantic().min_similarity(0.5).limit(10).get().await?;
            assert_eq!(titles(&found), ["Go concurrency", "Rust for web developers"]);
            assert_eq!(
                sent_to(&http, "POST /indexes/articles/search")[0].json::<Value>()?,
                json!({
                    "q": "rust",
                    "hitsPerPage": 10,
                    "page": 1,
                    "attributesToRetrieve": ["id"],
                    "hybrid": { "embedder": "articles-embedder", "semanticRatio": 1.0 },
                    "rankingScoreThreshold": 0.5,
                })
            );

            app.command("search:index Memo").await.assert_successful();
            app.command("search:index Article").await.assert_successful();
            assert_eq!(
                sent_to(&http, "PATCH /indexes/memos/settings")[0].json::<Value>()?,
                json!({
                    "searchableAttributes": ["title", "body"],
                    "filterableAttributes": ["id", "category"],
                    "sortableAttributes": ["id", "category"],
                    "rankingRules": ["sort", "words", "typo", "proximity", "attributeRank", "wordPosition", "exactness"],
                    "embedders": { "embedding": { "source": "userProvided", "dimensions": 4 } },
                })
            );
            // `MEILISEARCH_EMBEDDER` names an embedder that the index's settings already have...
            let articles = sent_to(&http, "PATCH /indexes/articles/settings")[0].json::<Value>()?;
            assert_eq!(articles["embedders"], Value::Null, "{articles}");
            Ok::<_, laravel::Error>(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    #[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database with the pgvector extension available"]
    async fn typesense_searches_by_meaning_through_multi_search() {
        let app = app(
            "search_typesense_meaning",
            EngineConfig::Typesense(TypesenseEngine {
                embedding_model: Some("ts/all-MiniLM-L12-v2".into()),
                ..typesense_settings()
            }),
        )
        .await;
        app.scope(async || {
            let http = client::fake()
                .with(
                    "typesense.test:8108/collections/memos/documents/import*",
                    client::response().body("{\"success\":true}\n"),
                )
                .with("typesense.test:8108/multi_search", |request: &Request| {
                    let body = request.json::<Value>().unwrap();
                    let results: Vec<Value> = body["searches"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|search| {
                            let ids: &[&str] = match (search["page"].as_str(), search["collection"].as_str()) {
                                (Some("1"), Some("articles")) => &["2", "1"],
                                (Some("1"), _) => &["1", "3"],
                                _ => &[],
                            };
                            let hits: Vec<Value> = ids
                                .iter()
                                .map(|id| json!({ "document": { "id": id }, "vector_distance": 0.1 }))
                                .collect();
                            json!({ "found": ids.len(), "hits": hits })
                        })
                        .collect();
                    json!({ "results": results })
                })
                .with("typesense.test:8108/collections/memos", 404)
                .with("typesense.test:8108/collections/articles", 404)
                .with("*", json!({}))
                .prevent_stray_requests();

            seed_memos().await?;
            // Typesense rejects a `null` vector, so the memo without text has no `embedding` field...
            let lines: Vec<Value> = sent_to(&http, "POST /collections/memos/documents/import")
                .iter()
                .map(|request| serde_json::from_slice(request.body().strip_suffix(b"\n").unwrap()).unwrap())
                .collect();
            assert_eq!(lines[0]["embedding"], json!(PASTA));
            assert_eq!(
                lines[4],
                json!({ "id": "5", "title": " ", "body": "", "category": "dinner" })
            );
            // An upsert without a vector keeps the old one in Typesense's vector index, so the...
            // memo is deleted before it's imported...
            let deletes = sent_to(&http, "DELETE /collections/memos/documents");
            assert_eq!(deletes.len(), 1);
            assert_eq!(query(&deletes[0]), BTreeMap::from([("filter_by".into(), "id:=[`5`]".into())]));

            let found = Memo::search("pasta").semantic().limit(10).get().await?;
            assert_eq!(memo_titles(&found), ["How I make carbonara", "Spaghetti for dessert"]);
            let fused = Memo::search("pasta")
                .hybrid()
                .weights(1.0, 3.0)
                .min_similarity(0.5)
                .limit(10)
                .keys()
                .await?;
            assert_eq!(fused, [1, 3]);
            // Articles declare no embeddings, so Typesense embeds them and the terms with...
            // `TYPESENSE_EMBEDDING_MODEL`...
            let found = Article::search("rust").semantic().limit(10).get().await?;
            assert_eq!(titles(&found), ["Go concurrency", "Rust for web developers"]);
            Article::search("rust").hybrid().limit(10).get().await?;

            // Each search is one page of one multi-search. A hybrid search's `vector_query` holds...
            // the semantic weight's share as `alpha`, and Typesense fuses the rankings itself...
            let searches: Vec<Value> = sent_to(&http, "POST /multi_search")
                .iter()
                .map(|request| request.json::<Value>().unwrap()["searches"].clone())
                .collect();
            assert_eq!(
                searches,
                [
                    json!([{
                        "collection": "memos",
                        "q": "*",
                        "query_by": "title,body",
                        "include_fields": "id",
                        "vector_query": "embedding:([1,0,0,1], k: 1000)",
                        "exclude_fields": "embedding",
                        "page": "1",
                        "per_page": "10",
                    }]),
                    json!([{
                        "collection": "memos",
                        "q": "pasta",
                        "query_by": "title,body",
                        "include_fields": "id",
                        "vector_query": "embedding:([1,0,0,1], k: 1000, alpha: 0.75, distance_threshold: 0.5)",
                        "exclude_fields": "embedding",
                        "page": "1",
                        "per_page": "10",
                    }]),
                    json!([{
                        "collection": "articles",
                        "q": "rust",
                        "query_by": "embedding",
                        "prefix": "false",
                        "include_fields": "id",
                        "vector_query": "embedding:([], k: 1000)",
                        "exclude_fields": "embedding",
                        "page": "1",
                        "per_page": "10",
                    }]),
                    json!([{
                        "collection": "articles",
                        "q": "rust",
                        "query_by": "title,body,embedding",
                        "query_by_weights": "3,1,0",
                        "prefix": "true,true,false",
                        "include_fields": "id",
                        "vector_query": "embedding:([], k: 1000, alpha: 0.5)",
                        "exclude_fields": "embedding",
                        "page": "1",
                        "per_page": "10",
                    }]),
                ]
            );

            app.command("search:index").await.assert_successful();
            let collections: BTreeMap<String, Value> = sent_to(&http, "POST /collections")
                .iter()
                .map(|request| {
                    let collection = request.json::<Value>().unwrap();
                    (collection["name"].as_str().unwrap().to_owned(), collection)
                })
                .collect();
            assert_eq!(
                collections["memos"]["fields"],
                json!([
                    { "name": "title", "type": "string", "facet": false, "optional": false, "sort": false },
                    { "name": "body", "type": "string", "facet": false, "optional": false, "sort": false },
                    { "name": "category", "type": "string", "facet": true, "optional": false, "sort": true },
                    { "name": "embedding", "type": "float[]", "num_dim": 4, "optional": true },
                ])
            );
            assert_eq!(
                collections["articles"]["fields"],
                json!([
                    { "name": "title", "type": "string", "facet": false, "optional": false, "sort": false },
                    { "name": "body", "type": "string", "facet": false, "optional": false, "sort": false },
                    { "name": "published", "type": "bool", "facet": true, "optional": false, "sort": false },
                    { "name": "rank", "type": "int64", "facet": true, "optional": false, "sort": true },
                    {
                        "name": "embedding",
                        "type": "float[]",
                        "embed": { "from": ["title", "body"], "model_config": { "model_name": "ts/all-MiniLM-L12-v2" } },
                    },
                ])
            );
            Ok::<_, laravel::Error>(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    #[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database with the pgvector extension available"]
    async fn turbopuffer_searches_by_meaning_and_fuses_ranks() {
        let app = app(
            "search_turbopuffer_meaning",
            EngineConfig::Turbopuffer(TurbopufferEngine {
                embedding_model: Some("openai/text-embedding-3-small".into()),
                ..turbopuffer_settings()
            }),
        )
        .await;
        let neighbors = json!([
            { "id": 1, "$dist": 0 },
            { "id": 2, "$dist": 0.29 },
            { "id": 3, "$dist": 0.29 },
            { "id": 4, "$dist": 0.78 },
        ]);
        let http = app
            .scope(async || {
                let neighbors = neighbors.clone();
                client::fake()
                    .with(
                        "gcp-us-central1.turbopuffer.com/v2/namespaces/memos/query",
                        move |request: &Request| {
                            let body = request.json::<Value>().unwrap();
                            if body.get("aggregate_by").is_some() {
                                json!({ "aggregations": { "count": 4 } })
                            } else if body.get("queries").is_some() {
                                // Reciprocal rank fusion answers with one list...
                                json!({ "results": [{ "rows": [{ "id": 3 }, { "id": 2 }] }] })
                            } else {
                                json!({ "rows": neighbors })
                            }
                        },
                    )
                    .with(
                        "gcp-us-central1.turbopuffer.com/v2/namespaces/articles/query",
                        |request: &Request| {
                            if request.json::<Value>().unwrap().get("aggregate_by").is_some() {
                                json!({ "aggregations": { "count": 12_000 } })
                            } else {
                                json!({ "rows": [{ "id": 2, "$dist": 0.1 }, { "id": 1, "$dist": 0.2 }] })
                            }
                        },
                    )
                    .with("*", json!({ "status": "OK" }))
                    .prevent_stray_requests()
            })
            .await;

        app.scope(async || {
            seed_memos().await?;
            // Every row of a namespace with a vector attribute needs a vector, so the memo without...
            // text gets a zero vector, which ranks last by meaning...
            let schema = json!({
                "id": "uint",
                "title": { "type": "string", "full_text_search": true, "filterable": false },
                "body": { "type": "string", "full_text_search": true, "filterable": false },
                "category": "string",
                "embedding": { "type": "[4]f32", "ann": true },
            });
            let writes = sent_to(&http, "POST /v2/namespaces/memos");
            assert_eq!(
                writes[0].json::<Value>()?,
                json!({
                    "upsert_rows": [{
                        "id": 1,
                        "title": "How I make carbonara",
                        "body": "Guanciale and eggs.",
                        "category": "dinner",
                        "embedding": PASTA,
                    }],
                    "schema": schema,
                    "distance_metric": "cosine_distance",
                })
            );
            assert_eq!(
                writes[4].json::<Value>()?,
                json!({
                    "upsert_rows": [{
                        "id": 5,
                        "title": " ",
                        "body": "",
                        "category": "dinner",
                        "embedding": [0.0, 0.0, 0.0, 0.0],
                    }],
                    "schema": schema,
                    "distance_metric": "cosine_distance",
                })
            );

            let found = Memo::search("pasta").semantic().limit(10).get().await?;
            assert_eq!(
                memo_titles(&found),
                ["How I make carbonara", "Chocolate cake", "Spaghetti for dessert", "Packing for Japan"]
            );
            let page = Memo::search("pasta").semantic().paginate(1).await?;
            assert_eq!(
                (memo_titles(page.items()), page.total()),
                (vec!["How I make carbonara"], 4)
            );
            let fused = Memo::search("pasta")
                .hybrid()
                .weights(1.0, 3.0)
                .filter(Memo::category.eq("dessert"))
                .get()
                .await?;
            assert_eq!(memo_titles(&fused), ["Spaghetti for dessert", "Chocolate cake"]);

            let queries: Vec<Value> = sent_to(&http, "POST /v2/namespaces/memos/query")
                .iter()
                .map(|request| request.json::<Value>().unwrap())
                .collect();
            let filters = json!(["category", "Eq", "dessert"]);
            assert_eq!(
                queries,
                [
                    json!({ "rank_by": ["embedding", "ANN", PASTA], "limit": 10 }),
                    json!({ "rank_by": ["embedding", "ANN", PASTA], "limit": 1 }),
                    json!({ "aggregate_by": { "count": ["Count"] } }),
                    json!({
                        "queries": [
                            {
                                "rank_by": ["Sum", [["Sum", [["title", "BM25", "pasta"], ["title", "BM25", "pasta", { "last_as_prefix": true }]]], ["Sum", [["body", "BM25", "pasta"], ["body", "BM25", "pasta", { "last_as_prefix": true }]]]]],
                                "filters": filters,
                                "limit": 1000,
                            },
                            { "rank_by": ["embedding", "ANN", PASTA], "filters": filters, "limit": 1000 },
                        ],
                        "rerank_by": ["RRF", { "weights": [1.0, 3.0] }],
                    }),
                ]
            );

            // Turbopuffer has no similarity cutoff, so `min_similarity` fails before a request...
            let message = "Turbopuffer has no similarity cutoff, so a search of namespace `memos` can't use \
                           `min_similarity`; remove `min_similarity`, or use another engine";
            let error = Memo::search("pasta").semantic().min_similarity(0.75).get().await.unwrap_err();
            assert_eq!(error.to_string(), message);
            let error = Memo::search("pasta").hybrid().min_similarity(0.75).get().await.unwrap_err();
            assert_eq!(error.to_string(), message);
            assert_eq!(sent_to(&http, "POST /v2/namespaces/memos/query").len(), queries.len());

            // Articles declare no embeddings, so Turbopuffer embeds their text fields, joined, and...
            // the terms with `TURBOPUFFER_EMBEDDING_MODEL`...
            create!(Article {
                title: "Turbopuffer notes",
                body: "Namespaces",
                published: false,
                rank: 7
            })
            .await?;
            let write = sent_to(&http, "POST /v2/namespaces/articles")[0].json::<Value>()?;
            assert_eq!(
                write["upsert_rows"][0]["embedding_input"],
                "Turbopuffer notes\n\nNamespaces"
            );
            assert_eq!(
                write["schema"]["embedding_input"],
                json!({ "type": "string", "embed": "openai/text-embedding-3-small", "filterable": false })
            );
            assert_eq!(write["distance_metric"], "cosine_distance");
            // Turbopuffer refuses an empty `embedding_input`, so a post without text sends a space...
            create!(Article {
                title: "",
                body: " ",
                published: false,
                rank: 8
            })
            .await?;
            let write = sent_to(&http, "POST /v2/namespaces/articles")[1].json::<Value>()?;
            assert_eq!(write["upsert_rows"][0]["embedding_input"], " ");
            let found = Article::search("rust").semantic().limit(10).get().await?;
            assert_eq!(titles(&found), ["Go concurrency", "Rust for web developers"]);
            assert_eq!(
                sent_to(&http, "POST /v2/namespaces/articles/query")[0].json::<Value>()?,
                json!({ "rank_by": ["embedding_input", "ANN", ["Embed", "rust"]], "limit": 10 })
            );
            Ok::<_, laravel::Error>(())
        })
        .await
        .unwrap();

        // A text page past the first 10,000 matches is empty, sends only the count, and keeps it...
        let before = http.sent().len();
        let page = app.get("/api/articles?q=rust&page=11").await.assert_ok().json();
        assert_eq!(
            (page["total"].clone(), page["data"].clone()),
            (json!(10_000), json!([]))
        );
        let sent = http.sent();
        assert_eq!(sent.len(), before + 1);
        assert!(sent[before].json::<Value>().unwrap().get("aggregate_by").is_some());
    }
}

#[tokio::test]
async fn a_failed_sync_is_reported_and_the_write_succeeds() {
    let directory = crate::support::TempDir::new("search-failed-sync");
    let url = format!("sqlite://{}?mode=rwc", directory.join("search.sqlite").display());
    let reported = Arc::new(Mutex::new(Vec::new()));
    let reports = Arc::clone(&reported);
    let app = Application::configure()
        .replace_env(Env::default())
        .with_config(move |config, _| {
            config.database.default = "primary".into();
            config.database.add_connection("primary", ConnectionConfig::new(url));
            config.set(SearchConfig {
                engine: meilisearch(),
                ..SearchConfig::default()
            });
        })
        .with_errors(move |errors, _| {
            errors.report_all(move |error| {
                reports.lock().unwrap().push(format!("{error:?}"));
            });
        })
        .create();
    app.scope(async || {
        create_articles().await?;
        let http = client::fake().with("*", 503).prevent_stray_requests();

        let mut article = create!(Article {
            title: "Rust for web developers",
            body: "Ownership",
            published: true,
            rank: 1
        })
        .await?;
        db::transaction(async |_| {
            create!(Article {
                title: "Go concurrency",
                body: "Channels",
                published: true,
                rank: 2
            })
            .await
        })
        .await?;
        update!(article { rank: 3 }).await?;
        article.delete().await?;

        assert_eq!(http.sent().len(), 4, "each write tried to sync");
        assert_eq!(
            db::table("articles").pluck::<String>("title").await?,
            ["Go concurrency"]
        );
        let reported = reported.lock().unwrap();
        assert_eq!(reported.len(), 4, "{reported:#?}");
        for (report, key) in reported.iter().zip([1, 2, 1, 1]) {
            assert!(
                report.contains(&format!(
                    "the write of `Article` {key} is saved, but syncing it failed, so the index may be stale; sync the row \
                     again with `search::sync`, or run `search:import Article`"
                )) && report.contains("503 Service Unavailable"),
                "{report}"
            );
        }
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn documents_index_the_fields_their_struct_marks() {
    let directory = crate::support::TempDir::new("search-documents");
    let app = app(&directory, meilisearch()).await;
    app.scope(async || {
        let http = client::fake()
            .with("*/search", json!({ "hits": [{ "id": 1 }], "totalHits": 1 }))
            .with("*", json!({ "taskUid": 1 }))
            .prevent_stray_requests();

        create!(Note {
            author_id: 1,
            title: "Release notes"
        })
        .await?;
        let notes = Note::search("release").filter(col("author").eq("Taylor")).get().await?;
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].author.name, "Taylor", "the results load `indexed`'s relations");

        let sent = http.sent();
        assert_eq!(
            sent[0].json::<Value>()?,
            json!([{ "id": 1, "title": "Release notes", "author": "Taylor" }])
        );
        assert_eq!(sent[1].json::<Value>()?["filter"], json!("author = \"Taylor\""));

        let error = Note::search("release")
            .filter(col("title").eq("x"))
            .get()
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "a search of `Note` can't filter on `title`, which isn't marked `#[search(filterable)]`; add `filterable` \
             to the `#[search(..)]` of `NoteDocument`'s `title` field, adding the field when it's missing"
        );
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn the_database_engine_rejects_a_document_field_that_isnt_a_column() {
    let directory = crate::support::TempDir::new("search-documents-database");
    let app = app(&directory, EngineConfig::Database).await;
    app.scope(async || {
        create!(Note {
            author_id: 1,
            title: "Release notes"
        })
        .await?;
        let found = Note::search("release").get().await?;
        assert_eq!(found.len(), 1);
        let error = Note::search("release")
            .filter(col("author").eq("Taylor"))
            .get()
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "the `database` engine can't filter or order a search of `Note` by `author`, because `author` is a \
             field of the search document and not a column of `notes`; set `SEARCH_ENGINE` to an engine with an \
             index, or use a column"
        );
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap();
}

/// `search:delete-index` deletes an index that no model uses by exactly its name, with the
/// prefix added unless the name starts with it, on each remote engine, and succeeds for a
/// missing index of any name, saying there's nothing to delete.
#[tokio::test]
async fn deleting_an_index_no_model_uses() {
    for (engine, route) in [
        (meilisearch(), "/indexes/demo_old_posts"),
        (typesense(), "/collections/demo_old_posts"),
        (turbopuffer(), "/v2/namespaces/demo_old_posts"),
    ] {
        let directory = crate::support::TempDir::new("search-delete-index");
        let search = SearchConfig {
            engine,
            prefix: "demo_".into(),
            ..SearchConfig::default()
        };
        let app = app_with(&directory, search).await;
        // `old_posts` exists, and every other index is missing...
        let http = app
            .scope(async || {
                client::fake()
                    .with(&format!("*{route}"), json!({ "uid": "demo_old_posts" }))
                    .with("*", 404)
                    .prevent_stray_requests()
            })
            .await;
        for name in ["old_posts", "demo_old_posts"] {
            app.command(&format!("search:delete-index {name}"))
                .await
                .assert_successful()
                .assert_error_output_contains("Index `demo_old_posts` deleted.");
        }
        let deleted = format!("DELETE {route}");
        assert!(http.sent().iter().map(path).any(|sent| sent == deleted));

        // A missing index succeeds too, whether a model uses its name or not, so the command runs...
        // again, but it doesn't claim a deletion...
        app.command("search:delete-index Article")
            .await
            .assert_successful()
            .assert_error_output_contains("Index `demo_articles` doesn't exist, so there's nothing to delete.");
        app.command("search:delete-index Articles")
            .await
            .assert_successful()
            .assert_error_output_contains("Index `demo_Articles` doesn't exist, so there's nothing to delete.");
    }
}

#[tokio::test]
async fn the_discard_engine_keeps_and_finds_nothing() {
    let directory = crate::support::TempDir::new("search-discard");
    let app = app(&directory, EngineConfig::Discard).await;
    app.scope(async || {
        let http = client::fake().prevent_stray_requests();
        create!(Article {
            title: "Rust again",
            body: "More",
            published: true,
            rank: 1
        })
        .await?;
        assert!(Article::search("rust").get().await?.is_empty());
        assert!(http.sent().is_empty());
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap();

    // It keeps no indexes, so the commands that manage them say so rather than claim success...
    for command in [
        "search:import Article",
        "search:flush Article",
        "search:delete-index Article",
        "search:delete-index old_posts",
    ] {
        app.command(command)
            .await
            .assert_successful()
            .assert_error_output_contains("The `discard` engine keeps no indexes, so there's nothing to do.");
    }
    app.command("search:index Article")
        .await
        .assert_successful()
        .assert_error_output_contains("The `discard` engine keeps no indexes, so there's nothing to do.");
}

mod custom {
    use std::sync::{Arc, Mutex};

    use laravel::foundation::StartupError;
    use laravel::search::{Document, Engine, Hits, Index, Search};

    use super::*;

    #[derive(Debug)]
    struct Settings {
        keys: Vec<i64>,
    }

    struct Fixed {
        keys: Vec<i64>,
        written: Arc<Mutex<Vec<String>>>,
    }

    impl Engine for Fixed {
        async fn upsert(&self, index: &Index, documents: &[Document]) -> laravel::Result<()> {
            let mut written = self.written.lock().unwrap();
            written.extend(
                documents
                    .iter()
                    .map(|document| format!("{} {}", index.name, document.key)),
            );
            Ok(())
        }

        async fn delete(&self, _index: &Index, _keys: &[Value]) -> laravel::Result<()> {
            Ok(())
        }

        async fn search(&self, _index: &Index, search: &Search) -> laravel::Result<Hits> {
            assert_eq!(search.terms, "rust");
            Ok(Hits::new(
                self.keys.iter().map(|key| json!(key)).collect(),
                self.keys.len() as u64,
            ))
        }

        async fn flush(&self, index: &Index) -> laravel::Result<()> {
            self.written.lock().unwrap().push(format!("flush {}", index.name));
            Ok(())
        }

        async fn sync_index(&self, index: &Index) -> laravel::Result<()> {
            self.written.lock().unwrap().push(format!("index {}", index.name));
            Ok(())
        }

        async fn delete_index(&self, name: &str) -> laravel::Result<bool> {
            self.written.lock().unwrap().push(format!("delete {name}"));
            Ok(true)
        }
    }

    /// An application on the `fixed` engine, whose writes and index operations `written`
    /// records, with the `articles` table.
    async fn fixed_app(
        directory: &crate::support::TempDir,
        prefix: &str,
        written: &Arc<Mutex<Vec<String>>>,
    ) -> Application {
        let url = format!("sqlite://{}?mode=rwc", directory.join("search.sqlite").display());
        let shared = Arc::clone(written);
        let prefix = prefix.to_owned();
        let app = Application::configure()
            .replace_env(Env::default())
            .with_config(move |config, _| {
                config.database.default = "primary".into();
                config.database.add_connection("primary", ConnectionConfig::new(url));
                config.set(SearchConfig {
                    engine: EngineConfig::custom("fixed")
                        .settings(Settings { keys: vec![2, 1] })
                        .into(),
                    prefix,
                    ..SearchConfig::default()
                });
            })
            .with_services(move |app| {
                let written = Arc::clone(&shared);
                app.search().extend("fixed", move |_app, definition| {
                    let keys = definition.settings::<Settings>().map(|settings| settings.keys.clone());
                    let written = Arc::clone(&written);
                    async move { Ok(Fixed { keys: keys?, written }) }
                });
            })
            .create();
        app.scope(create_articles).await.unwrap();

        app
    }

    #[tokio::test]
    async fn a_registered_engine_reads_its_settings_and_answers_searches() {
        let directory = crate::support::TempDir::new("search-custom");
        let written = Arc::new(Mutex::new(Vec::new()));
        let app = fixed_app(&directory, "", &written).await;
        app.scope(async || {
            for title in ["First", "Second"] {
                create!(Article {
                    title,
                    body: "",
                    published: true,
                    rank: 1
                })
                .await?;
            }
            assert_eq!(titles(&Article::search("rust").get().await?), ["Second", "First"]);
            Ok::<_, laravel::Error>(())
        })
        .await
        .unwrap();
        assert_eq!(*written.lock().unwrap(), ["articles 1", "articles 2"]);
    }

    /// Each command takes the model's struct name, its index's name without the prefix, or the
    /// name with the prefix that the commands print.
    #[tokio::test]
    async fn the_commands_take_the_index_name_with_or_without_the_prefix() {
        let directory = crate::support::TempDir::new("search-custom-prefix");
        let written = Arc::new(Mutex::new(Vec::new()));
        let app = fixed_app(&directory, "demo_", &written).await;
        app.scope(async || {
            search::without_syncing(async || {
                create!(Article {
                    title: "First",
                    body: "",
                    published: true,
                    rank: 1
                })
                .await
            })
            .await?;
            Ok::<_, laravel::Error>(())
        })
        .await
        .unwrap();

        for name in ["Article", "articles", "demo_articles"] {
            app.command(&format!("search:index {name}"))
                .await
                .assert_successful()
                .assert_error_output_contains("Index `demo_articles` synced.");
            app.command(&format!("search:import {name}"))
                .await
                .assert_successful()
                .assert_error_output_contains("1 `Article` row imported into index `demo_articles`.");
            app.command(&format!("search:flush {name}"))
                .await
                .assert_successful()
                .assert_error_output_contains("Index `demo_articles` flushed.");
            app.command(&format!("search:delete-index {name}"))
                .await
                .assert_successful()
                .assert_error_output_contains("Index `demo_articles` deleted.");
            assert_eq!(
                std::mem::take(&mut *written.lock().unwrap()),
                [
                    "index demo_articles",
                    "demo_articles 1",
                    "flush demo_articles",
                    "delete demo_articles"
                ],
                "{name}"
            );
        }
        app.command("search:index demo_")
            .await
            .assert_failed()
            .assert_error_output_contains("no searchable model is called `demo_`; the searchable models are `");

        // An index no model uses, such as one a rename left behind, is deleted by its name, which...
        // gets the prefix unless it already has it...
        for name in ["old_articles", "demo_old_articles"] {
            app.command(&format!("search:delete-index {name}"))
                .await
                .assert_successful()
                .assert_error_output_contains("Index `demo_old_articles` deleted.");
        }
        assert_eq!(
            *written.lock().unwrap(),
            ["delete demo_old_articles", "delete demo_old_articles"]
        );
    }

    #[tokio::test]
    async fn an_unregistered_engine_fails_at_startup() {
        let error = Application::configure()
            .replace_env(Env::from_iter([("SEARCH_ENGINE", "algolia")]))
            .try_create()
            .unwrap_err();
        assert_eq!(
            error,
            StartupError::Search(
                "`SEARCH_ENGINE` is set to `algolia`, which isn't a search engine: use `database`, `discard`, \
                 `meilisearch`, `turbopuffer`, `typesense`, or an engine registered with \
                 `app.search().extend(\"algolia\", ..)`"
                    .into()
            )
        );
    }
}

/// The same searches against real servers, each run in indexes of its own, which it deletes by
/// name afterward, even when an assertion fails. Start them as the guide's testing section shows.
mod live {
    use std::panic::AssertUnwindSafe;
    use std::time::Duration;

    use futures_util::FutureExt as _;

    use super::*;

    /// A prefix no other run shares, so a run only touches the indexes it creates.
    fn prefix() -> String {
        format!("omega_rust_test_{}_", ulid::Ulid::generate().to_string().to_lowercase())
    }

    fn var(name: &str) -> String {
        std::env::var(name).unwrap_or_else(|_| panic!("set `{name}` to run this test"))
    }

    async fn live_app(directory: &crate::support::TempDir, engine: EngineConfig, prefix: &str) -> Application {
        app_with(
            directory,
            SearchConfig {
                engine,
                prefix: prefix.to_owned(),
                ..SearchConfig::default()
            },
        )
        .await
    }

    /// Run `body`, then delete the indexes of `models` that this run created, then report
    /// `body`'s failure.
    async fn cleaning(app: &Application, models: &[&str], body: impl Future<Output = laravel::Result<()>>) {
        let outcome = AssertUnwindSafe(app.scope(async || body.await)).catch_unwind().await;
        for model in models {
            app.command(&format!("search:delete-index {model}"))
                .await
                .assert_successful();
        }
        match outcome {
            Ok(result) => result.unwrap(),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    /// Wait until `found` returns `expected`, for engines that apply writes in the background.
    async fn eventually<T: PartialEq + std::fmt::Debug>(
        expected: T,
        mut found: impl AsyncFnMut() -> laravel::Result<T>,
    ) -> laravel::Result<()> {
        let mut last = None;
        for _ in 0..300 {
            let value = found().await?;
            if value == expected {
                return Ok(());
            }
            last = Some(value);
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        panic!("expected {expected:?}, but the engine still returns {last:?}");
    }

    async fn keys(search: search::Query<Article>) -> laravel::Result<Vec<i64>> {
        search.keys().await
    }

    async fn sorted(search: search::Query<Article>) -> laravel::Result<Vec<i64>> {
        let mut keys = search.keys().await?;
        keys.sort_unstable();
        Ok(keys)
    }

    /// The searches every engine answers the same way, after `search:index` and `search:import`.
    async fn exercise(app: &Application, orders: bool) -> laravel::Result<()> {
        app.command("search:index Article").await.assert_successful();
        app.command("search:import Article").await.assert_successful();
        eventually(vec![1, 2, 3], async || sorted(Article::search("rust")).await).await?;

        // `title` weighs 3, so the posts with `rust` in their title rank above the one with it in...
        // its body...
        let ranked = keys(Article::search("rust")).await?;
        assert_eq!(ranked.last(), Some(&2), "{ranked:?}");
        assert_eq!(
            sorted(Article::search("rust").filter(Article::published.eq(true))).await?,
            [1, 2]
        );
        assert_eq!(
            sorted(
                Article::search("rust")
                    .filter(Article::rank.le(40))
                    .filter(Article::rank.is_not_in([10]))
            )
            .await?,
            [1, 3]
        );
        // As in SQL, `is_in` an empty list matches nothing, and `is_not_in` one matches everything...
        let none = Vec::<i64>::new;
        assert_eq!(
            sorted(Article::search("rust").filter(Article::rank.is_in(none()))).await?,
            none()
        );
        assert_eq!(
            sorted(Article::search("rust").filter(Article::id.is_in(none()))).await?,
            none()
        );
        assert_eq!(
            sorted(Article::search("rust").filter(Article::rank.is_not_in(none()))).await?,
            [1, 2, 3]
        );
        assert_eq!(
            sorted(Article::search("rust").filter(Article::id.is_not_in(none()))).await?,
            [1, 2, 3]
        );
        if orders {
            assert_eq!(
                keys(Article::search("rust").order_by(Article::rank.asc())).await?,
                [3, 2, 1]
            );
            assert_eq!(
                keys(
                    Article::search("rust")
                        .filter(Article::published.eq(true))
                        .latest(Article::rank)
                )
                .await?,
                [1, 2]
            );
        }
        let page = Article::search("rust").paginate(2).await?;
        assert_eq!((page.items().len(), page.total()), (2, 3));
        assert!(Article::search("kubernetes").get().await?.is_empty());
        // A search without terms finds every indexed post, and counts them...
        assert_eq!(sorted(Article::search("")).await?, [1, 2, 3]);
        let everything = Article::search("").paginate(2).await?;
        assert_eq!((everything.items().len(), everything.total()), (2, 3));
        // Every engine matches the last word as a prefix, and counts the rows it finds...
        assert_eq!(keys(Article::search("concurr")).await?, [2]);
        assert_eq!(Article::search("concurr").paginate(10).await?.total(), 1);

        Article::find(3)
            .await?
            .expect("the drafts post exists")
            .delete()
            .await?;
        eventually(vec![1, 2], async || sorted(Article::search("rust")).await).await?;

        app.command("search:flush Article").await.assert_successful();
        eventually(Vec::new(), async || sorted(Article::search("rust")).await).await?;

        Ok(())
    }

    /// Index the tickets, then check that a filter on their UUID keys finds each one.
    async fn tickets(app: &Application) -> laravel::Result<()> {
        app.command("search:index Ticket").await.assert_successful();
        app.command("search:import Ticket").await.assert_successful();
        for title in ["broken", "slow"] {
            eventually(1, async || Ok(Ticket::search(title).keys().await?.len())).await?;
        }

        tickets_filter_on_their_keys().await
    }

    fn meilisearch_engine(embedder: Option<MeilisearchEmbedder>) -> EngineConfig {
        EngineConfig::Meilisearch(MeilisearchEngine {
            host: var("LARAVEL_TEST_MEILISEARCH_URL"),
            key: Some(var("LARAVEL_TEST_MEILISEARCH_KEY")),
            embedder,
        })
    }

    fn typesense_engine(embedding_model: Option<&str>) -> EngineConfig {
        let url = url::Url::parse(&var("LARAVEL_TEST_TYPESENSE_URL")).unwrap();
        EngineConfig::Typesense(TypesenseEngine {
            host: url.host_str().unwrap().into(),
            port: url.port_or_known_default().unwrap(),
            protocol: url.scheme().into(),
            api_key: Some(var("LARAVEL_TEST_TYPESENSE_KEY")),
            embedding_model: embedding_model.map(Into::into),
            embedding_api_key: None,
        })
    }

    fn turbopuffer_engine(embedding_model: Option<&str>) -> EngineConfig {
        EngineConfig::Turbopuffer(TurbopufferEngine {
            api_key: Some(var("LARAVEL_TEST_TURBOPUFFER_KEY")),
            region: "gcp-us-central1".into(),
            base_url: None,
            embedding_model: embedding_model.map(Into::into),
        })
    }

    #[tokio::test]
    #[ignore = "requires LARAVEL_TEST_MEILISEARCH_URL and LARAVEL_TEST_MEILISEARCH_KEY pointing to a Meilisearch server"]
    async fn meilisearch() {
        let directory = crate::support::TempDir::new("search-live-meilisearch");
        let engine = meilisearch_engine(None);
        let app = live_app(&directory, engine, &prefix()).await;
        cleaning(&app, &["Article", "Ticket"], async {
            exercise(&app, true).await?;
            tickets(&app).await?;
            // `options` reaches the request, and `raw` returns Meilisearch's whole response...
            app.command("search:import Article").await.assert_successful();
            eventually(vec![1, 2], async || sorted(Article::search("rust")).await).await?;
            let raw = Article::search("rust")
                .filter(Article::id.eq(1))
                .options(json!({ "showRankingScore": true }))
                .raw()
                .await?;
            assert_eq!(
                (raw["query"].clone(), raw["totalHits"].clone()),
                (json!("rust"), json!(1))
            );
            assert!(raw["hits"][0]["_rankingScore"].is_number(), "{raw}");

            // Posts that tie on the order come newest key first, as on the `database` engine,...
            // though the older one matches `rust` in its title...
            let mut second = Article::find(2).await?.expect("the second post exists");
            update!(second { rank: 30 }).await?;
            let tied = || Article::search("rust").order_by(Article::rank.asc());
            eventually(vec![2, 1], async || keys(tied()).await).await?;
            Ok(())
        })
        .await;
    }

    /// Meilisearch counts and pages at most 1,000 matches by default. Once the index's
    /// `maxTotalHits` is raised, a page past them holds the matches after them.
    #[tokio::test]
    #[ignore = "requires LARAVEL_TEST_MEILISEARCH_URL and LARAVEL_TEST_MEILISEARCH_KEY pointing to a Meilisearch server"]
    async fn meilisearch_pages_past_1000_results_once_the_index_allows() {
        let directory = crate::support::TempDir::new("search-live-meilisearch-pages");
        let prefix = prefix();
        let app = live_app(&directory, meilisearch_engine(None), &prefix).await;
        cleaning(&app, &["Article"], async {
            let rows: Vec<_> = (0..1001)
                .map(|number| db::values! { title: "Archive", body: "", published: true, rank: number })
                .collect();
            db::table("articles").insert(rows).await?;
            app.command("search:index Article").await.assert_successful();
            app.command("search:import Article").await.assert_successful();
            let page = async |url: &str| {
                let page = app.get(url).await.assert_ok().json();
                (page["total"].clone(), page["data"].as_array().map(Vec::len))
            };
            // The seeded posts and the 1,001 archived ones are 1,004, and two of the seeded ones...
            // are published, so the last of the 1,003 published posts is past the first 1,000...
            let thousandth = "/api/articles/one?published=1&order=1&page=1000";
            eventually(Some(1), async || Ok(page(thousandth).await.1)).await?;
            let last = "/api/articles/one?published=1&order=1&page=1003";
            assert_eq!(page(last).await.1, Some(0));

            client::patch(format!(
                "{}/indexes/{prefix}articles/settings/pagination",
                var("LARAVEL_TEST_MEILISEARCH_URL")
            ))
            .token(var("LARAVEL_TEST_MEILISEARCH_KEY"))
            .json(json!({ "maxTotalHits": 2000 }))
            .send()
            .await?
            .ensure_successful()?;
            eventually((json!(1003), Some(1)), async || Ok(page(last).await)).await?;
            assert_eq!(
                page("/api/articles/one?q=archive&page=1001").await,
                (json!(1001), Some(1))
            );
            Ok(())
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "requires LARAVEL_TEST_TYPESENSE_URL and LARAVEL_TEST_TYPESENSE_KEY pointing to a Typesense server"]
    async fn typesense() {
        let directory = crate::support::TempDir::new("search-live-typesense");
        let engine = typesense_engine(None);
        let app = live_app(&directory, engine, &prefix()).await;
        cleaning(&app, &["Article", "Ticket"], async {
            exercise(&app, true).await?;
            tickets(&app).await?;
            // Running it again on a collection that exists changes nothing...
            app.command("search:index Article").await.assert_successful();
            Ok(())
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "requires LARAVEL_TEST_TURBOPUFFER_KEY for a Turbopuffer account in gcp-us-central1; run with --nocapture to log the namespace"]
    async fn turbopuffer() {
        let directory = crate::support::TempDir::new("search-live-turbopuffer");
        let engine = turbopuffer_engine(None);
        let prefix = prefix();
        let _logged = Deleted::created(format!("{prefix}articles"));
        let _tickets = Deleted::created(format!("{prefix}tickets"));
        let app = live_app(&directory, engine, &prefix).await;
        cleaning(&app, &["Article", "Ticket"], async {
            exercise(&app, false).await?;
            tickets(&app).await
        })
        .await;
    }

    fn names<const N: usize>(titles: [&str; N]) -> Vec<String> {
        titles.into_iter().map(Into::into).collect()
    }

    async fn memo_titles(query: search::Query<Memo>) -> laravel::Result<Vec<String>> {
        Ok(query.get().await?.into_iter().map(|memo| memo.title).collect())
    }

    /// Search the memos by meaning on `engine`, after syncing them from PostgreSQL with the
    /// embeddings of their keywords. `pasta` embeds as `[1, 0, 0, 1]`, so the carbonara's
    /// similarity is 1, the spaghetti's 0.71, Japan's 0.22, and the cake's 0.17.
    #[cfg(feature = "database-postgres")]
    async fn search_memos_by_meaning(engine: EngineConfig, database: &str, prefix: &str) {
        let connection = crate::support::fresh_database(&var("LARAVEL_TEST_POSTGRES_URL"), database)
            .await
            .unwrap();
        let search = SearchConfig {
            engine,
            prefix: prefix.to_owned(),
            ..SearchConfig::default()
        };
        let app = app_on(connection, search).await;
        cleaning(&app, &["Memo"], async {
            app.command("search:index Memo").await.assert_successful();
            crate::search_semantic::seed_memos().await?;

            // Without `min_similarity`, each engine ranks every memo by similarity...
            let pasta = || Memo::search("pasta");
            eventually(
                names([
                    "How I make carbonara",
                    "Spaghetti for dessert",
                    "Packing for Japan",
                    "Chocolate cake",
                ]),
                async || memo_titles(pasta().semantic()).await,
            )
            .await?;
            eventually(names(["Spaghetti for dessert", "Chocolate cake"]), async || {
                memo_titles(pasta().semantic().filter(Memo::category.eq("dessert"))).await
            })
            .await?;
            // The spaghetti's text says pasta, and the carbonara means it most, so they lead each...
            // engine's merge, in the engine's own order...
            let mut found = memo_titles(pasta().hybrid()).await?;
            eprintln!("the hybrid search for pasta found {found:?}");
            found.truncate(2);
            found.sort();
            assert_eq!(found, ["How I make carbonara", "Spaghetti for dessert"]);
            let page = app.get("/api/memos?q=pasta&page=2").await.assert_ok().json();
            assert_eq!(
                (page["total"].clone(), page["data"][0]["title"].clone()),
                (json!(4), json!("Spaghetti for dessert"))
            );

            // The twin embeds as the spaghetti does, `[2, 2, 0, 1]`, so the two tie in the engine's...
            // own order...
            create!(Memo {
                title: "Spaghetti dessert again",
                body: "Pasta with chocolate.",
                category: "dessert",
                views: 0
            })
            .await?;
            eventually(
                names([
                    "How I make carbonara",
                    "Spaghetti dessert again",
                    "Spaghetti for dessert",
                ]),
                async || {
                    let mut found = memo_titles(pasta().semantic().limit(3)).await?;
                    found[1..].sort();
                    Ok(found)
                },
            )
            .await?;

            // The carbonara means pasta most, until its text is blanked. It then has no embedding,...
            // and a search without terms still lists it. Meilisearch and Turbopuffer rank it last...
            // by meaning, and Typesense leaves it out...
            let mut carbonara = Memo::query()
                .filter(Memo::title.eq("How I make carbonara"))
                .first()
                .await?
                .expect("the carbonara exists");
            update!(carbonara { title: " ", body: "" }).await?;
            let blank = carbonara.id;
            eventually(true, async || {
                let found = Memo::search("pasta").semantic().keys().await?;
                eprintln!("the semantic search for pasta found {found:?} after blanking {blank}");
                Ok(!found[..found.len().saturating_sub(1)].contains(&blank))
            })
            .await?;
            assert!(Memo::search("").keys().await?.contains(&blank));

            Ok(())
        })
        .await;
    }

    /// Search dishes, whose document holds the author's name and whose model holds the
    /// embedding of the document's text, by their authors on `engine`.
    #[cfg(feature = "database-postgres")]
    async fn search_dishes_by_their_authors(engine: EngineConfig, database: &str, prefix: &str) {
        use super::meaning::{dish_titles, seed_dishes};

        let connection = crate::support::fresh_database(&var("LARAVEL_TEST_POSTGRES_URL"), database)
            .await
            .unwrap();
        let search = SearchConfig {
            engine,
            prefix: prefix.to_owned(),
            ..SearchConfig::default()
        };
        let app = app_on(connection, search).await;
        cleaning(&app, &["Dish"], async {
            app.command("search:index Dish").await.assert_successful();
            seed_dishes().await?;

            eventually(names(["Sunday lunch"]), async || {
                dish_titles(Dish::search("pasta grannies").semantic().limit(1)).await
            })
            .await?;
            eventually(names(["Sunday baking"]), async || {
                dish_titles(Dish::search("sunday").filter(col("author").eq("Sweet Tooth Bakery"))).await
            })
            .await?;
            eventually(names(["Sunday lunch"]), async || {
                dish_titles(Dish::search("grannies")).await
            })
            .await?;
            Ok(())
        })
        .await;
    }

    /// Write four articles, three of them about carbonara. None of them says pasta.
    async fn write_carbonara_articles() -> laravel::Result<()> {
        for (title, body, published, rank) in [
            ("Hello World", "A first post.", true, 1),
            ("Carbonara at home", "Guanciale, eggs, and pecorino.", true, 2),
            ("Weeknight dinners", "Carbonara takes fifteen minutes.", true, 3),
            ("Draft about carbonara", "Unfinished.", false, 4),
        ] {
            create!(Article {
                title,
                body,
                published,
                rank
            })
            .await?;
        }
        Ok(())
    }

    /// Search articles by meaning with the engine's own embedding model, after `prepare` sets
    /// up anything the engine needs beyond `search:index`. None of the articles says pasta, and
    /// the two about cooking carbonara mean it.
    async fn search_articles_natively(engine: EngineConfig, prefix: &str, prepare: impl AsyncFnOnce(&Application)) {
        let directory = crate::support::TempDir::new("search-live-native");
        let app = live_app(&directory, engine, prefix).await;
        cleaning(&app, &["Article"], async {
            app.command("search:index Article").await.assert_successful();
            prepare(&app).await;
            write_carbonara_articles().await?;

            eventually((4, names(["Carbonara at home", "Weeknight dinners"])), async || {
                let mut found = Article::search("pasta recipes")
                    .semantic()
                    .get()
                    .await?
                    .into_iter()
                    .map(|article| article.title)
                    .collect::<Vec<_>>();
                eprintln!("the semantic search for pasta recipes found {found:?}");
                let count = found.len();
                found.truncate(2);
                found.sort();
                Ok((count, found))
            })
            .await?;
            // Hello World neither says carbonara nor means it, so it comes last. Each engine merges...
            // the two rankings itself, so the order of the other three is its own...
            let found = Article::search("carbonara").hybrid().get().await?;
            eprintln!("the hybrid search for carbonara found {:?}", titles(&found));
            let mut found = titles(&found);
            assert_eq!(found.pop(), Some("Hello World"));
            found.sort_unstable();
            assert_eq!(
                found,
                ["Carbonara at home", "Draft about carbonara", "Weeknight dinners"]
            );
            Ok(())
        })
        .await;
    }

    #[tokio::test]
    #[cfg(feature = "database-postgres")]
    #[ignore = "requires LARAVEL_TEST_POSTGRES_URL with pgvector, and LARAVEL_TEST_MEILISEARCH_URL and LARAVEL_TEST_MEILISEARCH_KEY pointing to a Meilisearch server"]
    async fn meilisearch_searches_by_meaning() {
        search_memos_by_meaning(meilisearch_engine(None), "search_live_meilisearch_meaning", &prefix()).await;
    }

    #[tokio::test]
    #[cfg(feature = "database-postgres")]
    #[ignore = "requires LARAVEL_TEST_POSTGRES_URL with pgvector, and LARAVEL_TEST_TYPESENSE_URL and LARAVEL_TEST_TYPESENSE_KEY pointing to a Typesense server"]
    async fn typesense_searches_by_meaning() {
        search_memos_by_meaning(typesense_engine(None), "search_live_typesense_meaning", &prefix()).await;
    }

    #[tokio::test]
    #[cfg(feature = "database-postgres")]
    #[ignore = "requires LARAVEL_TEST_POSTGRES_URL with pgvector, and LARAVEL_TEST_TURBOPUFFER_KEY for a Turbopuffer account in gcp-us-central1; run with --nocapture to log the namespace"]
    async fn turbopuffer_searches_by_meaning() {
        let prefix = prefix();
        let _logged = Deleted::created(format!("{prefix}memos"));
        search_memos_by_meaning(turbopuffer_engine(None), "search_live_turbopuffer_meaning", &prefix).await;
    }

    #[tokio::test]
    #[cfg(feature = "database-postgres")]
    #[ignore = "requires LARAVEL_TEST_POSTGRES_URL with pgvector, and LARAVEL_TEST_MEILISEARCH_URL and LARAVEL_TEST_MEILISEARCH_KEY pointing to a Meilisearch server"]
    async fn meilisearch_searches_a_document_with_an_embedding() {
        search_dishes_by_their_authors(meilisearch_engine(None), "search_live_meilisearch_dishes", &prefix()).await;
    }

    #[tokio::test]
    #[cfg(feature = "database-postgres")]
    #[ignore = "requires LARAVEL_TEST_POSTGRES_URL with pgvector, and LARAVEL_TEST_TYPESENSE_URL and LARAVEL_TEST_TYPESENSE_KEY pointing to a Typesense server"]
    async fn typesense_searches_a_document_with_an_embedding() {
        search_dishes_by_their_authors(typesense_engine(None), "search_live_typesense_dishes", &prefix()).await;
    }

    #[tokio::test]
    #[cfg(feature = "database-postgres")]
    #[ignore = "requires LARAVEL_TEST_POSTGRES_URL with pgvector, and LARAVEL_TEST_TURBOPUFFER_KEY for a Turbopuffer account in gcp-us-central1; run with --nocapture to log the namespace"]
    async fn turbopuffer_searches_a_document_with_an_embedding() {
        let prefix = prefix();
        let _logged = Deleted::created(format!("{prefix}dishes"));
        search_dishes_by_their_authors(turbopuffer_engine(None), "search_live_turbopuffer_dishes", &prefix).await;
    }

    /// Meilisearch embeds with a Hugging Face model in its own process, from the `laravel`
    /// embedder that `search:index` sets up from the configuration, with no settings of the
    /// application's own.
    #[tokio::test]
    #[ignore = "requires LARAVEL_TEST_MEILISEARCH_URL and LARAVEL_TEST_MEILISEARCH_KEY pointing to a Meilisearch server that can download BAAI/bge-small-en-v1.5"]
    async fn meilisearch_embeds_natively() {
        let engine = meilisearch_engine(Some(MeilisearchEmbedder::HuggingFace {
            model: "BAAI/bge-small-en-v1.5".into(),
        }));
        search_articles_natively(engine, &prefix(), async |app: &Application| {
            // The embedder is already set up, so Meilisearch doesn't embed the index again...
            app.command("search:index Article")
                .await
                .assert_successful()
                .assert_error_output_contains("synced.");
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "requires LARAVEL_TEST_TYPESENSE_URL and LARAVEL_TEST_TYPESENSE_KEY pointing to a Typesense server that can download ts/all-MiniLM-L12-v2"]
    async fn typesense_embeds_natively() {
        search_articles_natively(
            typesense_engine(Some("ts/all-MiniLM-L12-v2")),
            &prefix(),
            async |_: &Application| {},
        )
        .await;
    }

    /// Typesense embeds with OpenAI's `text-embedding-3-small`, with the API key that
    /// `search:index` gives it. The model ranks the three carbonara articles above the other four
    /// by meaning, in an order of its own.
    #[tokio::test]
    #[ignore = "requires LARAVEL_TEST_TYPESENSE_URL and LARAVEL_TEST_TYPESENSE_KEY pointing to a Typesense server, and LARAVEL_TEST_OPENAI_KEY for an OpenAI account"]
    async fn typesense_embeds_with_a_hosted_model() {
        let EngineConfig::Typesense(settings) = typesense_engine(Some("openai/text-embedding-3-small")) else {
            unreachable!()
        };
        let engine = EngineConfig::Typesense(TypesenseEngine {
            embedding_api_key: Some(var("LARAVEL_TEST_OPENAI_KEY")),
            ..settings
        });
        let directory = crate::support::TempDir::new("search-live-hosted");
        let app = live_app(&directory, engine, &prefix()).await;
        cleaning(&app, &["Article"], async {
            app.command("search:index Article").await.assert_successful();
            write_carbonara_articles().await?;
            app.command("search:import Article").await.assert_successful();
            // Running it again on a collection that exists changes nothing...
            app.command("search:index Article").await.assert_successful();

            let found = Article::search("pasta recipes").semantic().get().await?;
            eprintln!("the semantic search for pasta recipes found {:?}", titles(&found));
            let mut found = titles(&found);
            found.truncate(3);
            found.sort_unstable();
            assert_eq!(
                found,
                ["Carbonara at home", "Draft about carbonara", "Weeknight dinners"]
            );
            assert!(Article::search("pasta recipes").get().await?.is_empty());
            Ok(())
        })
        .await;
    }

    /// Turbopuffer's `nvidia/nemotron-3-embed-8b` bills about $0.01 for each million tokens, far
    /// less than a cent for the four short articles.
    #[tokio::test]
    #[ignore = "requires LARAVEL_TEST_TURBOPUFFER_KEY for a Turbopuffer account in gcp-us-central1; run with --nocapture to log the namespace"]
    async fn turbopuffer_embeds_natively() {
        let prefix = prefix();
        let _logged = Deleted::created(format!("{prefix}articles"));
        search_articles_natively(
            turbopuffer_engine(Some("nvidia/nemotron-3-embed-8b")),
            &prefix,
            async |_: &Application| {},
        )
        .await;
    }

    /// Logs the one namespace a Turbopuffer test creates, so every run can be audited, and logs
    /// it again when dropped. The test deletes the namespace before it reports a failure, so the
    /// guard logs the deletion after either outcome.
    struct Deleted(String);

    impl Deleted {
        fn created(namespace: String) -> Self {
            eprintln!("turbopuffer namespace created: {namespace}");
            Self(namespace)
        }
    }

    impl Drop for Deleted {
        fn drop(&mut self) {
            eprintln!("turbopuffer namespace deleted: {}", self.0);
        }
    }
}
