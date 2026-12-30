use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::support::on_each_database;
use laravel::config::database::ConnectionConfig;
use laravel::config::search::{EngineConfig, Search as SearchConfig};
use laravel::db::{self, Builder, Driver};
use laravel::foundation::ApplicationBuilder;
use laravel::http::{Json, Request};
use laravel::model::{self, BelongsTo, Fill, create, model, update};
use laravel::search::{self, Document, Engine, Hits, Index, Search, Searchable};
use laravel::testing::prelude::*;
use serde_json::Value;

#[model]
pub struct Author {
    pub id: i64,
    pub name: String,
}

#[model(searchable)]
pub struct Post {
    pub id: i64,
    pub author_id: i64,
    #[search(weight = 3)]
    pub title: String,
    #[search(full_text)]
    pub body: String,
    #[search(prefix)]
    pub slug: String,
    #[search(filterable)]
    pub published: bool,
    #[search(filterable, sortable)]
    pub rank: i64,
    pub views: i64,
    pub archived: bool,
    #[belongs_to]
    pub author: BelongsTo<Author>,
}

impl Searchable for Post {
    fn indexed(query: Builder<Self>) -> Builder<Self> {
        query.filter(Post::archived.eq(false))
    }
}

#[model(searchable)]
pub struct Headline {
    pub id: i64,
    #[search]
    pub title: String,
    pub rank: i64,
}

impl Searchable for Headline {
    fn indexed(query: Builder<Self>) -> Builder<Self> {
        query.latest(Headline::rank)
    }
}

/// The search terms a test route reads from its query string.
#[laravel::query]
pub(crate) struct SearchTerms {
    #[default]
    pub(crate) q: String,
}

fn app(connection: ConnectionConfig) -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(move |config, _| {
            config.database.default = "app".into();
            config.database.add_connection("app", connection);
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/posts", |request: Request| async move {
                    let SearchTerms { q: terms } = request.query().await?;
                    let posts = Post::search(terms).order_by(Post::rank.asc()).paginate(2).await?;
                    Ok::<_, laravel::Error>(Json(posts))
                });
                route.get("/posts/simple", |request: Request| async move {
                    let SearchTerms { q: terms } = request.query().await?;
                    let posts = Post::search(terms)
                        .order_by(Post::rank.asc())
                        .simple_paginate(2)
                        .await?;
                    Ok::<_, laravel::Error>(Json(posts))
                });
            });
        })
        .create()
}

/// An engine that keeps each index's documents in memory, by key, so a test reads what each sync
/// sent. Its searches find nothing.
#[derive(Clone, Default)]
pub struct Memory(Arc<Mutex<BTreeMap<String, BTreeMap<i64, Value>>>>);

impl Memory {
    fn indexes(&self) -> MutexGuard<'_, BTreeMap<String, BTreeMap<i64, Value>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The documents of index `name`, by key.
    pub fn documents(&self, name: &str) -> Vec<Value> {
        self.indexes()
            .get(name)
            .map(|index| index.values().cloned().collect())
            .unwrap_or_default()
    }

    /// The keys of index `name`'s documents, in order.
    pub fn keys(&self, name: &str) -> Vec<i64> {
        self.indexes()
            .get(name)
            .map(|index| index.keys().copied().collect())
            .unwrap_or_default()
    }
}

impl Engine for Memory {
    async fn upsert(&self, index: &Index, documents: &[Document]) -> laravel::Result<()> {
        let mut indexes = self.indexes();
        let stored = indexes.entry(index.name.clone()).or_default();
        for document in documents {
            let mut fields = document.fields.clone();
            fields.insert(index.key.to_owned(), document.key.clone());
            stored.insert(document.key.as_i64().expect("an integer key"), Value::Object(fields));
        }
        Ok(())
    }

    async fn delete(&self, index: &Index, keys: &[Value]) -> laravel::Result<()> {
        if let Some(stored) = self.indexes().get_mut(&index.name) {
            for key in keys {
                stored.remove(&key.as_i64().expect("an integer key"));
            }
        }
        Ok(())
    }

