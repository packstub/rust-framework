use std::borrow::Cow;
use std::sync::{Arc, Mutex};

use crate::support::statements;
use laravel::auth::{Access, Authenticatable, RememberToken, UserProvider, policy};
use laravel::config::database::{ConnectionConfig, Endpoint};
use laravel::crypt::{Cipher, Encrypted, Encrypter};
use laravel::db;
use laravel::hash::{Password, PasswordHash};
use laravel::http::Request;
use laravel::model::{
    BelongsTo, BelongsToMany, Draft, Fill, HasMany, Hooks, ModelNotFound, create, model, row, update,
};
use laravel::str::{Ulid, Uuid};
use laravel::testing::prelude::*;
use laravel::time::Timestamp;
use laravel::validation::{Valid, Validate};
use serde::Deserialize;
use serde_json::json;

#[model]
#[derive(PartialEq)]
pub struct User {
    pub id: i64,
    pub name: String,
    pub email: String,
    #[serde(skip)]
    pub password: PasswordHash,
    #[default]
    pub votes: i64,
    pub nickname: Option<String>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

#[derive(Fill)]
#[fills(User)]
pub struct Register {
    pub name: String,
    pub email: String,
    pub password: String,
}

#[derive(Deserialize, Validate, Fill)]
#[fills(User)]
pub struct UpdateProfile {
    #[validate(required, max_length(255))]
    pub name: String,
    #[validate(required)]
    #[fill(column = "nickname")]
    pub handle: String,
}

#[model(table = "people", connection = "directory", route_key = "slug")]
#[derive(PartialEq)]
pub struct Person {
    #[key]
    pub uuid: Uuid,
    pub slug: String,
    #[column("is_admin")]
    pub admin: bool,
}

/// A model whose fields are named as predicates and conversions are. Clippy's `wrong_self_convention`
/// lint checks the setters that `#[model]` generates for them, because this module isn't exported.
#[model]
#[derive(PartialEq)]
pub struct Transfer {
    pub id: i64,
    pub is_urgent: bool,
    pub from_account: String,
    pub to_account: String,
    pub as_of: String,
}

#[model]
#[derive(PartialEq)]
pub struct BlogPost {
    pub id: i64,
    pub user_id: i64,
    pub editor_id: Option<i64>,
    pub title: String,
    #[belongs_to]
    pub editor: BelongsTo<Option<User>>,
    #[belongs_to]
    pub user: BelongsTo<User>,
}

#[derive(Deserialize, Validate, Fill)]
#[fills(BlogPost)]
#[validate(authorize(BlogPostPolicy::update, route("blog_post")))]
pub struct Retitle {
    #[validate(required)]
    pub title: String,
}

#[model]
#[derive(PartialEq)]
pub struct Badge {
    pub id: i64,
    pub person_uuid: Uuid,
    pub name: String,
    #[belongs_to(foreign_key = "person_uuid")]
    pub person: BelongsTo<Person>,
}

#[model]
pub struct Team {
    pub id: i64,
    pub name: String,
    #[belongs_to_many]
    pub members: BelongsToMany<User>,
    #[has_many]
    pub projects: HasMany<Project>,
    #[has_many]
    pub open_projects: HasMany<Project>,
}

#[model]
pub struct Project {
    pub id: i64,
    pub team_id: i64,
    pub name: String,
}

#[model]
pub struct Post {
    pub id: i64,
    pub author_id: i64,
    pub title: String,
    #[belongs_to]
    pub author: BelongsTo<User>,
}

fn register(name: &str, email: &str) -> Register {
    Register {
        name: name.into(),
        email: email.into(),
        password: "secret".into(),
    }
}

fn connection() -> ConnectionConfig {
    let mut connection = ConnectionConfig::new("sqlite::memory:");
    connection.max_connections = 1;
    connection
}

fn app() -> Application {
    app_on(connection)
}

fn app_on(connection: fn() -> ConnectionConfig) -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(move |config, _| {
            config.database.default = "app".into();
            config.database.add_connection("app", connection());
            config.database.add_connection("directory", connection());
        })
        .with_services(|app| {
            app.instance(Accounts);
        })
        .with_auth(|auth, _| {
            auth.session::<Accounts>();
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/users/{user}", |user: User| async move { user.name });
                route.get("/people/{person}", show_person);
                route.put("/blog-posts/{blog_post}", retitle);
                route.get("/posts/{blog_post}", |post: BlogPost| async move { post.title });
                route.get("/users/{user}/posts/{blog_post}", user_post).scope_bindings();
                route.get("/any/users/{user}/posts/{blog_post}", user_post);
                route.scope_bindings().prefix("/scoped").group(|route| {
                    route.get("/users/{user}/posts/{blog_post}", user_post);
                    route
                        .get("/unscoped/users/{user}/posts/{blog_post}", user_post)
                        .without_scoped_bindings();
                    laravel::routing::resource!(resource_users::blog_posts::{show})
                        .name("users.blog-posts")
                        .without_scoped_bindings();
                });
                laravel::routing::resource!(resource_users::blog_posts::{show})
                    .name("users.blog-posts")
                    .scope_bindings();
                route.without_scoped_bindings().prefix("/archive").group(|route| {
                    route.get(
                        "/emails/{user:email}/posts/{blog_post:title}",
                        |user: User, post: BlogPost| async move { format!("{}: {}", user.name, post.title) },
                    );
                    route
                        .get("/scoped/users/{user}/posts/{blog_post}", user_post)
                        .scope_bindings();
                });
                route.get("/emails/{user:email}", show_author);
                route.get("/emails/{user:email}/posts/{blog_post:title}", author_post);
                route.get("/nicknames/{user:nickname}", |user: User| async move { user.name });
                route.get("/joined/{user:created_at}", |user: User| async move { user.name });
                route.get("/missing/{user:handle}", |user: User| async move { user.name });
                route.scope_bindings().group(|route| {
                    route.get("/teams/{team}/members/{user}", |team: Team, user: User| async move {
                        format!("{}: {}", team.name, user.name)
                    });
                    route.get(
                        "/teams/{team}/projects/{project}",
                        |team: Team, project: Project| async move { format!("{}: {}", team.name, project.name) },
                    );
                    route.get(
                        "/teams/{team}/blog-posts/{blog_post}",
                        |team: Team, post: BlogPost| async move { format!("{}: {}", team.name, post.title) },
                    );
                    route.get(
                        "/bound/teams/{team}/blog-posts/{blog_post}",
                        |laravel::routing::Bound(team): laravel::routing::Bound<Team>, post: BlogPost| async move {
                            format!("{}: {}", team.name, post.title)
                        },
                    );
                    route.get(
                        "/result/teams/{team}/blog-posts/{blog_post}",
                        |team: laravel::Result<Team>, post: BlogPost| async move {
                            let name = team.map_or_else(|_| String::new(), |team| team.name);
                            format!("{name}: {}", post.title)
                        },
                    );
                    route.get(
                        "/plain/{team}/blog-posts/{blog_post}",
                        |laravel::routing::Params((team, _)): laravel::routing::Params<(String, i64)>,
                         post: BlogPost| async move { format!("{team}: {}", post.title) },
                    );
                    route.get(
                        "/locales/{locale}/blog-posts/{blog_post}",
                        |post: BlogPost| async move { post.title },
                    );
                    route.get("/users/{user}/only-posts/{blog_post}", |post: BlogPost| async move {
                        post.title
                    });
                    route.get("/teams/{team}/tasks/{task}", |request: Request| async move {
                        request.model::<Project>("task").await.map(|task| task.name)
                    });
                    route.get(
                        "/authors/{author}/posts/{post}",
                        |post: Post, request: Request| async move {
                            let author: User = request.model("author").await?;

                            Ok::<_, laravel::Error>(format!("{}: {}", author.name, post.title))
                        },
                    );
                    route.get(
                        "/people/{person}/badges/{badge}",
                        |person: Person, badge: Badge| async move { format!("{}: {}", person.slug, badge.name) },
                    );
                });
                route.get(
                    "/teams/{team}/blog/{blog_post:title}",
                    |team: Team, post: BlogPost| async move { format!("{}: {}", team.name, post.title) },
                );
                route
                    .get(
                        "/unscoped/teams/{team}/blog/{blog_post:title}",
                        |team: Team, post: BlogPost| async move { format!("{}: {}", team.name, post.title) },
                    )
                    .without_scoped_bindings();
                route.get(
                    "/any/teams/{team}/members/{user}",
                    |team: Team, user: User| async move { format!("{}: {}", team.name, user.name) },
                );
            });
        })
        .create()
}

async fn retitle(mut post: BlogPost, Valid(input): Valid<Retitle>) -> laravel::Result<String> {
    update!(post { ..input }).await?;

    Ok(post.title)
}

async fn show_person(person: Person) -> String {
    person.slug
}

async fn user_post(user: User, post: BlogPost) -> String {
    format!("{}: {}", user.name, post.title)
}

async fn show_author(user: User) -> String {
    user.name
}

async fn author_post(user: User, post: BlogPost) -> String {
    format!("{}: {}", user.name, post.title)
}

async fn create_tables() -> laravel::Result<()> {
    db::default_connection()?
        .schema()
        .create("users", |table| {
            table.id();
            table.string("name");
            table.string("email").unique();
            table.string("password");
            table.big_integer("votes").default(0);
            table.string("nickname").nullable();
            table.timestamps();
        })
        .await?;
    db::default_connection()?
        .schema()
        .create("blog_posts", |table| {
            table.id();
            table.big_integer("user_id");
            table.big_integer("editor_id").nullable();
            table.string("title");
        })
        .await?;
    db::default_connection()?
        .schema()
        .create("badges", |table| {
            table.id();
            table.uuid("person_uuid");
            table.string("name");
        })
        .await?;
    db::default_connection()?
        .schema()
        .create("teams", |table| {
            table.id();
            table.string("name");
        })
        .await?;
    db::default_connection()?
        .schema()
        .create("team_user", |table| {
            table.big_integer("team_id");
            table.big_integer("user_id");
        })
        .await?;
    db::default_connection()?
        .schema()
        .create("projects", |table| {
            table.id();
            table.big_integer("team_id");
            table.string("name");
        })
        .await?;
    db::default_connection()?
        .schema()
        .create("posts", |table| {
            table.id();
            table.big_integer("author_id");
            table.string("title");
        })
        .await?;
    db::connection("directory")?
        .schema()
        .create("people", |table| {
            table.uuid("uuid").primary();
            table.string("slug").unique();
            table.boolean("is_admin");
        })
        .await?;

    Ok(())
}

fn at(time: &str) -> Timestamp {
    time.parse().unwrap()
}

#[tokio::test]
async fn create_returns_the_stored_row_with_its_key_timestamps_and_defaults() -> laravel::Result<()> {
    let app = app();
    app.travel_to(at("2026-11-03T09:00:00Z"));

    app.scope(async || {
        create_tables().await?;
        let taylor = create!(User {
            ..register("Taylor", "taylor@laravel.com")
        })
        .await?;
        let (abigail, sql) = statements(async || {
            create!(User {
                ..register("Abigail", "abigail@laravel.com")
            })
            .await
        })
        .await?;
        assert_eq!(sql.len(), 1, "the insert returns the row: {sql:#?}");

        assert_eq!((taylor.id, abigail.id), (1, 2));
        assert_eq!(taylor.name, "Taylor");
        assert_eq!(taylor.votes, 0, "the database supplies the default");
        assert_eq!(taylor.nickname, None);
        assert_eq!(taylor.created_at, at("2026-11-03T09:00:00Z"));
        assert_eq!(taylor.updated_at, at("2026-11-03T09:00:00Z"));
        assert!(
            laravel::hash::check("secret", &taylor.password).await,
            "the password is hashed"
        );
        assert_eq!(User::all().await?, [taylor, abigail]);

        let (person, sql) = statements(async || Person::create().slug("taylor").admin(true).await).await?;
        assert_eq!(sql.len(), 1, "a generated key needs no second query: {sql:#?}");
        assert_eq!(Person::query().find(person.uuid).await?, Some(person));

        Ok(())
    })
    .await
}

