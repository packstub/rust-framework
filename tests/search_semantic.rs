use std::sync::{Arc, Mutex, PoisonError};

use laravel::config::database::ConnectionConfig;
use laravel::config::search::{EngineConfig, Search as SearchConfig};
use laravel::db::{self, Driver, Vector, col, values};
use laravel::http::{Json, Request};
use laravel::model::{create, model, update};
use laravel::search::{self, Searchable};
use laravel::testing::prelude::*;

use crate::search::SearchTerms;

#[model(searchable(embedding(dimensions = 4)))]
pub struct Memo {
    pub id: i64,
    #[search]
    pub title: String,
    #[search]
    pub body: String,
    #[search(filterable, sortable)]
    pub category: String,
    pub views: i64,
}

impl Searchable for Memo {}

/// A memo that embeds its own text, and syncs only when its title changes.
#[model(table = "memos", searchable(index = "titled_memos", embedding(dimensions = 4)))]
pub struct TitledMemo {
    pub id: i64,
    #[search]
    pub title: String,
    pub body: String,
    pub category: String,
    pub views: i64,
}

impl Searchable for TitledMemo {
    fn embedding_input(&self) -> Option<String> {
        Some(format!("{}: {}", self.title, self.body))
    }

    fn needs_reindex(&self, changes: &laravel::model::Changes<Self>) -> bool {
        changes.has(TitledMemo::title)
    }
}

#[model(searchable)]
pub struct Plain {
    pub id: i64,
    #[search]
    pub title: String,
}

impl Searchable for Plain {}

/// The texts of each call to the embedder, in order.
type Batches = Arc<Mutex<Vec<Vec<String>>>>;

fn taken(batches: &Batches) -> Vec<Vec<String>> {
    std::mem::take(&mut *batches.lock().unwrap_or_else(PoisonError::into_inner))
}

fn sizes(batches: &Batches) -> Vec<usize> {
    taken(batches).iter().map(Vec::len).collect()
}

/// An embedding of four dimensions that counts topic words: pasta, dessert, and travel, plus 1 in
/// the last dimension so that no embedding is all zeros.
pub(crate) fn keywords(text: &str) -> Vector {
    let mut vector = vec![0.0, 0.0, 0.0, 1.0];
    for word in text.to_lowercase().split(|letter: char| !letter.is_alphabetic()) {
        match word {
            "pasta" | "carbonara" | "spaghetti" => vector[0] += 1.0,
            "dessert" | "cake" | "chocolate" | "sweet" => vector[1] += 1.0,
            "trip" | "travel" | "flight" | "japan" => vector[2] += 1.0,
            _ => {}
        }
    }
    vector.into()
}

fn app(connection: ConnectionConfig, embedder: bool) -> (Application, Batches) {
    app_on(connection, embedder, EngineConfig::Database)
}

fn app_on(connection: ConnectionConfig, embedder: bool, engine: EngineConfig) -> (Application, Batches) {
    let batches = Batches::default();
    let recorded = Arc::clone(&batches);
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(move |config, _| {
            config.database.default = "app".into();
            config.database.add_connection("app", connection);
            config.set(SearchConfig {
                engine,
                ..SearchConfig::default()
            });
        })
        .with_services(move |app| {
            if embedder {
                let recorded = Arc::clone(&recorded);
                app.search().embed_with(move |texts: Vec<String>| {
                    let recorded = Arc::clone(&recorded);
                    async move {
                        let vectors = texts.iter().map(|text| keywords(text)).collect();
                        recorded.lock().unwrap_or_else(PoisonError::into_inner).push(texts);
                        Ok(vectors)
                    }
                });
            }
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/memos/semantic", |request: Request| async move {
                    let SearchTerms { q: terms } = request.query().await?;
                    Ok::<_, laravel::Error>(Json(Memo::search(terms).semantic().paginate(1).await?))
                });
                route.get("/memos/hybrid", |request: Request| async move {
                    let SearchTerms { q: terms } = request.query().await?;
                    Ok::<_, laravel::Error>(Json(Memo::search(terms).hybrid().paginate(1).await?))
                });
                route.get("/memos/hybrid/simple", |request: Request| async move {
                    let SearchTerms { q: terms } = request.query().await?;
                    Ok::<_, laravel::Error>(Json(Memo::search(terms).hybrid().simple_paginate(1).await?))
                });
            });
        })
        .create();

    (app, batches)
}

