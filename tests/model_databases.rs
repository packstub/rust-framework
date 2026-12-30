//! Model writes and relation loading on each database. Eager loading builds window functions,
//! joins, grouped counts, and correlated subqueries, whose SQL differs by database.

use crate::support::{on_each_database, statements};
use laravel::config::database::ConnectionConfig;
use laravel::db::{self, Json, col};
use laravel::model::{
    BelongsTo, BelongsToMany, HasMany, HasOne, ModelList, Relation, create, join_row, joined, model, row, update,
};
use laravel::numeric::Decimal;
use laravel::str::{Ulid, Uuid};
use laravel::testing::prelude::*;
use laravel::time::{RoundMode, Timestamp, TimestampRound, Unit};
use laravel::validation::{Sometimes, Valid};
use serde_json::json;

#[model]
pub struct Team {
    #[key]
    pub uuid: Uuid,
    pub name: String,
    #[has_many(foreign_key = "team_uuid", local_key = "uuid")]
    pub members: HasMany<Member>,
    #[has_one(foreign_key = "team_uuid", local_key = "uuid")]
    pub captain: HasOne<Option<Member>>,
    #[belongs_to_many(foreign_join_key = "team_uuid", related_join_key = "label_code")]
    pub labels: BelongsToMany<Label, Pin>,
}

#[join_row(table = "label_team")]
pub struct Pin {
    #[default]
    pub pinned: bool,
}

#[model]
pub struct Member {
    pub id: i64,
    pub team_uuid: Uuid,
    pub name: String,
    #[default]
    pub points: i64,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    #[belongs_to(foreign_key = "team_uuid")]
    pub team: BelongsTo<Team>,
    #[has_many]
    pub charges: HasMany<Charge>,
}

#[model]
pub struct Charge {
    pub id: i64,
    pub member_id: i64,
    pub amount: Decimal,
}

#[model]
pub struct Label {
    #[key]
    pub code: String,
    pub name: String,
}

#[model]
pub struct Counter {
    pub id: i32,
    pub name: String,
}

#[model]
pub struct Token {
    #[key]
    pub id: Ulid,
    pub name: String,
}

#[model]
pub struct Node {
    pub id: i64,
    pub parent_id: Option<i64>,
    pub name: String,
    #[belongs_to(foreign_key = "parent_id")]
    pub parent: BelongsTo<Option<Node>>,
    #[has_many(foreign_key = "parent_id")]
    pub children: HasMany<Node>,
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize, laravel::Enum)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    Urgent,
    High,
    Medium,
    Low,
}

#[model]
pub struct Ticket {
    pub id: i64,
    pub priority: Priority,
}

#[model]
pub struct Preference {
    pub id: i64,
    pub member_id: i64,
    pub options: Json<serde_json::Value>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

#[model]
pub struct Profile {
    pub id: i64,
    pub name: String,
    pub bio: Option<String>,
}

#[laravel::input(fills = Profile)]
#[validate(anyone)]
pub struct EditProfile {
    #[validate(required, max_length(20))]
    pub name: Sometimes<String>,
    #[validate(max_length(20))]
    pub bio: Sometimes<Option<String>>,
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
                route.post("/profiles", store_profile);
                route.patch("/profiles/{profile}", edit_profile);
            });
        })
        .create()
}

async fn store_profile(Valid(input): Valid<EditProfile>) -> laravel::Result<String> {
    let profile = Profile::create().fill(input).await?;

    Ok(profile.id.to_string())
}

async fn edit_profile(mut profile: Profile, Valid(input): Valid<EditProfile>) -> laravel::Result<&'static str> {
    update!(profile { ..input }).await?;

    Ok("saved")
}

async fn create_tables() -> laravel::Result<()> {
    let connection = db::default_connection()?;
    connection
        .schema()
        .create("teams", |table| {
            table.uuid("uuid").primary();
            table.string("name").unique();
        })
        .await?;
    connection
        .schema()
        .create("members", |table| {
            table.id();
            table.uuid("team_uuid");
            table.string("name");
            table.big_integer("points").default(0);
            table.timestamps();
        })
        .await?;
    connection
        .schema()
        .create("charges", |table| {
            table.id();
            table.big_integer("member_id");
            table.decimal("amount", 8, 2);
        })
        .await?;
    connection
        .schema()
        .create("labels", |table| {
            table.string("code").primary();
            table.string("name");
        })
        .await?;
    connection
        .schema()
        .create("label_team", |table| {
            table.uuid("team_uuid");
            table.string("label_code");
            table.boolean("pinned").default(false);
            table.unique(["team_uuid", "label_code"]);
        })
        .await?;
    connection
        .schema()
        .create("nodes", |table| {
            table.id();
            table.big_integer("parent_id").nullable();
            table.string("name");
        })
        .await?;
    connection
        .schema()
        .create("tickets", |table| {
            table.id();
            table.string("priority");
        })
        .await?;
    connection
        .schema()
        .create("preferences", |table| {
            table.id();
            table.big_integer("member_id");
            table.json("options");
            table.timestamps();
        })
        .await?;
    connection
        .schema()
        .create("profiles", |table| {
            table.id();
            table.string("name");
            table.string("bio").nullable();
        })
        .await?;

    Ok(())
}