#[tokio::test]
async fn writes_set_timestamps_to_the_connections_precision() -> laravel::Result<()> {
    let app = app();
    app.travel_to(at("2026-11-03T09:00:33.954321789Z"));

    app.scope(async || {
        create_tables().await?;
        let mut user = create!(User {
            ..register("Taylor", "taylor@laravel.com")
        })
        .await?;
        assert_eq!(user.created_at, at("2026-11-03T09:00:33.954321Z"));
        assert_eq!(user.updated_at, at("2026-11-03T09:00:33.954321Z"));

        app.travel_to(at("2026-11-03T10:00:12.500000999Z"));
        update!(user { name: "Taylor Otwell" }).await?;
        assert_eq!(user.updated_at, at("2026-11-03T10:00:12.5Z"));
        assert_eq!(user.fresh().await?, Some(user.clone()));

        app.travel_to(at("2026-11-03T11:00:07.250000001Z"));
        user.increment(User::votes, 1).await?;
        assert_eq!(user.updated_at, at("2026-11-03T11:00:07.25Z"));
        assert_eq!(user.fresh().await?, Some(user.clone()));

        User::upsert([register("Jess", "jess@laravel.com")], [User::email], (User::name,)).await?;
        let jess = User::first_where(User::email.eq("jess@laravel.com")).await?.unwrap();
        assert_eq!(jess.created_at, at("2026-11-03T11:00:07.25Z"));

        Ok(())
    })
    .await
}

#[tokio::test]
async fn borrowed_keys_find_and_destroy_string_models() -> laravel::Result<()> {
    #[model(table = "orders")]
    #[derive(PartialEq)]
    struct Order {
        id: String,
        total: i64,
    }

    app()
        .scope(async || {
            db::query!("CREATE TABLE orders (id TEXT PRIMARY KEY, total INTEGER NOT NULL)")
                .statement()
                .await?;
            db::table("orders")
                .insert([
                    db::values! { id: "first", total: 17 },
                    db::values! { id: "second", total: 29 },
                ])
                .await?;
            let id = String::from("second");

            assert_eq!(Order::find(&id).await?.unwrap().total, 29);
            assert_eq!(Order::query().find_or_fail(&id).await?.total, 29);
            assert_eq!(Order::find_or_fail(&id).await?.id, id);
            assert_eq!(Order::query().find(&id).await?.unwrap().total, 29);
            let ids = vec![String::from("first"), id];
            let found = Order::find_many(&ids).await?;

            assert_eq!(found.len(), 2);
            assert_eq!(found.iter().map(|order| order.total).sum::<i64>(), 46);
            assert_eq!(Order::query().find_many(ids.as_slice()).await?.len(), 2);
            assert_eq!(Order::destroy(&ids).await?, 2);
            assert_eq!(ids, ["first", "second"]);
            assert!(Order::all().await?.is_empty());

            Ok(())
        })
        .await
}

#[tokio::test]
async fn find_uses_the_key_and_find_or_fail_is_a_404() -> laravel::Result<()> {
    let app = app();

    app.scope(async || {
        create_tables().await?;
        let taylor = create!(User {
            ..register("Taylor", "taylor@laravel.com")
        })
        .await?;
        let abigail = create!(User {
            ..register("Abigail", "abigail@laravel.com")
        })
        .await?;

        assert_eq!(User::find(1).await?, Some(taylor.clone()));
        assert_eq!(User::find(3).await?, None);
        assert_eq!(User::find_or_fail(2).await?, abigail);
        assert_eq!(User::find_many([2, 1]).await?.len(), 2);
        assert_eq!(
            User::first_where(User::email.eq("abigail@laravel.com")).await?,
            Some(abigail.clone())
        );
        assert_eq!(User::query().filter(User::name.eq("Taylor")).sole().await?, taylor);

        let line = line!() + 1;
        let missing = User::find_or_fail(3).await.unwrap_err();
        let location = missing.location().map(|location| (location.file(), location.line()));
        assert_eq!(location, Some((file!(), line)));
        assert_eq!(missing.status(), 404);
        assert_eq!(
            missing.to_string(),
            "No query results for model `User` with the key `3`."
        );
        assert!(missing.is::<ModelNotFound>());

        let query = User::query().order_by(User::id.desc());
        assert_eq!(query.first_or_fail().await?, abigail);
        let missing = query.filter(User::votes.gt(0)).first_or_fail().await.unwrap_err();
        assert_eq!(missing.status(), 404);
        assert_eq!(missing.to_string(), "No query results for model `User`.");
        assert!(missing.is::<ModelNotFound>());

        Ok(())
    })
    .await
}

#[model(table = "users")]
#[derive(PartialEq, Deserialize)]
pub struct Signup {
    pub id: i64,
    pub name: String,
}

#[tokio::test]
async fn is_compares_keys_and_connections() -> laravel::Result<()> {
    let app = app();

    app.scope(async || {
        create_tables().await?;
        for name in ["Taylor", "Abigail"] {
            create!(User {
                ..register(name, &format!("{name}@laravel.com"))
            })
            .await?;
        }
        let taylor = Signup::find_or_fail(1).await?;
        let abigail = Signup::find_or_fail(2).await?;

        let mut renamed = Signup::find_or_fail(1).await?;
        update!(renamed { name: "Otwell" }).await?;
        assert!(renamed.is(&taylor), "the same row, with other values");
        assert_ne!(renamed, taylor);
        assert!(taylor.is_not(&abigail));

        let named = Signup::query().connection("app").find_or_fail(1).await?;
        assert!(named.is(&taylor), "the default connection by its name");
        let cached: Signup = serde_json::from_value(serde_json::to_value(&taylor)?)?;
        assert!(cached.is(&named), "a deserialized model is on the default connection");

        db::connection("directory")?
            .schema()
            .create("users", |table| {
                table.id();
                table.string("name");
            })
            .await?;
        db::table("users")
            .connection("directory")
            .insert(db::values! { name: "Taylor" })
            .await?;
        let archived = Signup::query().connection("directory").find_or_fail(1).await?;
        assert!(archived.is_not(&taylor), "the same key in another database");
        assert!(archived.is_not(&cached));

        Ok(())
    })
    .await
}

#[tokio::test]
async fn typed_column_conditions_group_as_their_rust_operators_do() -> laravel::Result<()> {
    let app = app();
    app.travel_to(at("2026-11-03T09:00:00Z"));

    app.scope(async || {
        create_tables().await?;
        for (name, email, votes, nickname) in [
            ("Taylor", "taylor@laravel.com", 150, Some("otwell")),
            ("Abigail", "abigail@example.com", 200, Some("abby")),
            ("James", "james@laravel.com", 50, None),
            ("Jess", "jess@laravel.com", 20, Some("jess")),
        ] {
            create!(User {
                votes,
                nickname,
                ..register(name, email)
            })
            .await?;
        }
        app.travel_to(at("2026-11-03T10:00:00Z"));
        update!(User::query().filter(User::name.eq("Jess")) { nickname: "jessarcher" }).await?;

        let names = User::query()
            .filter(User::votes.gt(100) & User::email.ends_with("@laravel.com") | User::nickname.is_null())
            .order_by(User::name.desc())
            .pluck(User::name)
            .await?;
        assert_eq!(names, ["Taylor", "James"], "`&` binds tighter than `|`");
        let names = User::query()
            .filter(User::votes.gt(100) | User::nickname.is_null())
            .filter(User::id.is_in([2, 3]))
            .order_by(User::id)
            .pluck(User::name)
            .await?;
        assert_eq!(names, ["Abigail", "James"], "a second `filter` adds an `and`");
        let names = User::query()
            .filter(User::updated_at.gt(User::created_at))
            .pluck(User::name)
            .await?;
        assert_eq!(names, ["Jess"]);

        Ok(())
    })
    .await
}

#[tokio::test]
async fn text_matches_treat_wildcards_in_the_text_literally() -> laravel::Result<()> {
    let app = app();

    app.scope(async || {
        create_tables().await?;
        create!(User {
            ..register("50% off", "sale@laravel.com")
        })
        .await?;
        create!(User {
            ..register("500 off", "bulk@laravel.com")
        })
        .await?;

        let names = User::query()
            .filter(User::name.contains("0%"))
            .pluck(User::name)
            .await?;
        assert_eq!(names, ["50% off"]);
        let names = User::query()
            .filter(User::name.like("50%"))
            .order_by(User::id)
            .pluck(User::name)
            .await?;
        assert_eq!(names, ["50% off", "500 off"]);
        assert_eq!(User::query().filter(User::email.starts_with("bulk@")).count().await?, 1);

        Ok(())
    })
    .await
}

#[tokio::test]
async fn typed_columns_match_case_and_compare_with_the_clock() -> laravel::Result<()> {
    use laravel::time::ToSpan;

    let app = app();

    app.scope(async || {
        create_tables().await?;
        app.travel_to(at("2026-11-14T23:59:59Z"));
        create!(User {
            ..register("Taylor", "taylor@laravel.com")
        })
        .await?;
        app.travel_to(at("2026-11-15T00:30:00Z"));
        create!(User {
            ..register("taylor", "otwell@laravel.com")
        })
        .await?;
        let names = async |condition: db::Condition| {
            User::query()
                .filter(condition)
                .order_by(User::id)
                .pluck(User::name)
                .await
        };

        assert_eq!(names(User::name.like_case_sensitive("T%")).await?, ["Taylor"]);
        assert_eq!(names(User::name.like("T%")).await?, ["Taylor", "taylor"]);
        assert_eq!(names(User::created_at.is_past()).await?, ["Taylor"]);
        assert_eq!(names(!User::created_at.is_future()).await?, ["Taylor", "taylor"]);
        assert_eq!(names(User::created_at.is_today()).await?, ["taylor"]);
        assert_eq!(names(User::created_at.is_before_today()).await?, ["Taylor"]);
        assert!(names(User::created_at.is_after_today()).await?.is_empty());

        app.travel(1.day());
        assert!(names(User::created_at.is_today()).await?.is_empty());
        assert_eq!(names(User::created_at.is_before_today()).await?, ["Taylor", "taylor"]);

        Ok(())
    })
    .await
}

#[tokio::test]
async fn fields_named_as_predicates_and_conversions_have_setters() -> laravel::Result<()> {
    let app = app();

    app.scope(async || {
        db::default_connection()?
            .schema()
            .create("transfers", |table| {
                table.id();
                table.boolean("is_urgent");
                table.string("from_account");
                table.string("to_account");
                table.string("as_of");
            })
            .await?;

        let mut transfer = Transfer::create()
            .is_urgent(true)
            .from_account("checking")
            .to_account("savings")
            .as_of("2026-11-03")
            .await?;
        transfer.update().is_urgent(false).to_account("brokerage").await?;
        let changed = Transfer::query().update().as_of("2026-11-04").await?;

        assert_eq!(changed, 1);
        let stored = Transfer::find(transfer.id).await?.unwrap();
        assert_eq!(
            (stored.is_urgent, stored.from_account, stored.to_account, stored.as_of),
            (
                false,
                "checking".to_owned(),
                "brokerage".to_owned(),
                "2026-11-04".to_owned()
            )
        );

        Ok(())
    })
    .await
}

#[tokio::test]
async fn update_writes_only_the_changed_columns_and_updated_at() -> laravel::Result<()> {
    let app = app();
    app.travel_to(at("2026-11-03T09:00:00Z"));

    app.scope(async || {
        create_tables().await?;
        let mut user = create!(User {
            ..register("Taylor", "taylor@laravel.com")
        })
        .await?;
        db::table("users")
            .update(db::values! { email: "otwell@laravel.com" })
            .await?;
        app.travel_to(at("2026-11-03T10:00:00Z"));

        let input = UpdateProfile {
            name: "Taylor Otwell".into(),
            handle: "taylor".into(),
        };
        update!(user { ..input }).await?;
        assert_eq!(user.name, "Taylor Otwell");
        assert_eq!(user.nickname.as_deref(), Some("taylor"));
        assert_eq!(user.updated_at, at("2026-11-03T10:00:00Z"));
        assert_eq!(user.created_at, at("2026-11-03T09:00:00Z"));
        let stored = User::find_or_fail(user.id).await?;
        assert_eq!(
            (stored.name.as_str(), stored.nickname.as_deref(), stored.updated_at),
            ("Taylor Otwell", Some("taylor"), at("2026-11-03T10:00:00Z"))
        );
        assert_eq!(
            stored.email, "otwell@laravel.com",
            "the update leaves the email that another write changed"
        );

        user.refresh().await?;
        app.travel_to(at("2026-11-03T11:00:00Z"));
        let unchanged = UpdateProfile {
            name: "Taylor Otwell".into(),
            handle: "taylor".into(),
        };
        update!(user { ..unchanged }).await?;
        assert_eq!(
            User::find_or_fail(user.id).await?.updated_at,
            at("2026-11-03T10:00:00Z"),
            "an update that changes nothing writes nothing"
        );

        user.update().votes(2).await?;
        update!(user { nickname: None }).await?;
        assert_eq!(User::find_or_fail(user.id).await?, user);
        assert_eq!(user.votes, 2);
        assert_eq!(user.nickname, None);
        assert_eq!(user.updated_at, at("2026-11-03T11:00:00Z"));

        Ok(())
    })
    .await
}