    async fn search(&self, _index: &Index, _search: &Search) -> laravel::Result<Hits> {
        Ok(Hits::new(Vec::new(), 0))
    }

    async fn flush(&self, index: &Index) -> laravel::Result<()> {
        self.indexes().remove(&index.name);
        Ok(())
    }

    async fn sync_index(&self, _index: &Index) -> laravel::Result<()> {
        Ok(())
    }

    async fn delete_index(&self, name: &str) -> laravel::Result<bool> {
        Ok(self.indexes().remove(name).is_some())
    }
}

/// `builder` with `search` on the `memory` engine, whose documents `app.resolve::<Memory>()`
/// returns.
pub fn with_memory(builder: ApplicationBuilder, search: SearchConfig) -> ApplicationBuilder {
    let memory = Memory::default();
    builder
        .with_config(move |config, _| {
            config.set(SearchConfig {
                engine: EngineConfig::custom("memory").into(),
                ..search
            });
        })
        .with_services(move |app| {
            app.instance(memory.clone());
            app.search().extend("memory", move |_app, _definition| {
                let engine = memory.clone();
                async move { Ok(engine) }
            });
        })
}

async fn create_tables() -> laravel::Result<()> {
    let connection = db::default_connection()?;
    let driver = connection.driver();
    connection
        .schema()
        .create("authors", |table| {
            table.id();
            table.string("name");
        })
        .await?;
    connection
        .schema()
        .create("posts", |table| {
            table.id();
            table.big_integer("author_id");
            table.string("title");
            table.text("body");
            table.string("slug");
            table.boolean("published");
            table.big_integer("rank");
            table.big_integer("views");
            table.boolean("archived");
            if driver != Driver::Sqlite {
                table.full_text(["body"]);
            }
        })
        .await
}

/// | Post | Title | Body | Slug | Published | Rank | Archived |
/// | --- | --- | --- | --- | --- | --- | --- |
/// | 1 | Rust for web developers | Ownership and borrowing | rust-web | yes | 30 | no |
/// | 2 | Go concurrency | Channels compared with rust futures | go-channels | yes | 10 | no |
/// | 3 | Shipping on Fridays | Deploys and releases | rustic-cabin | yes | 20 | no |
/// | 4 | Weekend notes | Nothing much happened | trusty-tools | yes | 40 | no |
/// | 5 | Rust archive | Old rust posts | rust-archive | yes | 50 | yes |
/// | 6 | Rust drafts | Unfinished ideas | rust-drafts | no | 5 | no |
///
/// Searching `rust` finds 1 by its title, 2 by its body, 3 by its slug's prefix, and 6 by its
/// title. It skips 4, whose slug only contains `rust`, and 5, which `indexed` leaves out.
async fn seed() -> laravel::Result<()> {
    create_tables().await?;
    create!(Author { name: "Taylor" }).await?;
    search::without_syncing(async || {
        for (title, body, slug, published, rank, archived) in [
            (
                "Rust for web developers",
                "Ownership and borrowing",
                "rust-web",
                true,
                30,
                false,
            ),
            (
                "Go concurrency",
                "Channels compared with rust futures",
                "go-channels",
                true,
                10,
                false,
            ),
            (
                "Shipping on Fridays",
                "Deploys and releases",
                "rustic-cabin",
                true,
                20,
                false,
            ),
            (
                "Weekend notes",
                "Nothing much happened",
                "trusty-tools",
                true,
                40,
                false,
            ),
            ("Rust archive", "Old rust posts", "rust-archive", true, 50, true),
            ("Rust drafts", "Unfinished ideas", "rust-drafts", false, 5, false),
        ] {
            create!(Post {
                author_id: 1,
                title,
                body,
                slug,
                published,
                rank,
                views: 0,
                archived,
            })
            .await?;
        }
        Ok(())
    })
    .await
}