#[model]
#[derive(PartialEq)]
pub struct Article {
    pub id: i64,
    pub title: String,
    pub published_at: Timestamp,
    pub archived_at: Option<Timestamp>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

fn at(time: &str) -> Timestamp {
    time.parse().unwrap()
}

/// Rows written at `laravel::now()` are found by a later `le(laravel::now())`, and the stored times
/// are the written ones truncated to the connection's precision, not rounded into the future.
async fn precision_contract(app: Application, precision: u8) -> laravel::Result<()> {
    let unit = match precision {
        0 => Unit::Second,
        _ => Unit::Microsecond,
    };
    let truncated = |time: &str| {
        at(time)
            .round(TimestampRound::new().smallest(unit).mode(RoundMode::Trunc))
            .unwrap()
    };

    app.scope(async || {
        db::default_connection()?
            .schema()
            .create("articles", |table| {
                table.id();
                table.string("title");
                table.timestamp("published_at");
                table.timestamp("archived_at").precision(6).nullable();
                table.timestamps();
            })
            .await?;

        app.travel_to(at("2026-11-21T10:00:00.7654329Z"));
        for number in 0..20 {
            create!(Article {
                title: format!("Article {number}"),
                published_at: laravel::now(),
                archived_at: None
            })
            .await?;
        }

        app.travel_to(at("2026-11-21T10:00:00.8Z"));
        let published = Article::query()
            .filter(Article::published_at.le(laravel::now()))
            .count()
            .await?;
        assert_eq!(published, 20);

        let mut article = Article::query().first().await?.unwrap();
        assert_eq!(article.published_at, truncated("2026-11-21T10:00:00.7654329Z"));
        assert_eq!(article.created_at, truncated("2026-11-21T10:00:00.7654329Z"));

        let exact = Article::query()
            .filter(Article::published_at.eq(at("2026-11-21T10:00:00.7654329Z")))
            .count()
            .await?;
        assert_eq!(exact, 20);

        app.travel_to(at("2026-11-21T11:30:00.2500009Z"));
        update!(article {
            archived_at: Some(laravel::now())
        })
        .await?;
        assert_eq!(article.updated_at, truncated("2026-11-21T11:30:00.2500009Z"));
        let fresh = article.fresh().await?.unwrap();
        assert_eq!(fresh.updated_at, article.updated_at);
        assert_eq!(fresh.archived_at, Some(truncated("2026-11-21T11:30:00.2500009Z")));

        Ok(())
    })
    .await
}

#[tokio::test]
async fn times_keep_the_connections_precision_on_sqlite() -> laravel::Result<()> {
    for precision in [0, 6] {
        let mut connection = ConnectionConfig::new("sqlite::memory:");
        connection.max_connections = 1;
        connection.time_precision = precision;

        precision_contract(app(connection), precision).await?;
    }

    Ok(())
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn times_keep_the_connections_precision_on_postgres() -> laravel::Result<()> {
    for precision in [0, 6] {
        let mut connection =
            crate::support::fresh_database(&std::env::var("LARAVEL_TEST_POSTGRES_URL")?, "laravel_precision").await?;
        connection.time_precision = precision;

        precision_contract(app(connection), precision).await?;
    }

    Ok(())
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable MySQL or MariaDB database"]
async fn times_keep_the_connections_precision_on_mysql() -> laravel::Result<()> {
    for precision in [0, 6] {
        let mut connection =
            crate::support::fresh_database(&crate::support::mysql_or_mariadb_url().await?, "laravel_precision").await?;
        connection.time_precision = precision;

        precision_contract(app(connection), precision).await?;
    }

    Ok(())
}

fn names<'a>(models: impl IntoIterator<Item = &'a Member>) -> Vec<&'a str> {
    models.into_iter().map(|member| member.name.as_str()).collect()
}

async fn models_write_and_load_relations(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        create_tables().await?;

        let red = create!(Team {
            name: "Red",
            members: [Member { name: "Ann" }, Member { name: "Bob" }, Member { name: "Cy" }],
        })
        .await?;
        let blue = create!(Team {
            name: "Blue",
            members: [Member { name: "Dee" }],
        })
        .await?;
        let rust = create!(Label {
            code: "rs",
            name: "Rust"
        })
        .await?;
        let php = create!(Label {
            code: "php",
            name: "PHP"
        })
        .await?;
        assert_eq!(
            (blue.name.as_str(), rust.code.as_str()),
            ("Blue", "rs"),
            "creates read generated and given keys back"
        );

        let linked = red.labels().sync([&rust, &php]).await?;
        assert_eq!(linked.attached, ["rs", "php"]);
        blue.labels().attach(&rust).await?;
        red.labels()
            .update_join_row(&rust, joined!(Pin { pinned: true }))
            .await?;

        let teams = Team::query()
            .with(Team::members.query(|members| members.order_by(Member::name.desc()).limit(2)))
            .with(Team::labels.query(|labels| labels.order_by(Label::name).limit(1)))
            .with(Team::captain)
            .with_count(Team::labels.query(|labels| labels.filter(col("label_team.pinned").eq(true))))
            .order_by(Team::name)
            .get()
            .await?;
        let loaded: Vec<(Vec<&str>, Vec<&str>, u64, bool)> = teams
            .iter()
            .map(|team| {
                (
                    names(&team.members),
                    team.labels.iter().map(|label| label.name.as_str()).collect(),
                    team.labels.count(),
                    team.captain.is_some(),
                )
            })
            .collect();
        assert_eq!(
            loaded,
            [
                (vec!["Dee"], vec!["Rust"], 0, true),
                (vec!["Cy", "Bob"], vec!["PHP"], 1, true)
            ],
            "limits apply to each team, and the count reads the join table"
        );

        let members = Member::query()
            .with(Member::team.with(Team::labels))
            .order_by(Member::id)
            .get()
            .await?;
        let teams: Vec<(&str, usize)> = members
            .iter()
            .map(|member| (member.team.name.as_str(), member.team.labels.len()))
            .collect();
        assert_eq!(teams, [("Red", 2), ("Red", 2), ("Red", 2), ("Blue", 1)]);

        let labelled = Team::query()
            .has_where(Team::labels, Label::name.eq("PHP"))
            .pluck(Team::name)
            .await?;
        assert_eq!(labelled, ["Red"]);

        let found = Label::find("rs").await?.map(|label| label.name);
        assert_eq!(found.as_deref(), Some("Rust"), "a String key finds by &str");
        let missing = Label::query().find_or_fail("zig").await.unwrap_err();
        assert_eq!(
            missing.to_string(),
            "No query results for model `Label` with the key `zig`."
        );
        let linked = red.labels().joined().find_or_fail("rs").await?;
        assert_eq!((linked.name.as_str(), linked.join.pinned), ("Rust", true));
        assert!(
            blue.labels().joined().find("php").await?.is_none(),
            "PHP exists, but Blue isn't linked to it"
        );

        let root = create!(Node { name: "Root" }).await?;
        let child = create!(root.children() { name: "Child" }).await?;
        create!(child.children() { name: "Leaf" }).await?;
        let grandparents = Node::query()
            .has_where(Node::children, Node::children.exists())
            .pluck(Node::name)
            .await?;
        assert_eq!(grandparents, ["Root"]);
        let nodes = Node::query()
            .with(Node::parent.with(Node::parent))
            .with_count(Node::children)
            .order_by(Node::id)
            .get()
            .await?;
        let tree: Vec<(Option<&str>, u64)> = nodes
            .iter()
            .map(|node| {
                (
                    node.parent.as_ref().map(|parent| parent.name.as_str()),
                    node.children.count(),
                )
            })
            .collect();
        assert_eq!(tree, [(None, 1), (Some("Root"), 1), (Some("Child"), 0)]);

        let mut ann = members[0].clone();
        update!(ann { team: &blue, points += 3 }).await?;
        let stored = Member::find_or_fail(ann.id).await?;
        assert_eq!((stored.team_uuid, stored.points), (blue.uuid, 3));

        let found = Team::first_or_create(Team::name.eq("Red"), create!(Team { .. })).await?;
        assert_eq!(found.uuid, red.uuid);
        let green = Team::update_or_create(Team::name.eq("Green"), create!(Team { .. })).await?;
        Label::upsert(
            row!([
                Label {
                    code: "rs",
                    name: "Rustlang"
                },
                Label {
                    code: "zig",
                    name: "Zig"
                }
            ]),
            [Label::code],
            [Label::name],
        )
        .await?;
        let codes = Label::query().order_by(Label::code).pluck(Label::name).await?;
        assert_eq!(codes, ["PHP", "Rustlang", "Zig"]);

        let toggled = green.labels().toggle(["zig".to_owned(), "rs".to_owned()]).await?;
        assert_eq!(toggled.attached, ["zig", "rs"]);
        let synced = green.labels().sync(["php".to_owned(), "rs".to_owned()]).await?;
        assert_eq!(
            (synced.attached, synced.detached),
            (vec!["php".to_owned()], vec!["zig".to_owned()])
        );
        assert_eq!(red.labels().detach([&rust, &php]).await?, 2);

        assert_eq!(Team::destroy([blue.uuid]).await?, 1);
        assert_eq!(Team::query().count().await?, 2);

        use Priority::{High, Low, Medium, Urgent};
        for priority in [Low, Urgent, Medium, High, Urgent] {
            db::table("tickets").insert(db::values! { priority: priority }).await?;
        }
        let tickets = Ticket::query()
            .in_order_of(Ticket::priority, [Urgent, High])
            .order_by(Ticket::id)
            .get()
            .await?;
        let ordered: Vec<(i64, Priority)> = tickets.iter().map(|ticket| (ticket.id, ticket.priority)).collect();
        assert_eq!(ordered, [(2, Urgent), (5, Urgent), (4, High), (1, Low), (3, Medium)]);
        let ids: Vec<i64> = db::table("tickets")
            .in_order_of("priority", [Medium])
            .order_by("id")
            .pluck("id")
            .await?;
        assert_eq!(ids, [3, 1, 2, 4, 5]);

        Ok(())
    })
    .await
}

