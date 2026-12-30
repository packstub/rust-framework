//! Model queries in shapes that combine several queries, on each database.

use std::sync::{Arc, Mutex};

use crate::support::on_each_database;
use laravel::config::database::ConnectionConfig;
use laravel::db;
use laravel::model::{create, model};
use laravel::testing::prelude::*;

#[model]
pub struct Song {
    pub id: i64,
    pub title: String,
    pub plays: i64,
}

fn app(connection: ConnectionConfig) -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(move |config, _| {
            config.database.default = "app".into();
            config.database.add_connection("app", connection);
        })
        .create()
}

async fn create_songs() -> laravel::Result<Vec<i64>> {
    db::default_connection()?
        .schema()
        .create("songs", |table| {
            table.id();
            table.string("title");
            table.big_integer("plays");
        })
        .await?;
    let mut ids = Vec::new();
    for (title, plays) in [("One", 5), ("Two", 50), ("Three", 0), ("Four", 70)] {
        ids.push(create!(Song { title, plays }).await?.id);
    }

    Ok(ids)
}

async fn typed_columns_compare_with_subqueries(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        create_songs().await?;
        let titles = |condition| Song::query().filter(condition).order_by(Song::id).pluck(Song::title);

        let quiet = db::table("songs").filter(db::col("plays").lt(10)).select(["id"]);
        assert_eq!(titles(Song::id.is_in(quiet)).await?, ["One", "Three"]);
        let average = db::table("songs").select([db::col("plays").avg()]);
        assert_eq!(titles(Song::plays.gt(average)).await?, ["Two", "Four"]);
        let most = db::table("songs").select([db::col("plays").max()]);
        assert_eq!(titles(Song::plays.eq(most)).await?, ["Four"]);

        let quiet_models = Song::query().filter(Song::plays.lt(10)).select_column(Song::id);
        assert_eq!(titles(Song::id.is_in(quiet_models)).await?, ["One", "Three"]);
        let average_models = Song::query().select_column(Song::plays.avg());
        assert_eq!(titles(Song::plays.gt(average_models)).await?, ["Two", "Four"]);
        let most_models = Song::query().select_column(Song::plays.max());
        assert_eq!(titles(Song::plays.eq(most_models)).await?, ["Four"]);
        let least_models = Song::query().select_column(Song::plays.min());
        assert_eq!(titles(Song::plays.eq(least_models)).await?, ["Three"]);
        let quiet_sum = Song::query()
            .filter(Song::plays.lt(10))
            .select_column(Song::plays.sum());
        assert_eq!(titles(Song::plays.eq(quiet_sum)).await?, ["One"]);
        let song_count = Song::query().select_column(Song::id.count());
        assert_eq!(titles(Song::plays.lt(song_count)).await?, ["Three"]);
        let distinct_plays = Song::query().select_column(Song::plays.count_distinct());
        assert_eq!(titles(Song::plays.lt(distinct_plays)).await?, ["Three"]);

        Ok(())
    })
    .await
}

/// A union of model queries plucks from its combined rows, after its ordering, limit, and offset.
async fn unions_of_model_queries_pluck_typed_columns(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        let ids = create_songs().await?;
        let union = || {
            db::union([
                Song::query().filter(Song::plays.ge(50)),
                Song::query().filter(Song::title.eq("Three")),
            ])
        };

        let titles = union().order_by(Song::plays.desc()).pluck(Song::title).await?;
        assert_eq!(titles, ["Four", "Two", "Three"]);
        let plays = union().order_by(Song::id).offset(1).limit(1).pluck(Song::plays).await?;
        assert_eq!(plays, [0]);
        let first = union().order_by(Song::id.desc()).value(Song::id).await?;
        assert_eq!(first, Some(ids[3]));
        let repeated = db::union_all([
            Song::query().filter(Song::plays.eq(5)),
            Song::query().filter(Song::plays.lt(10)),
        ])
        .order_by(Song::id)
        .pluck(Song::title)
        .await?;
        assert_eq!(repeated, ["One", "One", "Three"], "union_all keeps duplicate rows");

        Ok(())
    })
    .await
}