#[derive(Fill)]
#[fills(Post)]
pub struct NewPost {
    pub author_id: i64,
    pub title: String,
    pub body: String,
    pub slug: String,
    pub published: bool,
    pub rank: i64,
    pub views: i64,
    pub archived: bool,
}

fn new_post(title: &str) -> NewPost {
    NewPost {
        author_id: 1,
        title: title.into(),
        body: "Notes".into(),
        slug: "notes".into(),
        published: true,
        rank: 1,
        views: 0,
        archived: false,
    }
}

fn sorted(mut keys: Vec<i64>) -> Vec<i64> {
    keys.sort_unstable();
    keys
}

fn titles(posts: &[Post]) -> Vec<&str> {
    posts.iter().map(|post| post.title.as_str()).collect()
}

async fn a_search_matches_text_prefixes_and_full_text(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        seed().await?;

        assert_eq!(sorted(Post::search("rust").keys().await?), [1, 2, 3, 6]);
        assert_eq!(sorted(Post::search("  RUST ").keys().await?), [1, 2, 3, 6]);
        assert_eq!(Post::search("100%").keys().await?, Vec::<i64>::new());

        let ranked = Post::search("rust").order_by(Post::rank.asc()).get().await?;
        assert_eq!(
            titles(&ranked),
            [
                "Rust drafts",
                "Go concurrency",
                "Shipping on Fridays",
                "Rust for web developers"
            ]
        );

        // Without an order, PostgreSQL and MySQL put the full-text match first, and every...
        // database puts the newest keys first after that. SQLite matches `full_text` fields with...
        // `like`, so it has no relevance to order by...
        let relevant = Post::search("rust").keys().await?;
        if db::default_connection()?.driver() == Driver::Sqlite {
            assert_eq!(relevant, [6, 3, 2, 1]);
        } else {
            assert_eq!(relevant, [2, 6, 3, 1]);
        }

        Ok(())
    })
    .await
}

async fn a_search_applies_the_model_querys_filters_and_orders(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        seed().await?;

        let published = Post::search("rust")
            .filter(Post::published.eq(true))
            .latest(Post::rank)
            .get()
            .await?;
        assert_eq!(
            titles(&published),
            ["Rust for web developers", "Shipping on Fridays", "Go concurrency"]
        );

        let narrowed = Post::search("rust")
            .filter(Post::rank.ge(20))
            .filter(Post::id.is_not_in([1]))
            .oldest(Post::rank)
            .keys()
            .await?;
        assert_eq!(narrowed, [3]);

        let first = Post::search("rust")
            .with(Post::author)
            .filter(Post::published.eq(true))
            .order_by(Post::rank.desc())
            .first()
            .await?
            .expect("a published post matches");
        assert_eq!((first.id, first.author.name.as_str()), (1, "Taylor"));

        let limited = Post::search("rust").order_by(Post::rank.asc()).limit(2).keys().await?;
        assert_eq!(limited, [6, 2]);
        let published = Post::published.eq(true);
        assert_eq!(
            Post::search("rust")
                .when(false, |search| search.filter(published.clone()))
                .oldest(Post::rank)
                .keys()
                .await?,
            [6, 2, 3, 1]
        );
        assert_eq!(
            Post::search("rust")
                .when(true, |search| search.filter(published))
                .oldest(Post::rank)
                .keys()
                .await?,
            [2, 3, 1]
        );
        let rank: Option<i64> = None;
        assert_eq!(
            Post::search("rust")
                .when_some(rank, |search, rank| search.filter(Post::rank.eq(rank)))
                .keys()
                .await?
                .len(),
            4
        );
        assert_eq!(
            Post::search("rust")
                .when_some(Some(20), |search, rank| search.filter(Post::rank.eq(rank)))
                .keys()
                .await?,
            [3]
        );

        // The key orders a search without a `sort` mark...
        assert_eq!(
            Post::search("rust").order_by(Post::id.desc()).keys().await?,
            [6, 3, 2, 1]
        );
        assert!(Post::search("kotlin").first().await?.is_none());

        Ok(())
    })
    .await
}