/// Query updates and `doesnt_have_where`, whose SQL differs by database: MySQL can't update a
/// table that a subquery reads, unless the subquery reads it through a derived table.
async fn query_updates_and_doesnt_have_where(app: Application) -> laravel::Result<()> {
    app.travel_to("2026-11-12T09:00:00Z".parse::<Timestamp>().unwrap());
    app.scope(async || {
        create_tables().await?;
        let red = create!(Team {
            name: "Red",
            members: [Member { name: "Ann" }, Member { name: "Bob" }],
        })
        .await?;
        let blue = create!(Team {
            name: "Blue",
            members: [Member { name: "Cy" }],
        })
        .await?;
        let rust = create!(Label {
            code: "rs",
            name: "Rust"
        })
        .await?;
        let php = create!(Label {
            code: "php",
            name: "PHP"
        })
        .await?;
        red.labels().attach([&rust, &php]).await?;
        blue.labels().attach(&php).await?;
        red.labels()
            .update_join_row(&rust, joined!(Pin { pinned: true }))
            .await?;

        assert_eq!(update!(red.members() { points += 2 }).await?, 2);
        let moved = update!(Member::query().filter(Member::name.eq("Ann")) { team: &blue, points -= 1 }).await?;
        assert_eq!(moved, 1);
        let members = Member::query().order_by(Member::id).get().await?;
        let rows: Vec<(&str, bool, i64)> = members
            .iter()
            .map(|member| (member.name.as_str(), member.team_uuid == blue.uuid, member.points))
            .collect();
        assert_eq!(rows, [("Ann", true, 1), ("Bob", false, 2), ("Cy", true, 0)]);

        let pinned = red.labels().query().filter(col("label_team.pinned").eq(true));
        assert_eq!(update!(pinned { name: "Rustlang" }).await?, 1);
        assert_eq!(update!(blue.labels() { name: "Hypertext" }).await?, 1);
        let names = Label::query().order_by(Label::code).pluck(Label::name).await?;
        assert_eq!(names, ["Hypertext", "Rustlang"], "only the team's labels change");

        let root = create!(Node { name: "Root" }).await?;
        let child = create!(root.children() { name: "Child" }).await?;
        create!(child.children() { name: "Leaf" }).await?;
        let parents = update!(Node::query().has(Node::children) { name: "Parent" }).await?;
        assert_eq!(parents, 2, "a subquery of the updated table");
        let leaves = Node::query()
            .doesnt_have_where(Node::children, Node::name.eq("Leaf"))
            .order_by(Node::id)
            .pluck(Node::name)
            .await?;
        assert_eq!(
            leaves,
            ["Parent", "Leaf"],
            "the root's child isn't a leaf, and a leaf has no children"
        );

        let without_php = Team::query()
            .doesnt_have_where(Team::labels, Label::code.eq("php") & col("label_team.pinned").eq(false))
            .pluck(Team::name)
            .await?;
        assert_eq!(
            without_php,
            Vec::<String>::new(),
            "both teams have an unpinned php label"
        );
        let unpinned = Team::query()
            .doesnt_have_where(Team::labels, col("label_team.pinned").eq(true))
            .pluck(Team::name)
            .await?;
        assert_eq!(unpinned, ["Blue"]);
        let quiet = Team::query()
            .doesnt_have_where(Team::members, Member::points.gt(0))
            .pluck(Team::name)
            .await?;
        assert_eq!(quiet, Vec::<String>::new());
        let bob = Member::first_where(Member::name.eq("Bob")).await?.unwrap();
        let options = |theme: &str| Json(json!({ "theme": theme, "size": 12 }));
        for member in [&bob, &members[2]] {
            create!(Preference {
                member_id: member.id,
                options: options("light")
            })
            .await?;
        }
        app.travel(laravel::time::ToSpan::minutes(5));
        let themed = Preference::query()
            .filter(Preference::member_id.eq(bob.id))
            .update_values(db::values! { "options->theme": "dark" })
            .await?;
        assert_eq!(themed, 1);
        let preferences = Preference::query().order_by(Preference::id).get().await?;
        let stored: Vec<(&serde_json::Value, bool)> = preferences
            .iter()
            .map(|preference| (&preference.options.0, preference.updated_at > preference.created_at))
            .collect();
        assert_eq!(
            stored,
            [(&options("dark").0, true), (&options("light").0, false)],
            "one key of one row's JSON changes, with its updated_at"
        );
        let scored = red
            .members()
            .update_values(db::values! { points: col("points") * 10 })
            .await?;
        assert_eq!(scored, 1);
        assert_eq!(Member::find_or_fail(bob.id).await?.points, 20);
        app.travel(laravel::time::ToSpan::minutes(5));
        let sized = Preference::query()
            .update_from(
                "members",
                col("members.id").eq(Preference::member_id) & col("members.points").eq(20),
                db::values! { "options->size": col("members.points") },
            )
            .await?;
        assert_eq!(sized, 1);
        let resized = Preference::query().order_by(Preference::id).get().await?;
        assert_eq!(resized[0].options.0, json!({ "theme": "dark", "size": 20 }));
        assert!(resized[0].updated_at > preferences[0].updated_at);
        assert_eq!(resized[1].updated_at, preferences[1].updated_at);
        let relabelled = blue.labels().update_values(db::values! { name: col("code") }).await?;
        assert_eq!(relabelled, 1, "through the join table");
        let names = Label::query().order_by(Label::code).pluck(Label::name).await?;
        assert_eq!(names, ["php", "Rustlang"]);

        Member::query().update().points(0).await?;
        assert_eq!(
            Team::query()
                .doesnt_have_where(Team::members, Member::points.gt(0))
                .count()
                .await?,
            2
        );
        let newest = Member::query().latest(Member::id).limit(1).update().points(5).await?;
        assert_eq!(newest, 1);
        let older = Member::query().latest(Member::id).offset(1).limit(2).delete().await?;
        assert_eq!(older, 2);
        let members = Member::query().get().await?;
        let rows: Vec<(&str, i64)> = members
            .iter()
            .map(|member| (member.name.as_str(), member.points))
            .collect();
        assert_eq!(
            rows,
            [("Cy", 5)],
            "an ordered, limited update and delete change only the rows the query selects"
        );

        let leaves = Node::query().doesnt_have(Node::children).delete().await?;
        assert_eq!(leaves, 1, "a delete with a subquery of the deleted table");
        assert_eq!(Node::query().count().await?, 2);
        assert_eq!(blue.labels().delete().await?, 1, "a delete through the join table");
        let codes = Label::query().pluck(Label::code).await?;
        assert_eq!(codes, ["rs"], "only the team's labels are deleted");

        Ok(())
    })
    .await
}