/// The ordering of a union applies to its combined rows, where a typed column's table no longer exists.
async fn unions_of_model_queries_order_by_typed_columns(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        let ids = create_songs().await?;
        let union = db::union([
            Song::query().filter(Song::plays.ge(50)),
            Song::query().filter(Song::title.eq("Three")),
        ]);

        let songs = union.order_by(Song::id.desc()).get().await?;
        assert_eq!(
            songs.iter().map(|song| song.id).collect::<Vec<_>>(),
            [ids[3], ids[2], ids[1]]
        );

        let songs = db::union_all([
            Song::query().filter(Song::plays.eq(5)),
            Song::query().filter(Song::plays.eq(70)),
        ])
        .latest(Song::plays)
        .get()
        .await?;
        assert_eq!(
            songs.iter().map(|song| song.title.as_str()).collect::<Vec<_>>(),
            ["Four", "One"]
        );

        Ok(())
    })
    .await
}

#[model]
pub struct Album {
    pub id: i64,
    pub name: String,
}

/// PostgreSQL and MySQL reject `select *` from a grouped join, whose joined columns aren't grouped.
async fn grouped_model_queries_check_existence(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        let connection = db::default_connection()?;
        connection
            .schema()
            .create("albums", |table| {
                table.id();
                table.string("name");
            })
            .await?;
        connection
            .schema()
            .create("tracks", |table| {
                table.id();
                table.big_integer("album_id");
            })
            .await?;
        let red = create!(Album { name: "Red" }).await?;
        let blue = create!(Album { name: "Blue" }).await?;
        db::table("tracks")
            .insert([
                db::values! { album_id: red.id },
                db::values! { album_id: red.id },
                db::values! { album_id: blue.id },
            ])
            .await?;
        let with_tracks = |count: i64| {
            Album::query()
                .join("tracks", db::col("tracks.album_id").eq(db::col("albums.id")))
                .group_by([Album::id])
                .having(db::col("tracks.id").count().ge(count))
        };

        assert!(with_tracks(2).exists().await?);
        assert!(!with_tracks(3).exists().await?);
        assert_eq!(with_tracks(2).count().await?, 1);

        Ok(())
    })
    .await
}

#[model]
pub struct Release {
    pub id: i64,
    pub name: String,
    pub published_at: Option<String>,
    pub plays: i64,
}

impl Release {
    fn popular(query: db::Builder<Self>) -> db::Builder<Self> {
        query.filter(Self::plays.ge(50)).order_by(Self::plays.desc())
    }
}

async fn scopes_and_negated_column_helpers_filter_models_and_tables(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        let connection = db::default_connection()?;
        connection
            .schema()
            .create("releases", |table| {
                table.id();
                table.string("name");
                table.string("published_at").nullable();
                table.big_integer("plays");
            })
            .await?;

        let draft = create!(Release {
            name: "Draft",
            published_at: None::<String>,
            plays: 90,
        })
        .await?;
        let quiet = create!(Release {
            name: "Quiet",
            published_at: Some("2026-01-01".to_owned()),
            plays: 10,
        })
        .await?;
        let hit = create!(Release {
            name: "Hit",
            published_at: Some("2026-01-02".to_owned()),
            plays: 80,
        })
        .await?;
        let mega = create!(Release {
            name: "Mega",
            published_at: Some("2026-01-03".to_owned()),
            plays: 200,
        })
        .await?;

        let search = Some(String::from("i"));
        let matches = Release::query()
            .filter(Release::name.contains_if_some(&search))
            .filter(Release::plays.eq_if_some(Some(80)))
            .filter(Release::published_at.eq_if_some(None::<String>))
            .pluck(Release::name)
            .await?;
        assert_eq!(matches, ["Hit"]);

        let names: Vec<String> = Release::query()
            .filter(Release::published_at.is_not_null())
            .filter(Release::id.is_not_in([quiet.id, hit.id]))
            .scope(Release::popular)
            .get()
            .await?
            .into_iter()
            .map(|release| release.name)
            .collect();
        assert_eq!(names, ["Mega"]);

        let table_names: Vec<String> = db::table("releases")
            .scope(|query| query.filter(db::col("published_at").is_not_null()))
            .filter(db::col("id").is_not_in([draft.id, mega.id]))
            .order_by("id")
            .pluck("name")
            .await?;
        assert_eq!(table_names, ["Quiet", "Hit"]);

        Ok(())
    })
    .await
}