#[tokio::test]
async fn borrowed_strings_fill_and_update_optional_columns() -> laravel::Result<()> {
    let app = app();

    app.scope(async || {
        create_tables().await?;
        let (name, email, password) = (
            "Taylor".to_string(),
            "taylor@laravel.com".to_string(),
            "secret".to_string(),
        );
        let nickname = "taylor".to_string();
        let mut user = create!(User {
            name: &name,
            email: &email,
            password: &password,
            nickname: &nickname,
        })
        .await?;
        assert_eq!(user.nickname.as_deref(), Some("taylor"));
        assert!(laravel::hash::check("secret", &user.password).await);

        let nickname = "otwell".to_string();
        update!(user { nickname: &nickname }).await?;
        assert_eq!(User::find_or_fail(user.id).await?.nickname.as_deref(), Some("otwell"));

        let profile = User::find_or_fail(user.id).await?;
        let renamed = create!(User {
            name: Cow::Borrowed("Abigail"),
            email: "abigail@laravel.com",
            password: "secret",
            nickname: profile.nickname.as_deref(),
        })
        .await?;
        assert_eq!(renamed.name, "Abigail");
        assert_eq!(renamed.nickname.as_deref(), Some("otwell"));

        update!(user {
            nickname: Some(name.as_str())
        })
        .await?;
        assert_eq!(User::find_or_fail(user.id).await?.nickname.as_deref(), Some("Taylor"));
        update!(user { nickname: Some(&email) }).await?;
        assert_eq!(
            User::find_or_fail(user.id).await?.nickname.as_deref(),
            Some("taylor@laravel.com")
        );
        let handle: Cow<'_, str> = Cow::Owned("tay".to_string());
        update!(user {
            name: Cow::Owned("Taylor Otwell".to_string()),
            nickname: handle
        })
        .await?;
        let stored = User::find_or_fail(user.id).await?;
        assert_eq!(
            (stored.name.as_str(), stored.nickname.as_deref()),
            ("Taylor Otwell", Some("tay"))
        );
        update!(user { nickname: None::<&str> }).await?;
        assert_eq!(User::find_or_fail(user.id).await?.nickname, None);

        Ok(())
    })
    .await
}

#[model]
pub struct Member {
    pub id: i64,
    #[serde(skip)]
    pub password: Option<PasswordHash>,
}

/// A form's password field, as the hashing guide declares it.
#[derive(Fill)]
#[fills(Member)]
pub struct ChangePassword {
    pub password: Password,
}

#[derive(Fill)]
#[fills(User)]
pub struct SignUp {
    pub name: String,
    pub email: String,
    pub password: Password,
}

#[tokio::test]
async fn passwords_fill_optional_password_columns_with_their_hash() -> laravel::Result<()> {
    let app = app();

    app.scope(async || {
        create_tables().await?;
        db::default_connection()?
            .schema()
            .create("members", |table| {
                table.id();
                table.string("password").nullable();
            })
            .await?;
        let logged = Arc::new(Mutex::new(Vec::new()));
        db::listen({
            let logged = Arc::clone(&logged);
            move |query| logged.lock().unwrap().push(format!("{query:?}"))
        });

        let mut member = create!(Member { password: "secret" }).await?;
        assert!(laravel::hash::check("secret", member.password.as_ref().unwrap()).await);

        let password = "new-secret".to_string();
        update!(member { password: &password }).await?;
        let stored = Member::find_or_fail(member.id).await?.password.unwrap();
        assert!(laravel::hash::check("new-secret", &stored).await);

        // A form's `Password`, owned or borrowed...
        let form = ChangePassword {
            password: Password::from("plain-from-form"),
        };
        let mut member = create!(Member {
            password: form.password
        })
        .await?;
        assert!(laravel::hash::check("plain-from-form", member.password.as_ref().unwrap()).await);
        let password = Password::from("plain-borrowed-form");
        update!(member { password: &password }).await?;
        let stored = Member::find_or_fail(member.id).await?.password.unwrap();
        assert!(laravel::hash::check("plain-borrowed-form", &stored).await);
        assert!(!laravel::hash::check("plain-from-form", &stored).await);
        let input = ChangePassword {
            password: Password::from("plain-filled-form"),
        };
        update!(member { ..input }).await?;
        let stored = Member::find_or_fail(member.id).await?.password.unwrap();
        assert!(laravel::hash::check("plain-filled-form", &stored).await);

        // ...and for a password column that isn't optional...
        let form = SignUp {
            name: "Taylor".into(),
            email: "taylor@laravel.com".into(),
            password: Password::from("plain-sign-up"),
        };
        let mut user = create!(User { ..form }).await?;
        assert!(laravel::hash::check("plain-sign-up", &user.password).await);
        let password = Password::from("plain-owned");
        update!(user { password }).await?;
        assert!(laravel::hash::check("plain-owned", &User::find_or_fail(user.id).await?.password).await);
        let password = Password::from("plain-borrowed");
        update!(user { password: &password }).await?;
        assert!(laravel::hash::check("plain-borrowed", &User::find_or_fail(user.id).await?.password).await);
        let form = SignUp {
            name: "Abigail".into(),
            email: "abigail@laravel.com".into(),
            password: Password::from("plain-created"),
        };
        let abigail = create!(User {
            name: form.name,
            email: form.email,
            password: form.password
        })
        .await?;
        assert!(laravel::hash::check("plain-created", &abigail.password).await);

        let logged = logged.lock().unwrap();
        for plain in [
            "plain-from-form",
            "plain-borrowed-form",
            "plain-filled-form",
            "plain-sign-up",
            "plain-owned",
            "plain-borrowed",
            "plain-created",
        ] {
            assert!(!logged.iter().any(|query| query.contains(plain)), "{plain}: {logged:?}");
        }

        Ok(())
    })
    .await
}

#[model]
#[derive(PartialEq)]
pub struct Device {
    pub id: i64,
    pub token: Option<Vec<u8>>,
    pub score: Option<i64>,
    pub seen_at: Timestamp,
    pub verified_at: Option<Timestamp>,
}

#[tokio::test]
async fn zoned_times_and_optional_references_fill_their_columns() -> laravel::Result<()> {
    let app = app();
    app.travel_to(at("2026-11-03T09:00:00Z"));

    app.scope(async || {
        db::default_connection()?
            .schema()
            .create("devices", |table| {
                table.id();
                table.binary("token").nullable();
                table.big_integer("score").nullable();
                table.timestamp("seen_at");
                table.timestamp("verified_at").nullable();
            })
            .await?;

        let now = laravel::now();
        let verified = true;
        let score = Some(7);
        let token = b"abc".to_vec();
        let mut device = create!(Device {
            token: Some(token.as_slice()),
            score: score.as_ref(),
            seen_at: &now,
            verified_at: verified.then(laravel::now),
        })
        .await?;
        let expected = Device {
            id: device.id,
            token: Some(b"abc".to_vec()),
            score: Some(7),
            seen_at: at("2026-11-03T09:00:00Z"),
            verified_at: Some(at("2026-11-03T09:00:00Z")),
            ..device.clone()
        };
        assert_eq!(device, expected);
        assert_eq!(Device::find_or_fail(device.id).await?, expected);

        let later = at("2026-11-04T10:30:00Z");
        let zoned = later.in_tz("America/Chicago").unwrap();
        update!(device {
            token: None::<&[u8]>,
            score: None::<&i64>,
            verified_at: Some(&later),
        })
        .await?;
        assert_eq!(
            Device::find_or_fail(device.id).await?,
            Device {
                token: None,
                score: None,
                verified_at: Some(later),
                ..expected.clone()
            }
        );
        update!(device {
            seen_at: &zoned,
            verified_at: false.then(laravel::now),
        })
        .await?;
        assert_eq!(
            Device::find_or_fail(device.id).await?,
            Device {
                token: None,
                score: None,
                seen_at: later,
                verified_at: None,
                ..expected.clone()
            }
        );
        update!(device { verified_at: &zoned }).await?;
        assert_eq!(Device::find_or_fail(device.id).await?.verified_at, Some(later));

        // A literal `None` still clears a column that takes more than one kind of `Option`...
        update!(device {
            verified_at: None,
            token: None
        })
        .await?;
        let blank = create!(Device {
            token: None,
            score: None,
            seen_at: laravel::now(),
            verified_at: None,
        })
        .await?;
        assert_eq!(
            (device.verified_at, blank.token, blank.score, blank.verified_at),
            (None, None, None, None)
        );
        assert_eq!(Device::find_or_fail(device.id).await?.verified_at, None);

        Ok(())
    })
    .await
}

#[tokio::test]
async fn listed_fields_replace_the_values_of_the_input() -> laravel::Result<()> {
    let app = app();

    app.scope(async || {
        create_tables().await?;
        let mut user = create!(User {
            name: "Abigail",
            ..register("Taylor", "taylor@laravel.com")
        })
        .await?;
        assert_eq!(
            (user.name.as_str(), user.email.as_str()),
            ("Abigail", "taylor@laravel.com"),
            "`name` replaces the input's name, and the input still fills `email`"
        );

        let input = UpdateProfile {
            name: "Taylor Otwell".into(),
            handle: "taylor".into(),
        };
        update!(user {
            nickname: "otwell",
            ..input
        })
        .await?;
        assert_eq!(
            (user.name.as_str(), user.nickname.as_deref()),
            ("Taylor Otwell", Some("otwell"))
        );
        assert_eq!(User::find_or_fail(user.id).await?, user);

        let renamed = User::create()
            .name("Jess")
            .fill(register("James", "james@laravel.com"))
            .await?;
        assert_eq!(
            renamed.name, "James",
            "with the builder, a later `fill` replaces an earlier setter"
        );

        Ok(())
    })
    .await
}

#[test]
fn the_compile_time_check_names_the_relation_that_sets_a_missing_foreign_key() {
    let check = || {
        laravel::model::__require_columns(
            "create",
            <BlogPost as laravel::model::Model>::META.name,
            BlogPost::__REQUIRED,
            &["editor_id"],
        );
    };
    let message = *std::panic::catch_unwind(check)
        .unwrap_err()
        .downcast::<String>()
        .unwrap();
    assert_eq!(
        message,
        "can't create a `BlogPost` without `user` (or `user_id`) and `title`"
    );
}

#[tokio::test]
async fn a_create_without_required_columns_names_them_all_and_runs_no_query() -> laravel::Result<()> {
    let app = app();

    app.scope(async || {
        create_tables().await?;
        let (error, sql) = statements(async || Ok(User::create().nickname("taylor").await.unwrap_err())).await?;
        assert_eq!(
            error.to_string(),
            "can't create a `User` without `name`, `email`, and `password`"
        );
        assert_eq!(error.status(), 500);
        assert_eq!(sql, Vec::<String>::new());

        let error = create!(BlogPost {
            ..Retitle { title: "Hello".into() }
        })
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "can't create a `BlogPost` without `user` (or `user_id`)"
        );

        let error = Person::create().admin(true).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "can't create a `Person` without `slug`",
            "`create` generates a `Uuid` key"
        );
        assert_eq!(User::query().count().await? + BlogPost::query().count().await?, 0);

        Ok(())
    })
    .await
}

#[tokio::test]
async fn increment_adds_in_the_database_and_on_the_model() -> laravel::Result<()> {
    let app = app();

    app.travel_to(at("2026-11-03T09:00:00Z"));
    app.scope(async || {
        create_tables().await?;
        let mut user = create!(User {
            ..register("Taylor", "taylor@laravel.com")
        })
        .await?;
        app.travel_to(at("2026-11-03T09:05:00Z"));

        user.increment(User::votes, 5).await?;
        assert_eq!(user.votes, 5);
        assert_eq!(user.updated_at, at("2026-11-03T09:05:00Z"));
        user.decrement(User::votes, 2).await?;
        assert_eq!(user.votes, 3);
        assert_eq!(User::find_or_fail(user.id).await?, user);

        Ok(())
    })
    .await
}