/// Aggregates group by each database's key type, and read sums and averages that PostgreSQL and
/// MySQL return as decimals, and timestamps.
async fn aggregates_and_count_filters(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        create_tables().await?;
        let red = create!(Team {
            name: "Red",
            members: [
                Member { name: "Cy", points: 5 },
                Member { name: "Ann", points: 3 },
                Member { name: "Bob", points: 4 },
            ],
        })
        .await?;
        create!(Team {
            name: "Blue",
            members: [Member { name: "Dee", points: 0 }],
        })
        .await?;
        create!(Team { name: "Green" }).await?;
        let amount = |amount: &str| amount.parse::<Decimal>().unwrap();
        let members = Member::query().order_by(Member::id).get().await?;
        create!(members[0].charges() { amount: amount("12.50") }).await?;
        create!(members[0].charges() { amount: amount("7.25") }).await?;
        create!(members[3].charges() { amount: amount("1.00") }).await?;

        let (teams, sql) = statements(async || {
            Team::query()
                .with_exists(Team::members)
                .with_sum(Team::members, Member::points)
                .with_avg(Team::members, Member::points)
                .with_min(Team::members, Member::name)
                .with_max(Team::members, Member::created_at)
                .with_max(
                    Team::members.query(|members| members.filter(Member::points.lt(5))),
                    Member::points,
                )
                .order_by(Team::name)
                .get()
                .await
        })
        .await?;
        let values: Vec<_> = teams
            .iter()
            .map(|team| {
                (
                    team.name.as_str(),
                    team.members.exists(),
                    team.members.sum(Member::points),
                    team.members.avg(Member::points),
                    team.members.min(Member::name),
                    team.members.max(Member::created_at).is_some(),
                    team.members.max(Member::points),
                )
            })
            .collect();
        assert_eq!(
            values,
            [
                ("Blue", true, 0, Some(0.0), Some("Dee".to_owned()), true, Some(0)),
                ("Green", false, 0, None, None, false, None),
                ("Red", true, 12, Some(4.0), Some("Ann".to_owned()), true, Some(4)),
            ]
        );
        let latest = members[..3].iter().map(|member| member.created_at).max();
        assert_eq!(teams[2].members.max(Member::created_at), latest);
        assert_eq!(sql.len(), 3, "exists/min/max inline into the main select: {sql:#?}");
        assert!(
            sql[0].contains("exists ("),
            "with_exists inlines a correlated exists subquery: {sql:#?}"
        );
        let driver = db::default_connection()?.driver();
        if matches!(driver, db::Driver::MySql | db::Driver::MariaDb) {
            assert_eq!(
                sql[0].matches("order by").count(),
                4,
                "MySQL with_min/with_max inline ordered limit 1 subqueries alongside the main order by: {sql:#?}"
            );
            assert_eq!(
                sql[0].matches("limit 1").count(),
                3,
                "MySQL with_min/with_max inline limit 1 subqueries for index lookup: {sql:#?}"
            );
        }

        let mut members = members;
        members.load_exists(Member::team).await?;
        assert!(
            members.iter().all(|member| member.team.exists()),
            "belongs_to exists decodes as bool on every database"
        );
        members.load_sum(Member::charges, Charge::amount).await?;
        members.load_avg(Member::charges, Charge::amount).await?;
        members.load_max(Member::charges, Charge::amount).await?;
        let charges: Vec<(Decimal, Option<f64>, Option<Decimal>)> = members
            .iter()
            .map(|member| {
                (
                    member.charges.sum(Charge::amount),
                    member.charges.avg(Charge::amount),
                    member.charges.max(Charge::amount),
                )
            })
            .collect();
        assert_eq!(
            charges,
            [
                (amount("19.75"), Some(9.875), Some(amount("12.50"))),
                (amount("0"), None, None),
                (amount("0"), None, None),
                (amount("1.00"), Some(1.0), Some(amount("1.00"))),
            ]
        );

        let root = create!(Node { name: "root" }).await?;
        create!(Node {
            name: "alpha",
            parent_id: Some(root.id),
        })
        .await?;
        create!(Node {
            name: "zeta",
            parent_id: Some(root.id),
        })
        .await?;
        let nodes = Node::query()
            .with_exists(Node::children)
            .with_max(Node::children, Node::name)
            .with_min(Node::children, Node::name)
            .order_by(Node::id)
            .get()
            .await?;
        let node_aggs: Vec<_> = nodes
            .iter()
            .map(|node| {
                (
                    node.name.as_str(),
                    node.children.exists(),
                    node.children.max(Node::name),
                    node.children.min(Node::name),
                )
            })
            .collect();
        assert_eq!(
            node_aggs,
            [
                ("root", true, Some("zeta".to_owned()), Some("alpha".to_owned())),
                ("alpha", false, None, None),
                ("zeta", false, None, None),
            ]
        );

        let crowded = Team::query()
            .filter(Team::members.count().ge(2) | Team::name.eq("Green"))
            .order_by(Team::members.count().desc())
            .pluck(Team::name)
            .await?;
        assert_eq!(crowded, ["Red", "Green"]);
        let scored = Team::query()
            .filter(Team::members.count_where(Member::points.gt(3)).eq(2))
            .pluck(Team::uuid)
            .await?;
        assert_eq!(scored, [red.uuid]);
        let spenders = Member::query()
            .has_where(Member::team, Team::members.count().ge(3))
            .filter(Member::charges.count().ge(1))
            .pluck(Member::name)
            .await?;
        assert_eq!(spenders, ["Cy"]);

        let ranked = Team::query()
            .order_by(Team::members.sum(Member::points).desc())
            .order_by(Team::name)
            .pluck(Team::name)
            .await?;
        assert_eq!(ranked, ["Red", "Blue", "Green"], "a team without members sums to 0");
        let scoreless = Team::query()
            .filter(Team::members.sum(Member::points).eq(0))
            .order_by(Team::name)
            .pluck(Team::name)
            .await?;
        assert_eq!(scoreless, ["Blue", "Green"]);
        let averaging = Team::query()
            .filter(Team::members.avg(Member::points).between(3.5, 4.5))
            .pluck(Team::name)
            .await?;
        assert_eq!(averaging, ["Red"]);
        let recent = Team::query()
            .filter(Team::members.max(Member::created_at).ge(members[0].created_at))
            .order_by(Team::name)
            .pluck(Team::name)
            .await?;
        assert_eq!(recent, ["Blue", "Red"]);
        let charged = Member::query()
            .filter(
                Member::charges
                    .sum(Charge::amount)
                    .between(amount("9.50"), amount("19.75")),
            )
            .filter(Member::charges.max(Charge::amount).gt(amount("9.50")))
            .pluck(Member::name)
            .await?;
        assert_eq!(charged, ["Cy"], "decimals compare as numbers");

        Ok(())
    })
    .await
}