on_each_database! {
    typed_columns_compare_with_subqueries => "laravel_model_subqueries",
    unions_of_model_queries_pluck_typed_columns => "laravel_model_union_pluck",
    grouped_model_queries_check_existence => "laravel_model_grouped_exists",
    unions_of_model_queries_order_by_typed_columns => "laravel_model_union_orders",
    scopes_and_negated_column_helpers_filter_models_and_tables => "laravel_model_scopes",
    models_read_rows_after_a_column_is_added => "laravel_model_added_column",
}

/// A migration that adds a column while the application runs, as in a rolling deploy, doesn't
/// break the model queries the connection already prepared: a model selects its own columns, so
/// the prepared statements return the same columns as before.
async fn models_read_rows_after_a_column_is_added(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        let ids = create_songs().await?;
        let titles = || Song::query().order_by(Song::id).pluck(Song::title);
        assert_eq!(titles().await?, ["One", "Two", "Three", "Four"]);
        assert_eq!(Song::find(ids[1]).await?.map(|song| song.plays), Some(50));

        db::default_connection()?
            .schema()
            .alter("songs", |table| {
                table.string("genre").nullable();
            })
            .await?;

        assert_eq!(titles().await?, ["One", "Two", "Three", "Four"]);
        assert_eq!(Song::find(ids[1]).await?.map(|song| song.plays), Some(50));
        let song = create!(Song {
            title: "Five",
            plays: 1
        })
        .await?;
        assert_eq!(
            Song::find(song.id).await?.map(|song| song.title),
            Some("Five".to_owned())
        );

        Ok(())
    })
    .await
}

/// A `select *` that a PostgreSQL connection prepared before a column was added prepares again,
/// instead of failing with "cached plan must not change result type".
#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn tables_read_rows_after_a_column_is_added() -> laravel::Result<()> {
    #[derive(db::FromRow)]
    struct Track {
        title: String,
    }

    let url = std::env::var("LARAVEL_TEST_POSTGRES_URL")?;
    let mut connection = crate::support::fresh_database(&url, "laravel_table_added_column").await?;
    connection.max_connections = 1;
    app(connection)
        .scope(async || {
            create_songs().await?;
            let titles = async || -> laravel::Result<Vec<String>> {
                let tracks: Vec<Track> = db::table("songs")
                    .filter(db::col("plays").gt(0))
                    .order_by("id")
                    .get()
                    .await?;
                Ok(tracks.into_iter().map(|track| track.title).collect())
            };
            assert_eq!(titles().await?, ["One", "Two", "Four"]);

            db::default_connection()?
                .schema()
                .alter("songs", |table| {
                    table.string("genre").nullable();
                })
                .await?;

            assert_eq!(titles().await?, ["One", "Two", "Four"]);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn listeners_receive_the_line_that_ran_a_model_query() -> laravel::Result<()> {
    app(ConnectionConfig::new("sqlite::memory:"))
        .scope(async || {
            create_songs().await?;
            let locations = Arc::new(Mutex::new(Vec::new()));
            db::listen({
                let locations = Arc::clone(&locations);
                move |query| {
                    locations
                        .lock()
                        .unwrap()
                        .push((query.location.file(), query.location.line()));
                }
            });

            let first_line = line!() + 1;
            Song::query().get().await?;
            Song::query().first().await?;
            Song::query().find(1).await?;
            Song::query().filter(Song::title.eq("One")).sole().await?;

            let expected: Vec<_> = (first_line..first_line + 4).map(|line| (file!(), line)).collect();
            assert_eq!(*locations.lock().unwrap(), expected);
            Ok(())
        })
        .await
}