pub(crate) async fn create_tables() -> laravel::Result<()> {
    let connection = db::default_connection()?;
    if connection.driver() == Driver::Postgres {
        connection.schema().ensure_vector_extension().await?;
    }
    let vectors = matches!(connection.driver(), Driver::Postgres | Driver::MariaDb);
    connection
        .schema()
        .create("memos", |table| {
            table.id();
            table.string("title");
            table.text("body");
            table.string("category");
            table.big_integer("views").default(0);
            if vectors {
                table.vector("embedding", 4).nullable();
            } else {
                table.text("embedding").nullable();
            }
        })
        .await?;
    connection
        .schema()
        .create("plains", |table| {
            table.id();
            table.string("title");
        })
        .await
}

/// | Memo | Title | Body | Category | Embedding |
/// | --- | --- | --- | --- | --- |
/// | 1 | How I make carbonara | Guanciale and eggs. | dinner | `[1, 0, 0, 1]` |
/// | 2 | Chocolate cake | A sweet dessert. | dessert | `[0, 4, 0, 1]` |
/// | 3 | Spaghetti for dessert | Pasta with chocolate. | dessert | `[2, 2, 0, 1]` |
/// | 4 | Packing for Japan | A trip by flight. | travel | `[0, 0, 3, 1]` |
///
/// `pasta` embeds as `[1, 0, 0, 1]`, so its similarity is 1 to the carbonara, 0.71 to the
/// spaghetti, 0.22 to Japan, and 0.17 to the cake.
async fn seed() -> laravel::Result<Vec<Memo>> {
    create_tables().await?;
    seed_memos().await
}

pub(crate) async fn seed_memos() -> laravel::Result<Vec<Memo>> {
    let mut notes = Vec::new();
    for (title, body, category) in [
        ("How I make carbonara", "Guanciale and eggs.", "dinner"),
        ("Chocolate cake", "A sweet dessert.", "dessert"),
        ("Spaghetti for dessert", "Pasta with chocolate.", "dessert"),
        ("Packing for Japan", "A trip by flight.", "travel"),
    ] {
        notes.push(
            create!(Memo {
                title,
                body,
                category,
                views: 0,
            })
            .await?,
        );
    }

    Ok(notes)
}

fn titles(notes: &[Memo]) -> Vec<&str> {
    notes.iter().map(|note| note.title.as_str()).collect()
}

async fn stored(id: i64) -> laravel::Result<Option<Vector>> {
    db::table("memos").filter(col("id").eq(id)).value("embedding").await
}