#[tokio::test]
async fn update_arithmetic_writes_sql_arithmetic() -> laravel::Result<()> {
    let app = app();

    app.scope(async || {
        create_tables().await?;
        let mut user = create!(User {
            ..register("Taylor", "taylor@laravel.com")
        })
        .await?;
        let mut stale = user.clone();
        app.travel(laravel::time::ToSpan::minutes(5));

        update!(user { votes += 5, name: "Otwell" }).await?;
        assert_eq!((user.votes, user.name.as_str()), (5, "Otwell"));

        update!(stale { votes -= 2 }).await?;
        assert_eq!(stale.votes, -2, "the stale copy subtracts from the value it read");
        assert_eq!(
            User::find_or_fail(user.id).await?.votes,
            3,
            "the database subtracts from the value it holds"
        );

        user.update().votes(10).increment(User::votes, 1).await?;
        assert_eq!(user.votes, 11);
        assert_eq!(
            User::find_or_fail(user.id).await?.votes,
            11,
            "a column that the update also sets is written as the value"
        );

        user.update()
            .increment(User::votes, 1)
            .increment(User::votes, 2)
            .await?;
        assert_eq!(user.votes, 14);
        assert_eq!(
            User::find_or_fail(user.id).await?.votes,
            14,
            "both additions reach the row"
        );

        let taylor = User::query().filter(User::id.eq(user.id));
        taylor.update().votes(10).increment(User::votes, 1).await?;
        assert_eq!(
            User::find_or_fail(user.id).await?.votes,
            11,
            "a query update adds to the value it sets, as a model's update does"
        );
        taylor
            .update()
            .increment(User::votes, 1)
            .decrement(User::votes, 3)
            .await?;
        assert_eq!(User::find_or_fail(user.id).await?.votes, 9);

        Ok(())
    })
    .await
}

#[tokio::test]
async fn delete_destroy_and_refresh() -> laravel::Result<()> {
    let app = app();

    app.scope(async || {
        create_tables().await?;
        let taylor = create!(User {
            ..register("Taylor", "taylor@laravel.com")
        })
        .await?;
        let mut abigail = create!(User {
            ..register("Abigail", "abigail@laravel.com")
        })
        .await?;
        for (name, email) in [("James", "james@laravel.com"), ("Jess", "jess@laravel.com")] {
            create!(User {
                ..register(name, email)
            })
            .await?;
        }

        db::table("users")
            .filter(db::col("id").eq(abigail.id))
            .update(db::values! { votes: 7 })
            .await?;
        abigail.refresh().await?;
        assert_eq!(abigail.votes, 7);

        let id = taylor.id;
        taylor.delete().await?;
        assert_eq!(User::find(id).await?, None);
        assert_eq!(User::destroy([3, 4, 99]).await?, 2);
        assert_eq!(User::all().await?, [abigail.clone()]);

        abigail.clone().delete().await?;
        assert_eq!(abigail.fresh().await?, None);
        assert_eq!(abigail.refresh().await.unwrap_err().status(), 404);

        Ok(())
    })
    .await
}

#[tokio::test]
async fn uuid_keys_custom_tables_columns_and_connections() -> laravel::Result<()> {
    let app = app();

    app.scope(async || {
        create_tables().await?;
        let ada = create!(Person {
            slug: "ada",
            admin: true
        })
        .await?;

        assert_eq!(ada.uuid.get_version_num(), 7);
        assert_eq!((ada.slug.as_str(), ada.admin), ("ada", true));
        assert_eq!(Person::find(ada.uuid).await?, Some(ada.clone()));
        assert_eq!(Person::query().filter(Person::admin.eq(true)).count().await?, 1);
        let admins: Vec<bool> = db::connection("directory")?.table("people").pluck("is_admin").await?;
        assert_eq!(admins, [true]);
        assert!(
            db::table("people").count().await.is_err(),
            "the default connection has no people table"
        );

        Ok(())
    })
    .await
}

#[model(table = "teams")]
pub struct ProjectTeam {
    pub id: i64,
    pub name: String,
    #[has_many(foreign_key = "team_id")]
    pub projects: HasMany<TeamProject>,
}

#[model(table = "projects")]
pub struct TeamProject {
    pub id: i64,
    pub team_id: i64,
    pub name: String,
    #[belongs_to]
    pub team: BelongsTo<ProjectTeam>,
}

#[tokio::test]
async fn model_lists_load_relations_on_each_teams_connection() -> laravel::Result<()> {
    use laravel::model::ModelList;

    let app = app();
    app.scope(async || {
        for name in ["app", "directory"] {
            let connection = db::connection(name)?;
            connection
                .schema()
                .create("teams", |table| {
                    table.id();
                    table.string("name");
                })
                .await?;
            connection
                .schema()
                .create("projects", |table| {
                    table.id();
                    table.big_integer("team_id");
                    table.string("name");
                })
                .await?;
            connection
                .table("teams")
                .insert(db::values! { id: 1, name: name })
                .await?;
            connection
                .table("projects")
                .insert(db::values! { team_id: 1, name: name })
                .await?;
        }
        db::table("projects")
            .insert(db::values! { team_id: 1, name: "extra" })
            .await?;
        let local = ProjectTeam::find_or_fail(1).await?;
        let remote = ProjectTeam::query().connection("directory").find_or_fail(1).await?;
        db::table("teams").insert(db::values! { id: 2, name: "Other" }).await?;
        let other = ProjectTeam::find_or_fail(2).await?;
        let mut teams = [local, remote, other];
        let mut missing = teams.clone();

        teams.load_count(ProjectTeam::projects).await?;
        assert_eq!(teams[0].projects.count(), 2);
        assert_eq!(teams[1].projects.count(), 1);
        assert_eq!(teams[2].projects.count(), 0);

        let (_, sql) = statements(async || teams.load(ProjectTeam::projects).await).await?;
        assert_eq!(sql.len(), 2, "one query per connection");
        missing.load_missing(ProjectTeam::projects).await?;
        for loaded in [&teams, &missing] {
            assert_eq!(loaded[0].projects.len(), 2);
            assert_eq!(loaded[1].projects.len(), 1);
            assert_eq!(loaded[1].projects[0].name, "directory");
            assert!(loaded[2].projects.is_empty());
        }

        let team = ProjectTeam::find_or_fail(1).await?;
        let mut copies = [team.clone(), team];
        copies[1]
            .load(ProjectTeam::projects.query(|q| q.connection("directory")))
            .await?;
        copies
            .load_missing(ProjectTeam::projects.with(TeamProject::team))
            .await?;
        assert_eq!(copies[0].projects[0].team.name, "app");
        assert_eq!(copies[1].projects[0].team.name, "directory");

        Ok(())
    })
    .await
}

#[tokio::test]
async fn models_write_and_relate_on_the_connection_they_were_read_from() -> laravel::Result<()> {
    let app = app();

    app.scope(async || {
        create_tables().await?;
        let directory = db::connection("directory")?;
        directory
            .schema()
            .create("teams", |table| {
                table.id();
                table.string("name");
            })
            .await?;
        directory
            .schema()
            .create("projects", |table| {
                table.id();
                table.big_integer("team_id");
                table.string("name");
            })
            .await?;
        directory
            .table("teams")
            .insert(db::values! { id: 1, name: "Directory" })
            .await?;
        directory
            .table("projects")
            .insert(db::values! { team_id: 1, name: "Census" })
            .await?;

        let mut team = Team::query()
            .connection("directory")
            .find(1)
            .await?
            .expect("the directory has team 1");
        update!(team { name: "Renamed" }).await?;
        let names: Vec<String> = directory.table("teams").pluck("name").await?;
        assert_eq!(names, ["Renamed"]);
        assert_eq!(team.fresh().await?.map(|team| team.name), Some("Renamed".to_owned()));

        let mut atlas = team.projects().create().name("Atlas").await?;
        let projects: Vec<String> = team.projects().pluck(Project::name).await?;
        assert_eq!(projects, ["Census", "Atlas"]);
        update!(atlas { name: "Atlas 2" }).await?;
        let projects: Vec<String> = directory.table("projects").pluck("name").await?;
        assert_eq!(projects, ["Census", "Atlas 2"]);

        let teams = Team::query()
            .connection("directory")
            .with(Team::projects)
            .with_count(Team::projects)
            .get()
            .await?;
        assert_eq!(teams[0].projects.len(), 2);
        assert_eq!(serde_json::to_value(&teams[0])?["projects_count"], 2);
        team.load(Team::projects).await?;
        assert_eq!(team.projects.len(), 2);

        team.delete().await?;
        assert_eq!(directory.table("teams").count().await?, 0);
        assert_eq!(
            db::table("teams").count().await?,
            0,
            "the default connection has no teams"
        );

        Ok(())
    })
    .await
}