async fn a_search_rejects_what_only_sql_can_run(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        seed().await?;
        let error = async |search: laravel::search::Query<Post>| search.get().await.unwrap_err().to_string();

        assert_eq!(
            error(Post::search("rust").filter(Post::views.gt(1))).await,
            "a search of `Post` can't filter on `views`, which isn't marked `#[search(filterable)]`; add `filterable` \
             to the `#[search(..)]` of `Post`'s `views` field"
        );
        assert_eq!(
            error(Post::search("rust").order_by(Post::title.asc())).await,
            "a search of `Post` can't order by `title`, which isn't marked `#[search(sortable)]`; add `sortable` to \
             the `#[search(..)]` of `Post`'s `title` field"
        );
        let combined = "a search of `Post` filters on one field per `filter`, with `eq`, `ne`, `lt`, `le`, `gt`, \
                        `ge`, `is_in`, or `is_not_in` and a value; call `filter` once for each condition, put a \
                        condition that only SQL can run, such as `like`, a relationship's `has`, or `db::raw!`, in \
                        `indexed`, or, on Meilisearch, Typesense, or Turbopuffer, pass the engine's own filter to \
                        `options`";
        for condition in [
            Post::published.eq(true) | Post::rank.lt(10),
            !Post::rank.lt(10),
            Post::rank.between(10, 20),
            Post::slug.like("rust%"),
            db::Condition::from(db::raw!("views > 1")),
            db::exists(Author::query()),
        ] {
            assert_eq!(error(Post::search("rust").filter(condition)).await, combined);
        }
        assert_eq!(
            error(Post::search("rust").order_by(db::raw!("rank * 2").desc())).await,
            "a search of `Post` can't order by an expression; order by a field marked `#[search(sortable)]`"
        );
        // The database runs no request, so an engine's own filter would silently drop...
        assert_eq!(
            error(Post::search("rust").options(json!({ "filter": "rank = 1" }))).await,
            "the `database` engine runs a search of `Post` as a query, so it has no request for `options`; use \
             `filter` and `limit`, or set `SEARCH_ENGINE` to an engine that keeps an index"
        );

        Ok(())
    })
    .await
}

async fn search_pages_keep_the_query_string(app: Application) -> laravel::Result<()> {
    app.scope(seed).await?;

    let page = app.get("/posts?q=rust&sort=rank&page=2").await.assert_ok().json();
    assert_eq!(page["total"], 4);
    assert_eq!(page["current_page"], 2);
    assert_eq!(page["data"][0]["title"], "Shipping on Fridays");
    assert_eq!(page["data"][1]["title"], "Rust for web developers");
    assert_eq!(page["prev_page_url"], "http://localhost/posts?q=rust&sort=rank&page=1");
    assert_eq!(page["next_page_url"], Value::Null);

    let page = app.get("/posts/simple?q=rust&sort=rank").await.assert_ok().json();
    assert_eq!(page["data"][0]["title"], "Rust drafts");
    assert_eq!(
        page["next_page_url"],
        "http://localhost/posts/simple?q=rust&sort=rank&page=2"
    );

    let past = app.get("/posts?q=rust&page=9").await.assert_ok().json();
    assert_eq!((past["total"].clone(), past["data"].clone()), (json!(4), json!([])));

    // Blank terms match every indexed row, so the archived post stays out...
    let all = app.get("/posts?q=").await.assert_ok().json();
    assert_eq!(all["total"], 5);
    assert_eq!(all["data"][0]["title"], "Rust drafts");
    assert_eq!(all["data"][1]["title"], "Go concurrency");
    let published = app
        .scope(async || Post::search(" ").filter(Post::published.eq(true)).keys().await)
        .await?;
    assert_eq!(published, [4, 3, 2, 1]);

    Ok(())
}

/// A model with only a `full_text` column, which PostgreSQL already indexes without a `UNION`.
#[model(table = "posts", searchable(index = "body_only_posts"))]
pub struct BodyOnlyPost {
    pub id: i64,
    #[search(full_text)]
    pub body: String,
}