async fn profile(app: &Application, id: i64) -> laravel::Result<(String, Option<String>)> {
    app.scope(async || {
        let profile = Profile::find_or_fail(id).await?;
        Ok((profile.name, profile.bio))
    })
    .await
}

/// A `Sometimes` field fills its column only when the request sends it, and a sent `null` clears it.
async fn sometimes_fields_fill_only_what_the_request_sends(app: Application) -> laravel::Result<()> {
    app.scope(async || create_tables().await).await?;
    app.post("/profiles")
        .json(json!({ "name": "Taylor", "bio": "Builds Laravel" }))
        .await
        .assert_ok()
        .assert_see("1");

    let saved = [
        (
            json!({ "name": "Taylor Otwell" }),
            ("Taylor Otwell", Some("Builds Laravel")),
        ),
        (json!({}), ("Taylor Otwell", Some("Builds Laravel"))),
        (json!({ "bio": "Builds Rust" }), ("Taylor Otwell", Some("Builds Rust"))),
        (json!({ "bio": null }), ("Taylor Otwell", None)),
        (json!({ "name": "Taylor", "bio": "Back" }), ("Taylor", Some("Back"))),
    ];
    for (body, (name, bio)) in saved {
        app.patch("/profiles/1")
            .json(&body)
            .await
            .assert_ok()
            .assert_see("saved");
        assert_eq!(
            profile(&app, 1).await?,
            (name.to_owned(), bio.map(str::to_owned)),
            "after PATCH {body}"
        );
    }

    app.patch("/profiles/1")
        .form([("name", "Taylor Otwell")])
        .await
        .assert_ok();
    assert_eq!(
        profile(&app, 1).await?,
        ("Taylor Otwell".to_owned(), Some("Back".to_owned())),
        "a form without the field keeps the column"
    );
    app.patch("/profiles/1")
        .form([("name", "Taylor"), ("bio", "")])
        .await
        .assert_ok();
    assert_eq!(
        profile(&app, 1).await?,
        ("Taylor".to_owned(), None),
        "an empty text input arrives as null and clears the column"
    );

    let invalid = [
        (
            json!({ "name": null }),
            json!({ "name": ["The name field is required."] }),
        ),
        (
            json!({ "name": "  " }),
            json!({ "name": ["The name field is required."] }),
        ),
        (
            json!({ "name": "Taylor Otwell, Builder of Laravel" }),
            json!({ "name": ["The name field must not be greater than 20 characters."] }),
        ),
        (
            json!({ "name": ["Taylor"] }),
            json!({ "name": ["The name field must be a string."] }),
        ),
        (
            json!({ "bio": "Builds Laravel and Laravel Rust" }),
            json!({ "bio": ["The bio field must not be greater than 20 characters."] }),
        ),
    ];
    for (body, errors) in invalid {
        app.patch("/profiles/1")
            .json(&body)
            .await
            .assert_unprocessable()
            .assert_json_path("errors", errors);
    }
    assert_eq!(profile(&app, 1).await?, ("Taylor".to_owned(), None));

    let created = app.post("/profiles").json(json!({ "name": "Abigail" })).await;
    created.assert_ok();
    assert_eq!(
        profile(&app, created.text().parse()?).await?,
        ("Abigail".to_owned(), None),
        "a create leaves a missing field's column to its default"
    );

    let error = app
        .scope(async || {
            let input = EditProfile {
                name: Sometimes::Missing,
                bio: Sometimes::Present(Some("Writes docs".to_owned())),
            };
            Ok::<_, laravel::Error>(create!(Profile { ..input }).await.unwrap_err().to_string())
        })
        .await?;
    assert!(
        error.contains(
            "can't create a `Profile` without `name`; the request left out the `Sometimes` field for `name`, so \
             declare a field that a create needs without `Sometimes`"
        ),
        "{error}"
    );

    Ok(())
}