#[tokio::test]
async fn first_or_create_update_or_create_upsert_and_insert() -> laravel::Result<()> {
    let app = app();

    app.scope(async || {
        create_tables().await?;
        let taylor = User::first_or_create(
            User::email.eq("taylor@laravel.com"),
            register("Taylor", "taylor@laravel.com"),
        )
        .await?;
        let again = User::first_or_create(
            User::email.eq("taylor@laravel.com"),
            create!(User {
                name: "Someone else",
                email: "taylor@laravel.com",
                password: "secret"
            }),
        )
        .await?;
        assert_eq!(again, taylor);

        let updated = User::update_or_create(
            User::email.eq("taylor@laravel.com"),
            User::create().name("Taylor Otwell"),
        )
        .await?;
        assert_eq!((updated.id, updated.name.as_str()), (taylor.id, "Taylor Otwell"));
        assert_eq!(
            updated.password, taylor.password,
            "an update sets only the builder's columns"
        );
        let created =
            User::update_or_create(User::email.eq("jess@laravel.com"), register("Jess", "jess@laravel.com")).await?;
        assert_eq!(created.id, 2);

        let written = User::upsert(
            row!([
                User {
                    name: "Jess Archer",
                    email: "jess@laravel.com",
                    password: "secret"
                },
                User {
                    name: "James",
                    email: "james@laravel.com",
                    password: "secret"
                },
            ]),
            [User::email],
            (User::name,),
        )
        .await?;
        assert_eq!(written, 2);
        let names = User::query().order_by(User::id).pluck(User::name).await?;
        assert_eq!(names, ["Taylor Otwell", "Jess Archer", "James"]);
        let name = User::query().order_by(User::id.desc()).value(User::name).await?;
        assert_eq!(name.as_deref(), Some("James"));
        assert_eq!(
            User::query().value(User::nickname).await?,
            Some(None),
            "a NULL is `Some(None)`"
        );

        let (inserted, sql) = statements(async || {
            User::insert([
                row!(User {
                    name: "Nuno",
                    email: "nuno@laravel.com",
                    password: "secret"
                }),
                row!(User {
                    ..register("Abigail", "abigail@laravel.com")
                }),
            ])
            .await
        })
        .await?;
        assert_eq!(
            (inserted, sql.len()),
            (2, 1),
            "one statement inserts every row: {sql:#?}"
        );
        let nuno = User::first_where(User::email.eq("nuno@laravel.com")).await?.unwrap();
        assert!(
            laravel::hash::check("secret", &nuno.password).await,
            "a row hashes its password as a create does"
        );
        let (inserted, sql) = statements(async || User::insert(Vec::<UserRow>::new()).await).await?;
        assert_eq!((inserted, sql), (0, Vec::<String>::new()), "no rows run no query");

        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_replica_creates_a_row_with_the_columns_but_the_key_and_timestamps() -> laravel::Result<()> {
    let app = app();
    app.travel_to(at("2026-11-03T09:00:00Z"));

    app.scope(async || {
        create_tables().await?;
        let mut taylor = create!(User {
            nickname: "otwell",
            ..register("Taylor", "taylor@laravel.com")
        })
        .await?;
        update!(taylor { votes: 5 }).await?;
        app.travel_to(at("2026-11-04T10:00:00Z"));

        let copy = create!(User {
            email: "copy@laravel.com",
            ..taylor.replicate()
        })
        .await?;
        assert_eq!(copy.id, 2);
        assert_eq!(
            (copy.name.as_str(), copy.email.as_str(), copy.nickname.as_deref()),
            ("Taylor", "copy@laravel.com", Some("otwell"))
        );
        assert_eq!(copy.votes, 5, "a `#[default]` column keeps the original's value");
        assert_eq!(copy.password, taylor.password, "the hash is copied, not hashed again");
        assert_eq!(copy.created_at, at("2026-11-04T10:00:00Z"));
        assert_eq!(copy.updated_at, at("2026-11-04T10:00:00Z"));

        let fresh = create!(User {
            email: "fresh@laravel.com",
            ..taylor.replicate().except((User::votes, User::nickname))
        })
        .await?;
        assert_eq!(
            (fresh.votes, fresh.nickname),
            (0, None),
            "the database default and NULL"
        );

        let error = create!(User {
            ..taylor.replicate().except([User::email])
        })
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "can't create a `User` without `email`");
        assert_eq!(User::find(taylor.id).await?, Some(taylor));
        assert_eq!(User::query().count().await?, 3);

        let ada = create!(Person {
            slug: "ada",
            admin: true
        })
        .await?;
        let grace = create!(Person {
            slug: "grace",
            ..ada.replicate()
        })
        .await?;
        assert_ne!(grace.uuid, ada.uuid, "`create` generates a new `Uuid` key");
        assert!(grace.admin);

        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_replica_holds_none_of_the_relations_the_original_loaded() -> laravel::Result<()> {
    let app = app();

    app.scope(async || {
        create_tables().await?;
        let taylor = create!(User {
            ..register("Taylor", "taylor@laravel.com")
        })
        .await?;
        let mut post = create!(BlogPost {
            title: "Hello",
            user: &taylor
        })
        .await?;
        post.load(BlogPost::user).await?;

        let copy = BlogPost::create().fill(post.replicate()).title("Copy").await?;
        assert_eq!((copy.user_id, copy.title.as_str()), (taylor.id, "Copy"));
        assert!(!copy.user.is_loaded());
        assert!(post.user.is_loaded());

        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_joined_query_returns_the_models_own_columns() -> laravel::Result<()> {
    let app = app();

    app.scope(async || {
        create_tables().await?;
        create!(User {
            ..register("Taylor", "taylor@laravel.com")
        })
        .await?;
        let abigail = create!(User {
            ..register("Abigail", "abigail@laravel.com")
        })
        .await?;
        let post = create!(BlogPost {
            user: &abigail,
            title: "Hello"
        })
        .await?;

        let posts = BlogPost::query()
            .join("users", User::id.eq(BlogPost::user_id))
            .filter(User::name.eq("Abigail"))
            .get()
            .await?;
        let keys: Vec<(i64, i64)> = posts.iter().map(|post| (post.id, post.user_id)).collect();
        assert_eq!(
            keys,
            [(post.id, abigail.id)],
            "`users`.`id` doesn't replace the post's key"
        );

        Ok(())
    })
    .await
}

/// A model whose `creating` hook commits a competing row on another connection before a "Late"
/// insert, as a concurrent request would between `first_or_create`'s lookup and its insert.
#[model(hooks)]
#[derive(PartialEq)]
pub struct Contestant {
    pub id: i64,
    pub name: String,
    pub email: String,
}

impl Hooks for Contestant {
    async fn creating(contestant: &mut Draft<Self>) -> laravel::Result<()> {
        if contestant.get(Contestant::name).is_some_and(|name| name == "Late") {
            db::connection("directory")?
                .table("contestants")
                .insert(db::values! { name: "Winner", email: "taylor@laravel.com" })
                .await?;
        }
        Ok(())
    }
}

/// Inside a transaction, `first_or_create` loses a race with a row another connection commits
/// between its lookup and its insert, and returns that row.
async fn first_or_create_race(url: String) -> laravel::Result<()> {
    let app = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(move |config, _| {
            config.database.default = "app".into();
            config
                .database
                .add_connection("app", ConnectionConfig::new(url.clone()));
            config.database.add_connection("directory", ConnectionConfig::new(url));
        })
        .create();

    app.scope(async || {
        let connection = db::default_connection()?;
        connection.schema().drop_if_exists("contestants").await?;
        connection
            .schema()
            .create("contestants", |table| {
                table.id();
                table.string("name");
                table.string("email").unique();
            })
            .await?;

        let found = db::transaction(async |_| {
            let found = Contestant::first_or_create(
                Contestant::email.eq("taylor@laravel.com"),
                create!(Contestant { name: "Late", .. }),
            )
            .await?;
            create!(Contestant {
                name: "After",
                email: "after@laravel.com"
            })
            .await?;
            Ok(found)
        })
        .await?;

        assert_eq!(
            found.name, "Winner",
            "the insert loses the race and returns the committed row"
        );
        assert_eq!(
            Contestant::query()
                .order_by(Contestant::id)
                .pluck(Contestant::name)
                .await?,
            ["Winner", "After"],
            "the violation rolls back only its savepoint, so the transaction goes on and commits"
        );

        Ok(())
    })
    .await
}

#[cfg(feature = "database-postgres")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_POSTGRES_URL pointing to a disposable database"]
async fn first_or_create_returns_a_row_another_connection_committed_inside_a_postgres_transaction()
-> laravel::Result<()> {
    first_or_create_race(std::env::var("LARAVEL_TEST_POSTGRES_URL")?).await
}

#[cfg(feature = "database-mysql")]
#[tokio::test]
#[ignore = "requires LARAVEL_TEST_MYSQL_URL pointing to a disposable MySQL or MariaDB database"]
async fn first_or_create_returns_a_row_another_connection_committed_inside_a_mysql_transaction() -> laravel::Result<()>
{
    first_or_create_race(crate::support::mysql_or_mariadb_url().await?).await
}

#[tokio::test]
async fn first_or_create_and_update_or_create_read_from_the_writer() -> laravel::Result<()> {
    let directory = tempfile::tempdir()?;
    let base = directory.path().to_owned();
    let app = Application::configure()
        .replace_env(laravel::config::Env::default())
        .with_config(move |config, _| {
            config.app.base_path = base;
            config.database.default = "primary".into();
            let mut primary = ConnectionConfig::new("sqlite://unused/never.sqlite");
            primary.write = Some(Endpoint::new("sqlite://writer.sqlite?mode=rwc"));
            primary.read = Some(Endpoint::new("sqlite://reader.sqlite?mode=rwc"));
            config.database.add_connection("primary", primary);
            config
                .database
                .add_connection("writer", ConnectionConfig::new("sqlite://writer.sqlite?mode=rwc"));
            config
                .database
                .add_connection("reader", ConnectionConfig::new("sqlite://reader.sqlite?mode=rwc"));
        })
        .create();

    app.scope(async || {
        for name in ["writer", "reader"] {
            db::connection(name)?
                .schema()
                .create("contestants", |table| {
                    table.id();
                    table.string("name");
                    table.string("email").unique();
                })
                .await?;
        }
        db::connection("writer")?
            .table("contestants")
            .insert(db::values! { name: "Primary", email: "stale@laravel.com" })
            .await?;
        db::connection("reader")?
            .table("contestants")
            .insert(db::values! { name: "Replica", email: "stale@laravel.com" })
            .await?;
        db::connection("writer")?
            .table("contestants")
            .insert(db::values! { name: "WriterOnly", email: "writer-only@laravel.com" })
            .await?;
        db::connection("writer")?
            .table("contestants")
            .insert(db::values! { name: "UpdateOnly", email: "update-only@laravel.com" })
            .await?;
        Ok::<_, laravel::Error>(())
    })
    .await?;

    app.scope(async || {
        let stale = Contestant::query()
            .filter(Contestant::email.eq("stale@laravel.com"))
            .first()
            .await?
            .expect("replica row");
        assert_eq!(stale.name, "Replica");
        Ok::<_, laravel::Error>(())
    })
    .await?;

    app.scope(async || {
        let found = Contestant::first_or_create(
            Contestant::email.eq("stale@laravel.com"),
            create!(Contestant { name: "Ignored", .. }),
        )
        .found_or_created()
        .await?;
        assert!(!found.was_created());
        assert_eq!(found.model().name, "Primary");
        Ok::<_, laravel::Error>(())
    })
    .await?;

    app.scope(async || {
        let found = Contestant::first_or_create(
            Contestant::name.eq("WriterOnly"),
            create!(Contestant {
                email: "duplicate@laravel.com",
                ..
            }),
        )
        .found_or_created()
        .await?;
        assert!(!found.was_created());
        assert_eq!(found.model().email, "writer-only@laravel.com");
        let count = db::connection("writer")?
            .table("contestants")
            .filter(db::col("name").eq("WriterOnly"))
            .count()
            .await?;
        assert_eq!(count, 1);
        Ok::<_, laravel::Error>(())
    })
    .await?;

    // Loading from the writer ensures dirty checking doesn't skip reverting to the replica's value...
    app.scope(async || {
        let updated = Contestant::update_or_create(
            Contestant::email.eq("stale@laravel.com"),
            create!(Contestant { name: "Replica", .. }),
        )
        .found_or_created()
        .await?;
        assert!(!updated.was_created());
        assert_eq!(updated.model().name, "Replica");
        let on_writer: Option<String> = db::connection("writer")?
            .table("contestants")
            .filter(db::col("email").eq("stale@laravel.com"))
            .value("name")
            .await?;
        assert_eq!(on_writer.as_deref(), Some("Replica"));
        Ok::<_, laravel::Error>(())
    })
    .await?;

    app.scope(async || {
        let updated = Contestant::update_or_create(
            Contestant::name.eq("UpdateOnly"),
            create!(Contestant {
                email: "update-only-new@laravel.com",
                ..
            }),
        )
        .found_or_created()
        .await?;
        assert!(!updated.was_created());
        assert_eq!(updated.model().email, "update-only-new@laravel.com");
        let count = db::connection("writer")?
            .table("contestants")
            .filter(db::col("name").eq("UpdateOnly"))
            .count()
            .await?;
        assert_eq!(count, 1);
        Ok::<_, laravel::Error>(())
    })
    .await?;

    app.scope(async || {
        let rollback: laravel::Result<()> = db::transaction(async |_| {
            let in_tx = create!(Contestant {
                name: "InTx",
                email: "in-tx@laravel.com",
            })
            .await?;
            let found = Contestant::first_or_create(
                Contestant::email.eq("in-tx@laravel.com"),
                create!(Contestant { name: "Ignored", .. }),
            )
            .found_or_created()
            .await?;
            assert!(!found.was_created());
            assert_eq!(found.model().id, in_tx.id);
            assert_eq!(found.model().name, "InTx");

            let updated = Contestant::update_or_create(
                Contestant::email.eq("in-tx@laravel.com"),
                create!(Contestant {
                    name: "InTxUpdated",
                    ..
                }),
            )
            .found_or_created()
            .await?;
            assert!(!updated.was_created());
            assert_eq!(updated.model().name, "InTxUpdated");

            let created = Contestant::first_or_create(
                Contestant::email.eq("tx-created@laravel.com"),
                create!(Contestant { name: "TxCreated", .. }),
            )
            .found_or_created()
            .await?;
            assert!(created.was_created());

            Err(laravel::Error::msg("rollback"))
        })
        .await;
        assert!(rollback.is_err());

        for email in ["in-tx@laravel.com", "tx-created@laravel.com"] {
            let exists = db::connection("writer")?
                .table("contestants")
                .filter(db::col("email").eq(email))
                .exists()
                .await?;
            assert!(!exists, "{email} should have rolled back");
        }
        Ok::<_, laravel::Error>(())
    })
    .await
}

#[tokio::test]
async fn fresh_refresh_and_update_values_read_from_the_writer() -> laravel::Result<()> {
    let directory = tempfile::tempdir()?;
    let base = directory.path().to_owned();
    let app = Application::configure()
        .replace_env(laravel::config::Env::default())
        .with_config(move |config, _| {
            config.app.base_path = base;
            config.database.default = "primary".into();
            let mut primary = ConnectionConfig::new("sqlite://unused/never.sqlite");
            primary.write = Some(Endpoint::new("sqlite://writer.sqlite?mode=rwc"));
            primary.read = Some(Endpoint::new("sqlite://reader.sqlite?mode=rwc"));
            config.database.add_connection("primary", primary);
            let mut non_sticky = ConnectionConfig::new("sqlite://unused/never.sqlite");
            non_sticky.write = Some(Endpoint::new("sqlite://writer.sqlite?mode=rwc"));
            non_sticky.read = Some(Endpoint::new("sqlite://reader.sqlite?mode=rwc"));
            non_sticky.sticky = false;
            config.database.add_connection("non_sticky", non_sticky);
            config
                .database
                .add_connection("writer", ConnectionConfig::new("sqlite://writer.sqlite?mode=rwc"));
            config
                .database
                .add_connection("reader", ConnectionConfig::new("sqlite://reader.sqlite?mode=rwc"));
        })
        .create();

    app.scope(async || {
        for (name, contestant, team, project) in [
            ("writer", "Primary", "Primary Team", "Primary Project"),
            ("reader", "Replica", "Replica Team", "Replica Project"),
        ] {
            let connection = db::connection(name)?;
            connection
                .schema()
                .create("contestants", |table| {
                    table.id();
                    table.string("name");
                    table.string("email").unique();
                })
                .await?;
            connection
                .schema()
                .create("teams", |table| {
                    table.id();
                    table.string("name");
                })
                .await?;
            connection
                .schema()
                .create("projects", |table| {
                    table.id();
                    table.integer("team_id");
                    table.string("name");
                })
                .await?;
            connection
                .table("contestants")
                .insert(db::values! { name: contestant, email: "taylor@laravel.com" })
                .await?;
            connection.table("teams").insert(db::values! { name: team }).await?;
            connection
                .table("projects")
                .insert(db::values! { team_id: 1, name: project })
                .await?;
        }
        db::connection("writer")?
            .table("projects")
            .insert(db::values! { team_id: 1, name: "Writer Only Project" })
            .await?;
        Ok::<_, laravel::Error>(())
    })
    .await?;

    // Fresh scope with default `sticky = true`: no write has run in this request yet, so plain
    // reads hit the lagging replica while `fresh`, `refresh`, and `use_write_connection().with(..)`
    // must read from the writer.
    app.scope(async || {
        let mut contestant = Contestant::query().find_or_fail(1).await?;
        assert_eq!(contestant.name, "Replica");

        let fresh = contestant.fresh().await?.map(|fresh| fresh.name);
        assert_eq!(fresh.as_deref(), Some("Primary"), "`fresh` reads the writer's row");

        contestant.name = "Edited".to_owned();
        contestant.refresh().await?;
        assert_eq!(contestant.name, "Primary", "`refresh` reads the writer's row");

        let mut team = Team::query().with(Team::projects).find_or_fail(1).await?;
        assert_eq!(team.name, "Replica Team");
        assert_eq!(
            team.projects
                .iter()
                .map(|project| project.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Replica Project"]
        );

        team.refresh().await?;
        assert_eq!(team.name, "Primary Team", "`refresh` reloads the model from the writer");
        assert_eq!(
            team.projects
                .iter()
                .map(|project| project.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Primary Project", "Writer Only Project"],
            "`refresh` reloads loaded relations from the writer"
        );
        assert!(!team.open_projects.is_loaded());

        let eager = Team::query()
            .use_write_connection()
            .with(Team::projects)
            .with_count(Team::projects)
            .find_or_fail(1)
            .await?;
        assert_eq!(eager.name, "Primary Team");
        assert_eq!(
            eager
                .projects
                .iter()
                .map(|project| project.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Primary Project", "Writer Only Project"],
            "`use_write_connection` propagates to eager-loaded relations"
        );
        assert_eq!(eager.projects.count(), 2);
        Ok::<_, laravel::Error>(())
    })
    .await?;

    // With `sticky = false`, `update_values` also reloads the row it just wrote from the writer.
    app.scope(async || {
        let mut contestant = Contestant::query()
            .connection("non_sticky")
            .use_write_connection()
            .find_or_fail(1)
            .await?;
        contestant.update_values(db::values! { name: "Updated" }).await?;
        assert_eq!(contestant.name, "Updated", "`update_values` reloads the row it wrote");
        Ok(())
    })
    .await
}

#[derive(Clone, Debug, Authenticatable)]
pub struct Account {
    id: i64,
    password: Option<PasswordHash>,
    remember_token: Option<RememberToken>,
}

struct Accounts;

impl UserProvider for Accounts {
    type User = Account;

    async fn find(&self, id: &i64) -> laravel::Result<Option<Account>> {
        Ok(Some(Account {
            id: *id,
            password: None,
            remember_token: None,
        }))
    }

    async fn find_for_login(&self, _: &str) -> laravel::Result<Option<Account>> {
        Ok(None)
    }

    async fn update_password(&self, _: &Account, _: &PasswordHash) -> laravel::Result<()> {
        Ok(())
    }

    async fn update_remember_token(&self, _: &Account, _: &str) -> laravel::Result<()> {
        Ok(())
    }
}

struct BlogPostPolicy;

#[policy]
impl BlogPostPolicy {
    fn update(account: &Account, post: &BlogPost) -> Access {
        if account.id == post.user_id {
            Access::allow()
        } else {
            Access::deny("You do not own this post.")
        }
    }
}

fn account(id: i64) -> Account {
    Account {
        id,
        password: None,
        remember_token: None,
    }
}

#[tokio::test]
async fn handlers_take_models_bound_by_their_route_key() -> laravel::Result<()> {
    let app = app();
    app.scope(async || {
        create_tables().await?;
        create!(User {
            ..register("Taylor", "taylor@laravel.com")
        })
        .await?;
        create!(Person {
            slug: "ada",
            admin: false
        })
        .await?;

        Ok::<_, laravel::Error>(())
    })
    .await?;

    app.get("/users/1").await.assert_ok().assert_see("Taylor");
    app.get("/users/2").await.assert_not_found();
    app.get("/users/taylor").await.assert_not_found();
    app.get("/people/ada").await.assert_ok().assert_see("ada");
    app.get("/people/grace").await.assert_not_found();

    Ok(())
}

#[tokio::test]
async fn models_are_route_parameters_by_their_route_key() -> laravel::Result<()> {
    let app = app();
    app.scope(async || {
        create_tables().await?;
        create!(User {
            ..register("Taylor", "taylor@laravel.com")
        })
        .await?;
        let post = create!(BlogPost {
            user_id: 1,
            title: "Hello"
        })
        .await?;
        let ada = create!(Person {
            slug: "ada",
            admin: false
        })
        .await?;

        assert_eq!(laravel::url::route(retitle, &post)?, "http://localhost/blog-posts/1");
        assert_eq!(laravel::url::route(show_person, &ada)?, "http://localhost/people/ada");

        Ok(())
    })
    .await
}

fn record_selects(selects: &Arc<Mutex<Vec<String>>>) {
    let selects = Arc::clone(selects);
    db::listen(move |query| {
        if query.sql.starts_with("select") {
            selects.lock().unwrap().push(query.sql.clone());
        }
    });
}

#[tokio::test]
async fn a_nested_model_binds_only_when_it_belongs_to_the_earlier_parameters_model() -> laravel::Result<()> {
    let app = app();
    let selects = Arc::new(Mutex::new(Vec::new()));
    app.scope(async || {
        create_tables().await?;
        create!(User {
            ..register("Taylor", "taylor@laravel.com")
        })
        .await?;
        create!(User {
            ..register("Abigail", "abigail@laravel.com")
        })
        .await?;
        create!(BlogPost {
            user_id: 1,
            title: "Taylor's post"
        })
        .await?;
        create!(BlogPost {
            user_id: 2,
            title: "Abigail's post"
        })
        .await?;
        db::table("blog_posts").update(db::values! { editor_id: 2 }).await?;
        let ada = create!(Person {
            slug: "ada",
            admin: false
        })
        .await?;
        let grace = create!(Person {
            slug: "grace",
            admin: false
        })
        .await?;
        create!(Badge {
            person: &ada,
            name: "Pioneer"
        })
        .await?;
        create!(Badge {
            person: &grace,
            name: "Admiral"
        })
        .await?;
        record_selects(&selects);

        Ok::<_, laravel::Error>(())
    })
    .await?;

    app.get("/users/1/posts/1")
        .await
        .assert_ok()
        .assert_see("Taylor: Taylor's post");
    assert_eq!(
        selects.lock().unwrap().len(),
        2,
        "the user is read once, for the handler and the post's scope"
    );
    app.get("/users/1/posts/2").await.assert_not_found();
    app.get("/users/2/posts/1").await.assert_not_found();
    app.get("/users/1/posts/3").await.assert_not_found();
    app.get("/users/3/posts/1").await.assert_not_found();
    app.get("/posts/2").await.assert_ok().assert_see("Abigail's post");
    app.get("/any/users/1/posts/2")
        .await
        .assert_ok()
        .assert_see("Taylor: Abigail's post");
    app.get("/scoped/users/1/posts/2").await.assert_not_found();
    app.get("/scoped/users/1/posts/1").await.assert_ok();
    app.get("/scoped/unscoped/users/1/posts/2")
        .await
        .assert_ok()
        .assert_see("Taylor: Abigail's post");
    app.get("/users/1/blog-posts/1")
        .await
        .assert_ok()
        .assert_see("Taylor: Taylor's post");
    app.get("/users/1/blog-posts/2").await.assert_not_found();
    app.get("/scoped/users/1/blog-posts/2")
        .await
        .assert_ok()
        .assert_see("Taylor: Abigail's post");
    app.get("/archive/emails/taylor@laravel.com/posts/Abigail's%20post")
        .await
        .assert_ok()
        .assert_see("Taylor: Abigail's post");
    app.get("/archive/scoped/users/1/posts/2").await.assert_not_found();
    app.get("/people/ada/badges/1")
        .await
        .assert_ok()
        .assert_see("ada: Pioneer");
    app.get("/people/ada/badges/2").await.assert_not_found();

    Ok(())
}

#[tokio::test]
async fn a_route_finds_a_model_by_the_field_its_parameter_names() -> laravel::Result<()> {
    let app = app();
    let selects = Arc::new(Mutex::new(Vec::new()));
    let (taylor, post) = app
        .scope(async || {
            create_tables().await?;
            let taylor = create!(User {
                nickname: Some("otwell"),
                ..register("Taylor", "taylor@laravel.com")
            })
            .await?;
            create!(User {
                ..register("Abigail", "abigail@laravel.com")
            })
            .await?;
            let post = create!(BlogPost {
                user_id: 1,
                title: "Hello"
            })
            .await?;
            create!(BlogPost {
                user_id: 2,
                title: "Abigail's"
            })
            .await?;
            record_selects(&selects);

            Ok::<_, laravel::Error>((taylor, post))
        })
        .await?;

    app.get("/emails/taylor@laravel.com")
        .await
        .assert_ok()
        .assert_see("Taylor");
    app.get("/emails/1").await.assert_not_found();
    app.get("/nicknames/otwell").await.assert_ok().assert_see("Taylor");
    selects.lock().unwrap().clear();

    app.get("/emails/taylor@laravel.com/posts/Hello")
        .await
        .assert_ok()
        .assert_see("Taylor: Hello");
    assert_eq!(selects.lock().unwrap().len(), 2, "the user is read once");
    app.get("/emails/taylor@laravel.com/posts/Abigail's")
        .await
        .assert_not_found();
    app.get("/emails/abigail@laravel.com/posts/Abigail's")
        .await
        .assert_ok()
        .assert_see("Abigail: Abigail's");

    let unknown = app.get("/missing/taylor").await;
    unknown.assert_internal_server_error();
    let message = unknown.error().unwrap().to_string();
    assert!(message.contains("`User` has no `handle` field"), "{message}");
    let unroutable = app.get("/joined/2026").await;
    unroutable.assert_internal_server_error();
    let message = unroutable.error().unwrap().to_string();
    assert!(
        message.contains("a route can't name `User`'s `created_at` field"),
        "{message}"
    );

    app.scope(async || {
        assert_eq!(
            laravel::url::route(show_author, &taylor)?,
            "http://localhost/emails/taylor%40laravel.com"
        );
        assert_eq!(
            laravel::url::route(author_post, (&taylor, &post))?,
            "http://localhost/emails/taylor%40laravel.com/posts/Hello"
        );
        assert_eq!(
            laravel::url::route(author_post, ("abigail@laravel.com", "Hi"))?,
            "http://localhost/emails/abigail%40laravel.com/posts/Hi"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_nested_model_binds_through_the_parents_relationships() -> laravel::Result<()> {
    let app = app();
    let selects = Arc::new(Mutex::new(Vec::new()));
    app.scope(async || {
        create_tables().await?;
        let taylor = create!(User {
            ..register("Taylor", "taylor@laravel.com")
        })
        .await?;
        create!(User {
            ..register("Abigail", "abigail@laravel.com")
        })
        .await?;
        let laravel = create!(Team { name: "Laravel" }).await?;
        create!(Team { name: "Forge" }).await?;
        laravel.members().attach(&taylor).await?;
        create!(Project {
            team_id: 1,
            name: "Framework"
        })
        .await?;
        create!(Project {
            team_id: 2,
            name: "Servers"
        })
        .await?;
        create!(Post {
            author: &taylor,
            title: "Taylor's post"
        })
        .await?;
        create!(Post {
            author_id: 2,
            title: "Abigail's post"
        })
        .await?;
        create!(BlogPost {
            user_id: 1,
            title: "launch"
        })
        .await?;
        create!(BlogPost {
            user_id: 2,
            title: "abigail"
        })
        .await?;
        record_selects(&selects);

        Ok::<_, laravel::Error>(())
    })
    .await?;

    app.get("/teams/1/members/1")
        .await
        .assert_ok()
        .assert_see("Laravel: Taylor");
    let selects_for_member = std::mem::take(&mut *selects.lock().unwrap());
    assert_eq!(
        selects_for_member.len(),
        2,
        "the team is read once: {selects_for_member:?}"
    );
    app.get("/teams/1/members/2").await.assert_not_found();
    app.get("/teams/2/members/1").await.assert_not_found();
    app.get("/teams/3/members/1").await.assert_not_found();
    app.get("/any/teams/2/members/1")
        .await
        .assert_ok()
        .assert_see("Forge: Taylor");

    app.get("/teams/1/projects/1")
        .await
        .assert_ok()
        .assert_see("Laravel: Framework");
    app.get("/teams/1/projects/2").await.assert_not_found();
    app.get("/teams/2/projects/2")
        .await
        .assert_ok()
        .assert_see("Forge: Servers");

    app.get("/authors/1/posts/1")
        .await
        .assert_ok()
        .assert_see("Taylor: Taylor's post");
    app.get("/authors/1/posts/2").await.assert_not_found();
    app.get("/authors/2/posts/2")
        .await
        .assert_ok()
        .assert_see("Abigail: Abigail's post");

    for path in [
        "/teams/1/blog-posts/1",
        "/bound/teams/1/blog-posts/1",
        "/result/teams/1/blog-posts/1",
        "/teams/1/blog/launch",
    ] {
        let unrelated = app.get(path).await;
        unrelated.assert_internal_server_error();
        let message = unrelated.error().unwrap().to_string();
        assert!(
            message.contains("can't scope `{blog_post}` to `{team}`: no relationship connects `BlogPost` to `Team`"),
            "{path}: {message}"
        );
        assert!(message.contains("without_scoped_bindings()"), "{path}: {message}");
    }
    app.get("/unscoped/teams/1/blog/launch")
        .await
        .assert_ok()
        .assert_see("Laravel: launch");
    app.get("/plain/engineering/blog-posts/1")
        .await
        .assert_ok()
        .assert_see("engineering: launch");
    app.get("/locales/en/blog-posts/1")
        .await
        .assert_ok()
        .assert_see("launch");
    app.get("/locales/en/blog-posts/999").await.assert_not_found();
    app.get("/users/1/only-posts/1").await.assert_ok().assert_see("launch");
    app.get("/users/1/only-posts/2").await.assert_not_found();

    let ambiguous = app.get("/teams/1/tasks/1").await;
    ambiguous.assert_internal_server_error();
    let message = ambiguous.error().unwrap().to_string();
    assert!(
        message
            .contains("can't tell how `{task}` belongs to `{team}`: through `Team::open_projects` or `Team::projects`"),
        "{message}"
    );

    Ok(())
}

#[tokio::test]
async fn a_policy_and_the_handler_share_one_lookup_of_the_bound_model() -> laravel::Result<()> {
    let app = app();
    let selects = Arc::new(Mutex::new(Vec::new()));
    app.scope(async || {
        create_tables().await?;
        create!(BlogPost {
            user_id: 1,
            title: "Hello"
        })
        .await?;
        record_selects(&selects);

        Ok::<_, laravel::Error>(())
    })
    .await?;

    app.put("/blog-posts/1")
        .acting_as(&account(2))
        .json(json!({ "title": "Mine now" }))
        .await
        .assert_forbidden()
        .assert_json_path("message", "You do not own this post.");
    selects.lock().unwrap().clear();

    app.put("/blog-posts/1")
        .acting_as(&account(1))
        .json(json!({ "title": "Hello, world" }))
        .await
        .assert_ok()
        .assert_see("Hello, world");
    assert_eq!(
        selects.lock().unwrap().len(),
        1,
        "`authorize` and the handler share one lookup"
    );
    app.put("/blog-posts/2")
        .acting_as(&account(1))
        .json(json!({ "title": "Hello" }))
        .await
        .assert_not_found();

    let title = app
        .scope(async || Ok::<_, laravel::Error>(BlogPost::find_or_fail(1).await?.title))
        .await?;
    assert_eq!(title, "Hello, world");

    Ok(())
}

#[tokio::test]
async fn an_update_keeps_an_updated_at_that_the_code_sets() -> laravel::Result<()> {
    app()
        .scope(async || {
            create_tables().await?;
            let mut user = create!(User {
                ..register("Taylor", "taylor@example.com")
            })
            .await?;
            let imported: Timestamp = "2020-01-01T00:00:00Z".parse().unwrap();

            update!(user {
                name: "Taylor Otwell",
                updated_at: imported
            })
            .await?;

            assert_eq!(user.updated_at, imported);
            assert_eq!(user.fresh().await?.map(|user| user.updated_at), Some(imported));

            update!(user {
                name: "Taylor O.",
                updated_at: imported
            })
            .await?;

            assert_eq!(user.updated_at, imported);
            assert_eq!(user.fresh().await?.map(|user| user.updated_at), Some(imported));
            Ok(())
        })
        .await
}

#[tokio::test]
async fn query_writes_of_a_model_set_updated_at() -> laravel::Result<()> {
    let app = app();
    app.travel_to(at("2026-11-03T09:00:00Z"));

    app.scope(async || {
        create_tables().await?;
        let user = create!(User {
            ..register("Taylor", "taylor@laravel.com")
        })
        .await?;
        app.travel_to(at("2026-11-03T10:00:00.5Z"));
        let taylor = User::query().filter(User::id.eq(user.id));

        let updated = update!(taylor { name: "Taylor Otwell" }).await?;
        assert_eq!(updated, 1);
        let updated_at = async || Ok::<_, laravel::Error>(User::find_or_fail(user.id).await?.updated_at);
        assert_eq!(updated_at().await?, at("2026-11-03T10:00:00.5Z"));

        let imported = at("2020-01-01T00:00:00Z");
        update!(taylor { updated_at: imported }).await?;
        assert_eq!(updated_at().await?, imported, "the values' updated_at is kept");

        taylor.increment(User::votes, 2).await?;
        taylor.decrement(User::votes, 1).await?;
        assert_eq!(updated_at().await?, at("2026-11-03T10:00:00.5Z"));
        assert_eq!(User::find_or_fail(user.id).await?.votes, 1);

        app.travel_to(at("2026-11-03T10:30:00Z"));
        let updated = taylor
            .update_values(db::values! { votes: db::col("votes") * 3 })
            .await?;
        assert_eq!(updated, 1);
        assert_eq!(User::find_or_fail(user.id).await?.votes, 3);
        assert_eq!(
            updated_at().await?,
            at("2026-11-03T10:30:00Z"),
            "untyped values set updated_at"
        );
        taylor.update_values(db::values! { updated_at: imported }).await?;
        assert_eq!(updated_at().await?, imported, "the values' updated_at is kept");
        let (updated, sql) = statements(async || taylor.update_values(db::Values::new()).await).await?;
        assert_eq!((updated, sql), (0, Vec::<String>::new()), "no values run no query");

        app.travel_to(at("2026-11-03T11:00:00Z"));
        User::upsert(
            row!([
                User {
                    name: "Taylor",
                    email: "taylor@laravel.com",
                    password: "x"
                },
                User {
                    name: "Jess",
                    email: "jess@laravel.com",
                    password: "x"
                },
            ]),
            [User::email],
            [User::name],
        )
        .await?;
        let jess = User::first_where(User::email.eq("jess@laravel.com")).await?.unwrap();
        assert_eq!(
            (jess.created_at, jess.updated_at),
            (at("2026-11-03T11:00:00Z"), at("2026-11-03T11:00:00Z"))
        );
        assert_eq!(
            updated_at().await?,
            at("2026-11-03T11:00:00Z"),
            "the conflicting row's updated_at"
        );

        app.travel_to(at("2026-11-03T12:00:00Z"));
        db::table("users")
            .filter(db::col("id").eq(user.id))
            .update(db::values! { name: "Taylor" })
            .await?;
        assert_eq!(
            updated_at().await?,
            at("2026-11-03T11:00:00Z"),
            "a table query sets no timestamp"
        );

        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_models_update_values_writes_its_row_and_reads_it_back() -> laravel::Result<()> {
    let app = app();
    app.travel_to(at("2026-11-03T09:00:00Z"));

    app.scope(async || {
        create_tables().await?;
        let mut taylor = create!(User {
            votes: 4,
            ..register("Taylor", "taylor@laravel.com")
        })
        .await?;
        let jess = create!(User {
            votes: 4,
            ..register("Jess", "jess@laravel.com")
        })
        .await?;
        app.travel_to(at("2026-11-03T10:00:00Z"));

        taylor
            .update_values(db::values! { votes: db::col("votes") * 3 })
            .await?;

        assert_eq!(
            (taylor.votes, taylor.updated_at),
            (12, at("2026-11-03T10:00:00Z")),
            "the model holds what the database computed"
        );
        assert_eq!(
            User::find_or_fail(jess.id).await?.votes,
            4,
            "only the model's row changes"
        );

        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_query_update_takes_the_models_typed_setters() -> laravel::Result<()> {
    let app = app();

    app.scope(async || {
        create_tables().await?;
        let taylor = create!(User {
            ..register("Taylor", "taylor@laravel.com")
        })
        .await?;
        let abigail = create!(User {
            nickname: "abby",
            ..register("Abigail", "abigail@laravel.com")
        })
        .await?;
        for title in ["One", "Two"] {
            create!(BlogPost { title, user: &taylor }).await?;
        }
        create!(BlogPost {
            title: "Three",
            user: &abigail
        })
        .await?;

        let edited = update!(BlogPost::query().filter(BlogPost::user_id.eq(taylor.id)) { editor: &abigail }).await?;
        assert_eq!(edited, 2, "it returns how many rows changed");
        let editors = BlogPost::query()
            .order_by(BlogPost::id)
            .pluck(BlogPost::editor_id)
            .await?;
        assert_eq!(editors, [Some(abigail.id), Some(abigail.id), None]);

        let everyone = User::query();
        update!(everyone {
            password: "rotated",
            nickname: None
        })
        .await?;
        for user in User::all().await? {
            assert!(
                laravel::hash::check("rotated", &user.password).await,
                "a password is hashed"
            );
            assert_eq!(user.nickname, None);
        }
        let profile = UpdateProfile {
            name: "Taylor Otwell".into(),
            handle: "taylor".into(),
        };
        update!(User::query().filter(User::id.eq(taylor.id)) { votes += 2, ..profile }).await?;
        let stored = User::find_or_fail(taylor.id).await?;
        assert_eq!(
            (stored.name.as_str(), stored.nickname.as_deref(), stored.votes),
            ("Taylor Otwell", Some("taylor"), 2),
            "a fill struct writes its renamed columns"
        );

        let (updated, sql) = statements(async || User::query().update().await).await?;
        assert_eq!(
            (updated, sql),
            (0, Vec::<String>::new()),
            "nothing to set runs no query"
        );

        let team = create!(Team { name: "Laravel" }).await?;
        team.members().attach(&abigail).await?;
        assert_eq!(update!(team.members() { votes: 9 }).await?, 1);
        let votes = User::query().order_by(User::id).pluck(User::votes).await?;
        assert_eq!(votes, [2, 9]);

        let elsewhere = team.members().query().connection("directory");
        let error = update!(elsewhere { votes: 0 }).await.unwrap_err();
        assert!(
            error.to_string().contains("(Connection: directory, "),
            "a joined update runs on the query's connection: {error}"
        );
        let votes = User::query().order_by(User::id).pluck(User::votes).await?;
        assert_eq!(votes, [2, 9]);

        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_bare_rest_in_create_takes_required_columns_from_the_condition() -> laravel::Result<()> {
    let app = app();

    app.scope(async || {
        create_tables().await?;
        let (email, name, password) = ("taylor@laravel.com", "Taylor", "secret");
        let user = User::first_or_create(User::email.eq(email), create!(User { name, password, .. })).await?;
        assert_eq!((user.email.as_str(), user.name.as_str()), (email, name));

        let error = create!(User { name, password, .. }).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "can't create a `User` without `email`",
            "the runtime check still runs"
        );

        Ok(())
    })
    .await
}

#[tokio::test]
async fn writes_that_cant_create_a_parent_with_the_row_reject_a_nested_parent() -> laravel::Result<()> {
    let app = app();

    app.scope(async || {
        create_tables().await?;
        let message = "`upsert` can't create the related models of a `BlogPost`; create a parent first and pass it \
                       by reference, such as `user: &user`, or pass its foreign key, and create children on their own";
        let (error, sql) = statements(async || {
            let row = row!(BlogPost {
                title: "Hello",
                user: User::create().fill(register("Taylor", "taylor@laravel.com")),
            });
            Ok(BlogPost::upsert([row], [BlogPost::id], (BlogPost::title,))
                .await
                .unwrap_err())
        })
        .await?;
        assert_eq!((error.to_string().as_str(), sql.len()), (message, 0), "{sql:#?}");
        assert_eq!(User::query().count().await?, 0, "the parent isn't created");

        let jess = create!(User {
            ..register("Jess", "jess@laravel.com")
        })
        .await?;
        let post = create!(BlogPost {
            title: "Hello",
            user: &jess
        })
        .await?;
        let error = BlogPost::update_or_create(
            BlogPost::id.eq(post.id),
            create!(BlogPost {
                title: "Retitled",
                user: User {
                    ..register("James", "james@laravel.com")
                },
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), message.replace("upsert", "update_or_create"));

        let existing = BlogPost::first_or_create(
            BlogPost::id.eq(post.id),
            create!(BlogPost {
                title: "Duplicate",
                user: User {
                    ..register("Nuno", "nuno@laravel.com")
                },
            }),
        )
        .await?;
        assert_eq!((existing.id, existing.title.as_str()), (post.id, "Hello"));
        assert_eq!(
            User::query().pluck(User::name).await?,
            ["Jess"],
            "a rejected write creates no parent, and a found row creates none"
        );

        Ok(())
    })
    .await
}

#[tokio::test]
async fn find_or_create_functions_create_from_the_conditions_equalities_and_the_values() -> laravel::Result<()> {
    let app = app();

    app.scope(async || {
        create_tables().await?;
        let email = "taylor@laravel.com";
        let taylor =
            User::update_or_create(User::email.eq(email), User::create().name("Taylor").password("secret")).await?;
        assert_eq!((taylor.email.as_str(), taylor.name.as_str()), (email, "Taylor"));

        let updated = User::update_or_create(User::email.eq(email), User::create().name("Taylor Otwell")).await?;
        assert_eq!((updated.id, updated.name.as_str()), (taylor.id, "Taylor Otwell"));
        assert_eq!(updated.password, taylor.password, "an update sets only the values");

        let jess = User::first_or_create(
            User::email.eq("jess@laravel.com") & User::name.eq("From the condition") & User::votes.gt(5),
            User::create().name("Jess").password("secret"),
        )
        .await?;
        assert_eq!(
            (jess.email.as_str(), jess.name.as_str(), jess.votes),
            ("jess@laravel.com", "Jess", 0),
            "the values win, and a comparison that isn't `=` only filters"
        );
        assert_eq!(
            User::first_or_create(User::email.eq("jess@laravel.com"), User::create().name("Other")).await?,
            jess
        );

        let nuno = || User::email.eq("nuno@laravel.com") & User::nickname.eq(None::<String>);
        let created = User::first_or_create(nuno(), User::create().name("Nuno").password("secret")).await?;
        assert_eq!(
            (created.email.as_str(), created.nickname.as_deref()),
            ("nuno@laravel.com", None)
        );
        let found = User::first_or_create(nuno(), User::create().name("Other").password("secret")).await?;
        assert_eq!(found, created, "an equality with `None` finds the row it created");

        let error = User::first_or_create(
            User::email.eq("a@laravel.com") | User::email.eq("b@laravel.com"),
            User::create().name("Either").password("secret"),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "can't create a `User` without `email`",
            "an `or` only filters"
        );

        Ok(())
    })
    .await
}

#[model]
#[derive(PartialEq)]
pub struct Vault {
    pub id: i64,
    #[serde(skip)]
    pub token: Encrypted<String>,
    #[serde(skip)]
    pub codes: Option<Encrypted<Vec<String>>>,
    #[serde(skip)]
    pub hook: Option<Encrypted<Hook>>,
}

/// A struct that an encrypted column stores as JSON, because it derives `db::Json`.
#[derive(Clone, Debug, PartialEq, serde::Serialize, Deserialize, db::Json)]
pub struct Hook {
    pub url: String,
    pub secret: String,
}

fn vaults_app(key: &str, previous_keys: &[&str]) -> Application {
    let (key, previous_keys) = (
        key.to_owned(),
        previous_keys.iter().map(|key| key.to_string()).collect(),
    );
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(move |config, _| {
            config.app.key = Some(key);
            config.app.previous_keys = previous_keys;
            config.database.default = "app".into();
            config.database.add_connection("app", connection());
        })
        .create()
}

async fn create_vaults() -> laravel::Result<()> {
    db::default_connection()?
        .schema()
        .create("vaults", |table| {
            table.id();
            table.text("token");
            table.text("codes").nullable();
            table.text("hook").nullable();
        })
        .await
}

#[tokio::test]
async fn encrypted_columns_store_ciphertext_as_laravel_classic_does() -> laravel::Result<()> {
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let app = vaults_app(&key, &[]);

    app.scope(async || {
        create_vaults().await?;
        let vault = create!(Vault {
            token: "ghp_secret",
            codes: vec!["7f3a".to_string(), "91c2".to_string()],
            hook: (Hook {
                url: "https://example.com".into(),
                secret: "whsec".into()
            }),
        })
        .await?;
        let empty = create!(Vault { token: "ghp_other" }).await?;

        // Strings encrypt as raw text; collections and structs encrypt as JSON...
        let (token, codes, hook) = db::table("vaults")
            .filter(db::col("id").eq(vault.id))
            .select(["token", "codes", "hook"])
            .first::<(String, Option<String>, Option<String>)>()
            .await?
            .unwrap();
        let encrypter = Encrypter::new(&key, Cipher::Aes256Cbc)?;
        assert!(!token.contains("ghp_secret"));
        assert_eq!(encrypter.decrypt_string(&token)?, "ghp_secret");
        assert_eq!(encrypter.decrypt_string(&codes.unwrap())?, r#"["7f3a","91c2"]"#);
        assert_eq!(
            encrypter.decrypt_string(&hook.unwrap())?,
            r#"{"url":"https://example.com","secret":"whsec"}"#
        );
        assert_eq!(
            db::table("vaults")
                .filter(db::col("id").eq(empty.id))
                .value::<String>("codes")
                .await?,
            None
        );

        let found = Vault::find_or_fail(vault.id).await?;
        assert_eq!(found, vault);
        assert_eq!(&*found.token, "ghp_secret");
        let as_str = |token: &dyn AsRef<str>| token.as_ref().to_owned();
        assert_eq!(as_str(&found.token), "ghp_secret");
        assert_eq!(found.codes.as_ref().unwrap().len(), 2);
        assert_eq!(found.hook.as_deref().map(|hook| hook.secret.as_str()), Some("whsec"));
        assert!(!found.token.uses_previous_key());
        assert_eq!(Vault::find_or_fail(empty.id).await?.codes, None);

        let shown = format!("{found:?}");
        assert!(
            !shown.contains("ghp_secret") && !shown.contains("7f3a") && !shown.contains("whsec"),
            "{shown}"
        );
        assert_eq!(serde_json::to_value(&found)?, json!({ "id": vault.id }));

        Ok(())
    })
    .await
}

#[tokio::test]
async fn encrypted_columns_move_to_the_current_key_when_set_again() -> laravel::Result<()> {
    let (old_key, key) = (
        Encrypter::generate_key(Cipher::Aes256Cbc),
        Encrypter::generate_key(Cipher::Aes256Cbc),
    );
    let old = Encrypter::new(&old_key, Cipher::Aes256Cbc)?;
    let current = Encrypter::new(&key, Cipher::Aes256Cbc)?;
    let app = vaults_app(&key, &[&old_key]);

    app.scope(async || {
        create_vaults().await?;
        db::table("vaults")
            .insert(db::values! {
                token: old.encrypt_string("ghp_old")?,
                codes: old.encrypt_string(r#"["7f3a"]"#)?,
            })
            .await?;
        let mut vault = Vault::query().first().await?.unwrap();
        assert!(vault.token.uses_previous_key());
        assert_eq!(&*vault.token, "ghp_old");
        assert_eq!(**vault.codes.as_ref().unwrap(), vec!["7f3a".to_string()]);

        // Setting the value again encrypts it with the current key...
        let (token, codes) = ((*vault.token).clone(), vault.codes.clone().map(Encrypted::into_inner));
        update!(vault { token, codes }).await?;
        let stored = db::table("vaults").value::<String>("token").await?.unwrap();
        assert_eq!(current.decrypt_string(&stored)?, "ghp_old");
        let codes = db::table("vaults").value::<String>("codes").await?.unwrap();
        assert_eq!(current.decrypt_string(&codes)?, r#"["7f3a"]"#);
        assert!(!Vault::find_or_fail(vault.id).await?.token.uses_previous_key());

        // ...and once it uses the current key, setting the same value writes nothing...
        let (_, unchanged) = statements(async || {
            update!(vault {
                token: "ghp_old",
                codes: vec!["7f3a".to_string()]
            })
            .await?;
            Ok(())
        })
        .await?;
        assert_eq!(unchanged, Vec::<String>::new());
        assert_eq!(db::table("vaults").value::<String>("token").await?.unwrap(), stored);

        let (_, changed) = statements(async || update!(vault { token: "ghp_new" }).await).await?;
        assert_eq!(changed.len(), 1, "{changed:?}");
        assert_eq!(&*Vault::find_or_fail(vault.id).await?.token, "ghp_new");

        Ok(())
    })
    .await
}

#[tokio::test]
async fn encrypted_columns_that_no_key_decrypts_fail_the_query() -> laravel::Result<()> {
    let app = vaults_app(&Encrypter::generate_key(Cipher::Aes256Cbc), &[]);
    let stranger = Encrypter::new(Encrypter::generate_key(Cipher::Aes256Cbc), Cipher::Aes256Cbc)?;

    app.scope(async || {
        create_vaults().await?;
        db::table("vaults")
            .insert(db::values! { token: stranger.encrypt_string("ghp_lost")? })
            .await?;

        let error = Vault::query().first().await.unwrap_err().to_string();
        assert!(
            error.contains("token") && error.contains("The MAC is invalid."),
            "{error}"
        );

        Ok(())
    })
    .await
}

#[tokio::test]
async fn ulid_model_keys_generate_store_and_serialize_in_lowercase() -> laravel::Result<()> {
    #[model]
    pub struct Ticket {
        pub id: Ulid,
        pub title: String,
    }

    let app = app();

    app.scope(async || {
        db::default_connection()?
            .schema()
            .create("tickets", |table| {
                table.ulid("id").primary();
                table.string("title");
            })
            .await?;

        let ticket = create!(Ticket { title: "first" }).await?;
        let stored: String = db::table("tickets").value("id").await?.expect("a row");

        assert_eq!(stored, ticket.id.to_string());
        assert_eq!(stored, stored.to_lowercase());
        assert_eq!(stored.len(), 26);
        assert_eq!(Ticket::find(ticket.id).await?.map(|found| found.id), Some(ticket.id));
        assert_eq!(serde_json::to_value(&ticket)?["id"], json!(stored));

        Ok(())
    })
    .await
}

mod resource_users {
    pub mod blog_posts {
        use super::super::{BlogPost, User};

        pub async fn show(user: User, blog_post: BlogPost) -> String {
            format!("{}: {}", user.name, blog_post.title)
        }
    }
}