impl Searchable for BodyOnlyPost {}

async fn a_mixed_search_uses_the_postgres_full_text_index(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        seed().await?;

        let driver = db::default_connection()?.driver();
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = Arc::clone(&captured);
        db::listen(move |info| {
            log.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(info.sql.clone());
        });

        let mixed = Post::search("rust").filter(Post::published.eq(true)).keys().await?;
        assert_eq!(mixed.len(), 3);
        let mixed_sql = captured
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop()
            .expect("the mixed search ran a query");

        let _ = BodyOnlyPost::search("rust").keys().await?;
        let full_text_only_sql = captured
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop()
            .expect("the full-text-only search ran a query");

        if driver != Driver::Postgres {
            assert!(
                !mixed_sql.contains(" union "),
                "{driver:?} should keep a plain OR without a union:\n{mixed_sql}"
            );
            return Ok(());
        }

        // PostgreSQL unions the filtered like and full-text keys so both branches keep the...
        // outer filter and `indexed` scope while using the full-text GIN index...
        let (likes_branch, full_text_branch) = mixed_sql
            .split_once(" union ")
            .expect("PostgreSQL mixed search should union the like and full-text keys");
        for branch in [likes_branch, full_text_branch] {
            assert!(
                branch.contains(r#""posts"."published""#),
                "filter missing from branch:\n{mixed_sql}"
            );
            assert!(
                branch.contains(r#""posts"."archived""#),
                "indexed scope missing from branch:\n{mixed_sql}"
            );
        }
        assert!(
            !full_text_only_sql.contains(" union "),
            "a full-text-only model needs no union:\n{full_text_only_sql}"
        );

        let plan = db::transaction(async |tx| {
            tx.query("set local enable_seqscan = off").statement().await?;
            let lines: Vec<String> = tx
                .query(db::AssertSqlSafe(format!("explain {mixed_sql}")))
                .bind(false)
                .bind(false)
                .bind(true)
                .bind("%rust%")
                .bind("rust%")
                .bind(false)
                .bind(true)
                .bind("rust")
                .bind("rust")
                .select_as()
                .await?;
            Ok(lines.join("\n"))
        })
        .await?;
        assert!(
            plan.contains("posts_body_fulltext"),
            "the search didn't use posts_body_fulltext:\n{mixed_sql}\n{plan}"
        );

        Ok(())
    })
    .await
}

on_each_database! {
    a_search_matches_text_prefixes_and_full_text => "laravel_search_text",
    a_search_applies_the_model_querys_filters_and_orders => "laravel_search_filters",
    a_search_rejects_what_only_sql_can_run => "laravel_search_rules",
    search_pages_keep_the_query_string => "laravel_search_pages",
    a_mixed_search_uses_the_postgres_full_text_index => "laravel_search_index",
}

/// The scenarios that read what each sync sends, on the `memory` engine.
mod synced {
    use super::*;

    fn app(connection: ConnectionConfig) -> Application {
        let builder = Application::configure()
            .for_testing(env!("CARGO_MANIFEST_DIR"))
            .with_config(move |config, _| {
                config.database.default = "app".into();
                config.database.add_connection("app", connection);
            });
        with_memory(builder, SearchConfig::default()).create()
    }