async fn semantic_and_hybrid_searches_rank_by_meaning(app: Application, batches: Batches) -> laravel::Result<()> {
    let notes = app.scope(seed).await?;
    assert_eq!(sizes(&batches), [1, 1, 1, 1], "each create embeds its note's text");

    app.scope(async || {
        assert_eq!(stored(notes[2].id).await?, Some(vec![2.0, 2.0, 0.0, 1.0].into()));

        let search =
            async |query: laravel::search::Query<Memo>| Ok::<_, laravel::Error>(titles(&query.get().await?).join(", "));
        assert_eq!(
            search(Memo::search("pasta").semantic()).await?,
            "How I make carbonara, Spaghetti for dessert"
        );
        assert_eq!(
            search(Memo::search("pasta").semantic().min_similarity(0.8)).await?,
            "How I make carbonara"
        );
        assert_eq!(
            search(Memo::search("pasta").semantic().min_similarity(0.2)).await?,
            "How I make carbonara, Spaghetti for dessert, Packing for Japan"
        );
        assert_eq!(
            search(Memo::search("pasta").semantic().filter(Memo::category.eq("dessert"))).await?,
            "Spaghetti for dessert"
        );
        assert_eq!(
            search(Memo::search("pasta").semantic().limit(1)).await?,
            "How I make carbonara"
        );
        assert_eq!(
            search(
                Memo::search("pasta")
                    .semantic()
                    .when(true, |search| search.min_similarity(0.8))
            )
            .await?,
            "How I make carbonara"
        );

        // The text matches only the spaghetti's body, and both rankings place it...
        assert_eq!(
            search(Memo::search("pasta").hybrid()).await?,
            "Spaghetti for dessert, How I make carbonara"
        );
        // Each is first in one ranking and second in the other, so the newest key wins the tie. The...
        // carbonara is only 0.5 similar to `dessert`, so it comes last...
        assert_eq!(
            search(Memo::search("dessert").hybrid()).await?,
            "Spaghetti for dessert, Chocolate cake, How I make carbonara"
        );
        assert_eq!(
            search(Memo::search("dessert").hybrid().weights(1.0, 2.0)).await?,
            "Chocolate cake, Spaghetti for dessert, How I make carbonara"
        );
        assert_eq!(
            search(
                Memo::search("dessert")
                    .hybrid()
                    .when_some(Some(2.0), |search, semantic| search.weights(1.0, semantic))
            )
            .await?,
            "Chocolate cake, Spaghetti for dessert, How I make carbonara"
        );
        assert_eq!(
            search(Memo::search("dessert").hybrid().weights(2.0, 1.0)).await?,
            "Spaghetti for dessert, Chocolate cake, How I make carbonara"
        );
        assert_eq!(
            search(Memo::search("pasta").hybrid().limit(1)).await?,
            "Spaghetti for dessert"
        );
        assert_eq!(Memo::search("pasta").hybrid().keys().await?, [notes[2].id, notes[0].id]);
        assert_eq!(
            Memo::search("pasta").semantic().first().await?.map(|note| note.title),
            Some("How I make carbonara".to_owned())
        );
        assert_eq!(sizes(&batches), [1; 14], "each search embeds its terms");

        Ok::<_, laravel::Error>(())
    })
    .await?;

    let page = app.get("/memos/semantic?q=pasta&page=2").await.assert_ok().json();
    assert_eq!(
        (page["total"].clone(), page["data"][0]["title"].clone()),
        (json!(2), json!("Spaghetti for dessert"))
    );
    let page = app.get("/memos/hybrid?q=pasta&page=2").await.assert_ok().json();
    assert_eq!(
        (page["total"].clone(), page["data"][0]["title"].clone()),
        (json!(2), json!("How I make carbonara"))
    );
    assert_eq!(page["prev_page_url"], "http://localhost/memos/hybrid?q=pasta&page=1");
    for past in ["/memos/hybrid?q=pasta&page=3", "/memos/hybrid?q=pasta&page=11"] {
        let page = app.get(past).await.assert_ok().json();
        assert_eq!(
            (page["total"].clone(), page["data"].clone()),
            (json!(2), json!([])),
            "{past}"
        );
    }
    let page = app.get("/memos/hybrid/simple?q=pasta").await.assert_ok().json();
    assert_eq!(page["data"][0]["title"], "Spaghetti for dessert");
    assert_eq!(
        page["next_page_url"],
        "http://localhost/memos/hybrid/simple?q=pasta&page=2"
    );
    taken(&batches);

    app.scope(async || {
        let mut carbonara = notes[0].clone();
        update!(carbonara { views: 5 }).await?;
        assert!(
            taken(&batches).is_empty(),
            "an update of an unmarked column embeds nothing"
        );
        update!(carbonara {
            title: "Chocolate carbonara"
        })
        .await?;
        assert_eq!(taken(&batches), [["Chocolate carbonara\n\nGuanciale and eggs."]]);
        assert_eq!(stored(carbonara.id).await?, Some(vec![1.0, 1.0, 0.0, 1.0].into()));

        // Blank text asks the embedder for nothing, and clears the stored embedding, so a...
        // semantic search no longer finds the memo...
        update!(carbonara { title: " ", body: "" }).await?;
        assert!(taken(&batches).is_empty());
        assert_eq!(stored(carbonara.id).await?, None);

        // A muted write keeps the stored embedding; `search::sync` embeds the rows it's given...
        let mut cake = notes[1].clone();
        search::without_syncing(async || update!(cake { title: "Travel cake" }).await).await?;
        assert_eq!(stored(cake.id).await?, Some(vec![0.0, 4.0, 0.0, 1.0].into()));
        search::sync(Memo::query().filter(Memo::id.is_in([notes[1].id, notes[3].id]))).await?;
        assert_eq!(sizes(&batches), [2]);
        assert_eq!(stored(cake.id).await?, Some(vec![0.0, 3.0, 1.0, 1.0].into()));

        let rows: Vec<_> = (0..150)
            .map(|number| values! { title: format!("Imported {number}"), body: "pasta", category: "dinner" })
            .collect();
        db::table("memos").insert(rows).await?;

        Ok::<_, laravel::Error>(())
    })
    .await?;

    // An import embeds every row again, except the carbonara, whose text is blank...
    app.command("search:import Memo")
        .await
        .assert_successful()
        .assert_error_output_contains("154 `Memo` rows embedded.");
    assert_eq!(sizes(&batches), [100, 53]);
    app.scope(async || {
        assert_eq!(
            Memo::search("spaghetti").semantic().keys().await?.len(),
            151,
            "the imported rows and the spaghetti match pasta, and the blank carbonara has no embedding"
        );

        assert_eq!(taken(&batches), [["spaghetti"]], "the search embeds its terms");

        // `needs_reindex` decides which updates sync, even when `embedding_input` returns `Some`...
        let mut titled = TitledMemo::find(notes[3].id).await?.expect("the memo exists");
        update!(titled {
            body: "A trip by train."
        })
        .await?;
        assert!(taken(&batches).is_empty(), "an update of the body alone embeds nothing");
        update!(titled {
            title: "Packing for Kyoto"
        })
        .await?;
        assert_eq!(taken(&batches), [["Packing for Kyoto: A trip by train."]]);
        Ok::<_, laravel::Error>(())
    })
    .await
}