/// Rows that leave out different defaulted columns still insert in one call, and each left-out
/// column gets its database default.
async fn rows_that_set_different_columns_insert_and_upsert(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        create_tables().await?;
        let red = create!(Team { name: "Red" }).await?;
        let team_uuid = red.uuid;

        let inserted = Member::insert(row!([
            Member {
                team_uuid,
                name: "Ann",
                points: 3
            },
            Member { team_uuid, name: "Bob" },
            Member {
                team_uuid,
                name: "Cy",
                points: 5
            },
        ]))
        .await?;
        assert_eq!(inserted, 3);
        let members = Member::query().order_by(Member::id).get().await?;
        let stored: Vec<(&str, i64)> = members
            .iter()
            .map(|member| (member.name.as_str(), member.points))
            .collect();
        assert_eq!(stored, [("Ann", 3), ("Bob", 0), ("Cy", 5)]);

        let bob = members[1].id;
        Member::upsert(
            row!([
                Member {
                    id: bob,
                    team_uuid,
                    name: "Robert",
                    points: 9
                },
                Member { team_uuid, name: "Dee" },
            ]),
            [Member::id],
            [Member::name],
        )
        .await?;
        let stored: Vec<(String, i64)> = Member::query()
            .order_by(Member::id)
            .get()
            .await?
            .into_iter()
            .map(|member| (member.name, member.points))
            .collect();
        assert_eq!(
            stored,
            [
                ("Ann".to_owned(), 3),
                ("Robert".to_owned(), 0),
                ("Cy".to_owned(), 5),
                ("Dee".to_owned(), 0),
            ]
        );

        let duplicate = Member::insert(row!([
            Member {
                team_uuid,
                name: "Eve",
                points: 1
            },
            Member {
                id: bob,
                team_uuid,
                name: "Bob again"
            },
        ]))
        .await;
        assert!(duplicate.is_err(), "the second statement violates the primary key");
        assert_eq!(Member::query().count().await?, 4, "the first statement rolled back");

        Ok(())
    })
    .await
}