    async fn writes_sync_the_index_through_indexed(app: Application) -> laravel::Result<()> {
        app.scope(async || {
            create_tables().await?;
            create!(Author { name: "Taylor" }).await?;
            let index = laravel::resolve::<Memory>().await?;
            let indexed = |post: &Post| index.keys("posts").contains(&post.id);

            let mut tips = create!(Post {
                ..new_post("Rust tips")
            })
            .await?;
            assert!(indexed(&tips));
            assert_eq!(
                index.documents("posts"),
                [json!({
                    "id": tips.id,
                    "title": "Rust tips",
                    "body": "Notes",
                    "slug": "notes",
                    "published": true,
                    "rank": 1,
                })]
            );

            let mut quiet = search::without_syncing(async || create!(Post { ..new_post("Quiet") }).await).await?;
            assert!(!indexed(&quiet));
            // `indexed` filters the rows, so an update of an unmarked column, `views`, syncs too...
            update!(quiet { views: 7 }).await?;
            assert!(indexed(&quiet));

            // `indexed` filters on `archived`, so archiving takes the post out of the index...
            update!(tips { archived: true }).await?;
            assert!(!indexed(&tips));
            model::without_events(async { update!(tips { archived: false }).await }).await?;
            assert!(!indexed(&tips));
            search::sync(Post::query()).await?;
            assert!(indexed(&tips));

            let rolled_back: laravel::Result<()> = db::transaction(async |_| {
                create!(Post {
                    ..new_post("Rolled back")
                })
                .await?;
                Err(laravel::abort_with(409, "Roll back"))
            })
            .await;
            assert!(rolled_back.is_err());
            assert_eq!(index.documents("posts").len(), 2);

            let deleted = quiet.clone();
            quiet.delete().await?;
            assert!(!indexed(&deleted));
            search::sync(vec![tips.clone(), deleted]).await?;
            assert_eq!(index.documents("posts").len(), 1);

            // A bulk delete skips model events, and a query finds only the rows left, so the posts...
            // loaded before the delete tell `sync` which documents to remove...
            let doomed = Post::query().filter(Post::id.eq(tips.id));
            let gone = doomed.get().await?;
            doomed.delete().await?;
            assert!(indexed(&tips));
            search::sync(&gone).await?;
            assert!(!indexed(&tips));
            assert!(index.documents("posts").is_empty());

            // A write in a transaction syncs after the commit, which `without_syncing` still mutes,...
            // whether it wraps the transaction or the transaction wraps it, as in a seeder...
            let around = search::without_syncing(async || {
                db::transaction(async |_| create!(Post { ..new_post("Seeded") }).await).await
            })
            .await?;
            let inside = db::transaction(async |_| {
                search::without_syncing(async || create!(Post { ..new_post("Seeded") }).await).await
            })
            .await?;
            assert!(!indexed(&around));
            assert!(!indexed(&inside));
            let committed = db::transaction(async |_| {
                create!(Post {
                    ..new_post("Committed")
                })
                .await
            })
            .await?;
            assert!(indexed(&committed));

            Ok(())
        })
        .await
    }

    async fn import_and_flush_fill_and_empty_the_index(app: Application) -> laravel::Result<()> {
        app.scope(seed).await?;
        let index = app.resolve::<Memory>().await;

        app.command("search:import Post")
            .await
            .assert_successful()
            .assert_error_output_contains("5 `Post` rows imported into index `posts`.");
        assert_eq!(index.keys("posts"), [1, 2, 3, 4, 6]);

        app.command("search:flush posts")
            .await
            .assert_successful()
            .assert_error_output_contains("Index `posts` flushed.");
        assert!(index.keys("posts").is_empty());

        for command in ["search:import Comment", "search:index Comment", "search:flush Comment"] {
            app.command(command)
                .await
                .assert_failed()
                .assert_error_output_contains("no searchable model is called `Comment`; the searchable models are `");
        }

        Ok(())
    }

    async fn import_reads_every_row_when_indexed_orders_them(app: Application) -> laravel::Result<()> {
        app.scope(async || {
            db::default_connection()?
                .schema()
                .create("headlines", |table| {
                    table.id();
                    table.string("title");
                    table.big_integer("rank");
                })
                .await?;
            search::without_syncing(async || {
                for rank in 1..=1200 {
                    create!(Headline {
                        title: format!("Headline {rank}"),
                        rank,
                    })
                    .await?;
                }
                Ok::<_, laravel::Error>(())
            })
            .await
        })
        .await?;

        app.command("search:import Headline").await.assert_successful();
        assert_eq!(app.resolve::<Memory>().await.keys("headlines").len(), 1200);

        Ok(())
    }