macro_rules! on_vector_databases {
    ($($scenario:ident => $database:literal,)*) => {
        #[cfg(feature = "database-postgres")]
        mod postgres {
            $(
                #[tokio::test]
                #[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database with the pgvector extension available"]
                async fn $scenario() -> laravel::Result<()> {
                    let url = std::env::var("LARAVEL_TEST_POSTGRES_URL")?;
                    let (app, batches) = super::app(crate::support::fresh_database(&url, $database).await?, true);
                    super::$scenario(app, batches).await
                }
            )*
        }

        #[cfg(feature = "database-mysql")]
        mod mariadb {
            $(
                #[tokio::test]
                #[ignore = "requires LARAVEL_TEST_MARIADB_URL pointing to a disposable MariaDB 11.7 or later database"]
                async fn $scenario() -> laravel::Result<()> {
                    let url = std::env::var("LARAVEL_TEST_MARIADB_URL")?;
                    let (app, batches) = super::app(crate::support::fresh_database(&url, $database).await?, true);
                    super::$scenario(app, batches).await
                }
            )*
        }
    };
}

fn sqlite() -> ConnectionConfig {
    let mut connection = ConnectionConfig::new("sqlite::memory:");
    connection.max_connections = 1;
    connection
}

on_vector_databases! {
    semantic_and_hybrid_searches_rank_by_meaning => "laravel_search_semantic",
}

#[tokio::test]
async fn semantic_searches_name_what_stops_them() -> laravel::Result<()> {
    let (app, _batches) = app(sqlite(), true);
    app.scope(async || {
        create_tables().await?;
        let error = async |result: laravel::Result<Vec<Memo>>| result.unwrap_err().to_string();

        assert!(
            error(Memo::search(" ").hybrid().get().await)
                .await
                .starts_with("a hybrid search of `Memo` compares the meaning of its terms, and they're empty")
        );
        assert_eq!(
            error(
                Memo::search("pasta")
                    .order_by(Memo::category.asc())
                    .semantic()
                    .get()
                    .await
            )
            .await,
            "a semantic search of `Memo` ranks its matches by similarity, so it can't also order them by \
             `category`; remove `order_by`, `latest`, or `oldest`, or search with text alone"
        );
        assert_eq!(
            error(Memo::search("pasta").semantic().min_similarity(1.5).get().await).await,
            "`min_similarity` takes a cosine similarity from 0 to 1, but the search of `Memo` passed 1.5"
        );
        assert_eq!(
            error(Memo::search("pasta").min_similarity(0.7).get().await).await,
            "`min_similarity` sets the least similarity of a semantic or hybrid search, but the search of `Memo` \
             is a text search; call `semantic` or `hybrid`, or remove `min_similarity`"
        );
        assert_eq!(
            error(Memo::search("pasta").semantic().weights(1.0, 2.0).get().await).await,
            "`weights` weighs a hybrid search's text and semantic rankings, but the search of `Memo` is a semantic \
             search; call `hybrid`, or remove `weights`"
        );
        assert_eq!(
            error(Memo::search("pasta").hybrid().weights(0.0, 1.0).get().await).await,
            "`weights` takes positive weights, but the search of `Memo` passed 0 and 1"
        );
        assert_eq!(
            error(Memo::search("pasta").hybrid().get().await).await,
            "the `database` engine runs a hybrid search of `Memo` on PostgreSQL with pgvector and on MariaDB 11.7 \
             or later, but the database is SQLite; use one of them, or set `SEARCH_ENGINE` to an engine that keeps \
             an index"
        );
        assert_eq!(
            Plain::search("pasta").semantic().get().await.unwrap_err().to_string(),
            "a semantic search of `Plain` compares embeddings, but `Plain` declares none; declare them with \
             `#[model(searchable(embedding(dimensions = 1536)))]`, add an `embedding` vector column to its table, \
             and register an embedder with `app.search().embed_with(..)`, or search with Meilisearch, Typesense, \
             or Turbopuffer and set its embedding variable, so the engine embeds the documents itself"
        );

        Ok(())
    })
    .await
}