/// The names of `teams`, ordered by their key as the database orders it.
async fn team_names_by_key(descending: bool) -> laravel::Result<Vec<String>> {
    let key = if descending {
        Team::uuid.desc()
    } else {
        Team::uuid.asc()
    };
    Team::query().order_by(key).pluck(Team::name).await
}

async fn chunks_by_non_integer_keys(app: Application) -> laravel::Result<()> {
    use laravel::stream::TryStreamExt;

    app.scope(async || {
        create_tables().await?;
        db::default_connection()?
            .schema()
            .create("tokens", |table| {
                table.ulid("id").primary();
                table.string("name");
            })
            .await?;
        db::default_connection()?
            .schema()
            .create("counters", |table| {
                table.increments("id");
                table.string("name");
            })
            .await?;
        for name in ["A", "B", "C", "D", "E", "F", "G"] {
            create!(Team { name }).await?;
            create!(Token { name }).await?;
            create!(Counter { name }).await?;
        }
        for code in ["rust", "go", "php", "zig", "c"] {
            create!(Label { code, name: code }).await?;
        }
        let names = |models: &[Team]| models.iter().map(|team| team.name.clone()).collect::<Vec<_>>();

        let pages: Vec<Vec<Team>> = Team::query().chunk_by_id(3).try_collect().await?;
        assert_eq!(pages.iter().map(Vec::len).collect::<Vec<_>>(), [3, 3, 1]);
        assert_eq!(names(&pages.concat()), team_names_by_key(false).await?);
        let pages: Vec<Vec<Team>> = Team::query().chunk_by_id_desc(3).try_collect().await?;
        assert_eq!(names(&pages.concat()), team_names_by_key(true).await?);
        let teams: Vec<Team> = Team::query().lazy_by_id(2).try_collect().await?;
        assert_eq!(names(&teams), team_names_by_key(false).await?);
        let teams: Vec<Team> = Team::query().lazy_by_id_desc(2).try_collect().await?;
        assert_eq!(names(&teams), team_names_by_key(true).await?);

        let pages: Vec<Vec<Team>> = Team::query()
            .filter(Team::name.ne("D"))
            .chunk_by_id(4)
            .try_collect()
            .await?;
        assert_eq!(pages.concat().len(), 6);

        #[derive(db::FromRow)]
        struct TeamRow {
            uuid: Uuid,
        }
        let rows: Vec<Vec<TeamRow>> = db::table("teams").chunk_by_id(5, "uuid").try_collect().await?;
        let mut uuids: Vec<Uuid> = rows.into_iter().flatten().map(|row| row.uuid).collect();
        uuids.dedup();
        assert_eq!(uuids.len(), 7);

        let labels: Vec<Label> = Label::query().lazy_by_id(2).try_collect().await?;
        assert_eq!(
            labels.iter().map(|label| label.code.as_str()).collect::<Vec<_>>(),
            Label::query().order_by(Label::code).pluck(Label::code).await?
        );

        let tokens: Vec<Vec<Token>> = Token::query().chunk_by_id(3).try_collect().await?;
        assert_eq!(
            tokens.concat().iter().map(|token| token.id).collect::<Vec<_>>(),
            Token::query().order_by(Token::id).pluck(Token::id).await?
        );

        let counters: Vec<Vec<Counter>> = Counter::query().chunk_by_id_desc(3).try_collect().await?;
        assert_eq!(
            counters.concat().iter().map(|counter| counter.id).collect::<Vec<_>>(),
            [7, 6, 5, 4, 3, 2, 1]
        );

        // Offset pagination would skip rows after each delete...
        let mut pages = Team::query().chunk_by_id(2);
        let mut seen = 0;
        while let Some(teams) = pages.try_next().await? {
            seen += teams.len();
            for team in teams {
                team.delete().await?;
            }
        }
        assert_eq!(seen, 7);
        assert_eq!(Team::query().count().await?, 0);

        Ok(())
    })
    .await
}