    on_each_database! {
        writes_sync_the_index_through_indexed => "laravel_search_sync",
        import_and_flush_fill_and_empty_the_index => "laravel_search_import",
        import_reads_every_row_when_indexed_orders_them => "laravel_search_import_ordered",
    }
}

#[tokio::test]
async fn the_database_engine_has_no_index_to_import() {
    let mut connection = ConnectionConfig::new("sqlite::memory:");
    connection.max_connections = 1;
    let app = app(connection);
    app.scope(seed).await.unwrap();

    // The guide's step after renaming an index runs in every environment, so a deploy script...
    // with `search:delete-index old_posts` doesn't fail where the `database` engine keeps no...
    // indexes...
    for command in [
        "search:import Post",
        "search:flush Post",
        "search:delete-index Post",
        "search:delete-index old_posts",
    ] {
        app.command(command)
            .await
            .assert_successful()
            .assert_error_output_contains("The `database` engine keeps no indexes, so there's nothing to do.");
    }
    app.command("search:index")
        .await
        .assert_successful()
        .assert_error_output_contains("The `database` engine keeps no indexes, so there's nothing to do.");
    app.command("search:index Nope")
        .await
        .assert_failed()
        .assert_error_output_contains("no searchable model is called `Nope`; the searchable models are `");
}

mod queued {
    use std::time::Duration;

    use laravel::config::Env;
    use laravel::config::search::{EngineConfig, MeilisearchEngine, Search};
    use laravel::http::client;
    use laravel::testing::TestCommandResult;
    use laravel::time::{Timestamp, ToSpan};

    use super::*;
    use crate::support::queue::{create_failed_table, create_table};

    async fn application(directory: &crate::support::TempDir, prefix: &'static str) -> Application {
        application_with(
            directory,
            Search {
                prefix: prefix.into(),
                ..Search::default()
            },
        )
        .await
    }

    async fn application_with(directory: &crate::support::TempDir, search: Search) -> Application {
        let url = format!("sqlite://{}?mode=rwc", directory.join("search.sqlite").display());
        let builder = Application::configure()
            .replace_env(Env::default())
            .with_config(move |config, _| {
                config.queue.default = "database".into();
                config.database.default = "primary".into();
                config.database.add_connection("primary", ConnectionConfig::new(url));
            });
        let search = Search { queue: true, ..search };
        let app = match search.engine {
            EngineConfig::Database => with_memory(builder, search),
            _ => builder.with_config(move |config, _| {
                config.set(search);
            }),
        }
        .create();
        app.scope(async || {
            let connection = db::default_connection()?;
            connection.query(create_table(connection.driver())).statement().await?;
            connection
                .query(create_failed_table(connection.driver()))
                .statement()
                .await?;
            create_tables().await?;
            create!(Author { name: "Taylor" }).await.map(drop)
        })
        .await
        .unwrap();
        app.travel_to(Timestamp::from_second(1_800_000_000).unwrap());

        app
    }

    async fn work(app: &Application) -> TestCommandResult {
        tokio::time::timeout(Duration::from_secs(30), app.command("queue:work --stop-when-empty"))
            .await
            .expect("the worker should stop once no job is available")
    }

    async fn queued_jobs(app: &Application) -> u64 {
        app.scope(async || db::table("jobs").count().await).await.unwrap()
    }

    #[tokio::test]
    async fn queued_syncs_wait_for_more_writes_of_the_row_then_sync_once() {
        let directory = crate::support::TempDir::new("search-queued-sync");
        let app = application(&directory, "").await;
        let index = app.resolve::<Memory>().await;

        let post = app
            .scope(async || {
                let mut post = create!(Post {
                    ..new_post("Rust tips")
                })
                .await?;
                update!(post { title: "Rust tricks" }).await?;
                Ok::<_, laravel::Error>(post)
            })
            .await
            .unwrap();
        assert!(!index.keys("posts").contains(&post.id));
        assert_eq!(queued_jobs(&app).await, 2);

        // Within `debounce_for`, the worker finds no job that's ready...
        work(&app).await.assert_successful();
        assert!(!index.keys("posts").contains(&post.id));

        app.travel(6.seconds());
        let result = work(&app).await;
        result.assert_successful();
        assert_eq!(
            result.error_output().matches(" debounced ").count(),
            1,
            "{}",
            result.error_output()
        );
        assert_eq!(index.documents("posts")[0]["title"], "Rust tricks");
        assert_eq!(queued_jobs(&app).await, 0);

        // A bulk sync dispatches a chunk that runs without waiting...
        app.scope(async || {
            Post::query().update().archived(true).await?;
            search::sync(Post::query()).await
        })
        .await
        .unwrap();
        work(&app).await.assert_successful();
        assert!(index.keys("posts").is_empty());
    }