/// The `discard` engine keeps and finds nothing, so a sync, an import, and a semantic search never
/// call the embedder, and tests of a model that declares embeddings don't reach the embedding
/// provider.
#[tokio::test]
async fn the_discard_engine_never_calls_the_embedder() -> laravel::Result<()> {
    let (app, batches) = app_on(sqlite(), true, EngineConfig::Discard);
    app.scope(async || {
        let mut memo = seed().await?.remove(0);
        update!(memo {
            title: "Pasta carbonara"
        })
        .await?;
        assert_eq!(stored(memo.id).await?, None);
        assert!(Memo::search("pasta").semantic().get().await?.is_empty());
        assert!(Memo::search("pasta").hybrid().get().await?.is_empty());
        Ok::<_, laravel::Error>(())
    })
    .await?;
    app.command("search:import Memo --fresh")
        .await
        .assert_successful()
        .assert_error_output_contains("The `discard` engine keeps no indexes, so there's nothing to do.");
    assert!(taken(&batches).is_empty());

    Ok(())
}

#[cfg(not(feature = "ai"))]
#[tokio::test]
async fn embedding_needs_an_embedder() -> laravel::Result<()> {
    let (app, _batches) = app(sqlite(), false);
    app.scope(async || {
        create_tables().await?;
        let note = search::without_syncing(async || {
            create!(Memo {
                title: "Pasta",
                body: "",
                category: "dinner",
                views: 0,
            })
            .await
        })
        .await?;

        assert_eq!(
            search::sync(&note).await.unwrap_err().to_string(),
            "a sync of `Memo` needs embeddings, and the application has no embedder; enable the `ai` feature on \
             `laravel-rust` or register one with `app.search().embed_with(..)`"
        );

        Ok(())
    })
    .await
}

#[cfg(feature = "ai")]
#[tokio::test]
async fn embedding_falls_back_to_ai_sdk_with_model_dimensions() -> laravel::Result<()> {
    let (app, _batches) = app(sqlite(), false);
    app.scope(async || {
        create_tables().await?;
        let fake = laravel::ai::fake_embeddings();
        let note = search::without_syncing(async || {
            create!(Memo {
                title: "Pasta",
                body: "Carbonara",
                category: "dinner",
                views: 0,
            })
            .await
        })
        .await?;

        let err = search::sync(&note).await.unwrap_err();
        assert!(
            err.to_string().contains("vectors run only on PostgreSQL"),
            "unexpected error: {err}"
        );

        fake.assert_generated(|req| {
            req.contains("Pasta") && req.dimensions == Some(4) && req.purpose == laravel::ai::EmbeddingPurpose::Document
        });
        fake.assert_generated_times(1);

        Ok(())
    })
    .await
}

#[tokio::test]
async fn an_embedder_returns_one_embedding_of_the_declared_dimensions_for_each_text() -> laravel::Result<()> {
    for (embeddings, message) in [
        (
            vec![],
            "the embedder returned 0 embeddings for 1 texts of `Memo`; return one embedding for each text, in order",
        ),
        (
            vec![Vector::from(vec![1.0, 0.0, 0.0])],
            "the embedder returned an embedding of 3 dimensions for `Memo`, which declares \
             `embedding(dimensions = 4)`; declare the dimensions your embedding model returns",
        ),
    ] {
        let app = Application::configure()
            .for_testing(env!("CARGO_MANIFEST_DIR"))
            .with_config(move |config, _| {
                config.database.default = "app".into();
                config.database.add_connection("app", sqlite());
            })
            .with_services(move |app| {
                app.search()
                    .embed_with(move |_texts: Vec<String>| std::future::ready(Ok(embeddings.clone())));
            })
            .create();
        app.scope(async || {
            create_tables().await?;
            let note = search::without_syncing(async || {
                create!(Memo {
                    title: "Pasta",
                    body: "",
                    category: "dinner",
                    views: 0,
                })
                .await
            })
            .await?;
            assert_eq!(search::sync(&note).await.unwrap_err().to_string(), message);
            Ok::<_, laravel::Error>(())
        })
        .await?;
    }

    Ok(())
}