/// A rolled-back update leaves its values on the model, so the same update must still write them.
async fn an_update_writes_again_after_a_rollback(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        create_tables().await?;
        let mut team = create!(Team { name: "Red" }).await?;

        let failed = db::transaction(async |_| {
            update!(team { name: "Blue" }).await?;
            Err::<(), _>(laravel::abort(503))
        })
        .await;
        assert_eq!(failed.unwrap_err().status(), 503);

        update!(team { name: "Blue" }).await?;
        assert_eq!(Team::find_or_fail(team.uuid).await?.name, "Blue");

        db::transaction(async |_| {
            let failed = db::transaction(async |_| {
                update!(team { name: "Green" }).await?;
                Err::<(), _>(laravel::abort(503))
            })
            .await;
            assert_eq!(failed.unwrap_err().status(), 503);

            update!(team { name: "Green" }).await
        })
        .await?;
        assert_eq!(Team::find_or_fail(team.uuid).await?.name, "Green");

        let failed = db::transaction(async |_| {
            team.update_values(db::values! { name: "Gold" }).await?;
            Err::<(), _>(laravel::abort(503))
        })
        .await;
        assert_eq!(failed.unwrap_err().status(), 503);

        update!(team { name: "Gold" }).await?;
        assert_eq!(Team::find_or_fail(team.uuid).await?.name, "Gold");

        Ok(())
    })
    .await
}

on_each_database! {
    chunks_by_non_integer_keys => "laravel_model_chunks",
    models_write_and_load_relations => "laravel_models",
    sometimes_fields_fill_only_what_the_request_sends => "laravel_model_sometimes",
    query_updates_and_doesnt_have_where => "laravel_model_queries",
    an_update_writes_again_after_a_rollback => "laravel_model_rollbacks",
    aggregates_and_count_filters => "laravel_model_aggregates",
    rows_that_set_different_columns_insert_and_upsert => "laravel_model_insert_columns",
}