    /// A queued sync that fails for good names its row in the failed job, as an inline sync's
    /// report does, and a bulk sync names its first keys, so you know which rows to sync again.
    #[tokio::test]
    async fn a_failed_queued_sync_names_its_row() {
        let directory = crate::support::TempDir::new("search-queued-failure");
        let engine = EngineConfig::Meilisearch(MeilisearchEngine {
            host: "http://meili.test".into(),
            key: None,
            embedder: None,
        });
        let search = Search {
            engine,
            ..Search::default()
        };
        let app = application_with(&directory, search).await;
        let _http = app
            .scope(async || client::fake().with("*", 503).prevent_stray_requests())
            .await;
        let post = app
            .scope(async || {
                create!(Post {
                    ..new_post("Rust tips")
                })
                .await
            })
            .await
            .unwrap();
        let fail_for_good = async || {
            for _ in 0..12 {
                work(&app).await.assert_successful();
                app.travel(31.seconds());
            }
        };

        app.travel(6.seconds());
        fail_for_good().await;
        app.scope(async || {
            search::without_syncing(async || {
                for title in ["Rust traits", "Rust macros", "Rust async"] {
                    create!(Post { ..new_post(title) }).await?;
                }
                Ok(())
            })
            .await?;
            search::sync(Post::query()).await
        })
        .await
        .unwrap();
        fail_for_good().await;
        let errors = app
            .scope(async || db::table("failed_jobs").order_by("id").pluck::<String>("error").await)
            .await
            .unwrap();
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(
            errors[0].starts_with(&format!("syncing `Post` {}: ", post.id)),
            "{errors:?}"
        );
        assert!(
            errors[1].starts_with("syncing 4 `Post` rows, with the keys 1, 2, 3, and 1 more: "),
            "{errors:?}"
        );
        assert_eq!(queued_jobs(&app).await, 0);
    }

    /// The lock is held for several releases, as a slow engine write of the same row might hold
    /// it, and the sync still runs once the lock frees. The lock key and the debounce
    /// ID carry `SEARCH_PREFIX`, so the job waits on `staging_posts`, not `posts`.
    #[tokio::test]
    async fn a_queued_sync_waits_as_long_as_another_sync_of_the_row_holds_its_lock() {
        let directory = crate::support::TempDir::new("search-queued-lock");
        let app = application(&directory, "staging_").await;
        let index = app.resolve::<Memory>().await;
        let (post, lock) = app
            .scope(async || {
                let post = create!(Post {
                    ..new_post("Rust tips")
                })
                .await?;
                let lock = laravel::cache::lock(&format!("laravel:search:staging_posts:{}", post.id), 10.minutes())?;
                assert!(lock.acquire().await?);
                Ok::<_, laravel::Error>((post, lock))
            })
            .await
            .unwrap();

        app.travel(6.seconds());
        for _ in 0..5 {
            work(&app).await.assert_successful();
            app.travel(2.seconds());
        }
        assert!(index.keys("staging_posts").is_empty());
        assert_eq!(
            queued_jobs(&app).await,
            1,
            "the sync keeps releasing itself back onto the queue"
        );

        app.scope(async || lock.release().await).await.unwrap();
        work(&app).await.assert_successful();
        assert_eq!(index.keys("staging_posts"), [post.id]);
        assert_eq!(queued_jobs(&app).await, 0);
    }
}
