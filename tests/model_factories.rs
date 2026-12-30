use laravel::config::database::ConnectionConfig;
use laravel::db;
use laravel::hash::PasswordHash;
use laravel::model::{BelongsTo, BelongsToMany, Faker, HasMany, HasOne, IntoCreate, ModelList, create, factory, model};
use laravel::testing::prelude::*;
use laravel::time::Timestamp;
use serde_json::json;

#[model]
pub struct User {
    pub id: i64,
    pub name: String,
    pub email: String,
    #[serde(skip)]
    pub password: PasswordHash,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    #[has_many]
    pub posts: HasMany<Post>,
    #[has_one]
    pub first_post: HasOne<Option<Post>>,
}

#[model]
pub struct Post {
    pub id: i64,
    pub user_id: i64,
    pub editor_id: Option<i64>,
    pub title: String,
    pub published_at: Option<Timestamp>,
    #[belongs_to]
    pub user: BelongsTo<User>,
    // The full path names `User` too, as an app may, so the model's relations to it must compile...
    #[belongs_to]
    pub editor: BelongsTo<Option<crate::model_factories::User>>,
    #[has_many]
    pub comments: HasMany<Comment>,
    #[belongs_to_many]
    pub tags: BelongsToMany<Tag>,
}

#[model]
pub struct Comment {
    pub id: i64,
    pub post_id: i64,
    pub user_id: i64,
    pub body: String,
    #[belongs_to]
    pub post: BelongsTo<Post>,
    #[belongs_to]
    pub user: BelongsTo<User>,
}

#[model]
pub struct Tag {
    pub id: i64,
    pub name: String,
}

#[factory(User)]
pub struct UserFactory;

impl UserFactory {
    fn definition(fake: &mut Faker) -> impl IntoCreate<User> {
        create!(User {
            name: fake.name(),
            email: fake.unique().email(),
            password: "password"
        })
    }

    pub fn named(self, name: &'static str) -> Self {
        self.state(move |user, _| user.name(name))
    }
}

#[factory(Post)]
pub struct PostFactory;

impl PostFactory {
    fn definition(fake: &mut Faker) -> impl IntoCreate<Post> {
        create!(Post {
            title: fake.sentence(),
            user: User::factory()
        })
    }

    pub fn published(self) -> Self {
        self.state(|post, fake| post.published_at(fake.past(30.days())))
    }
}

#[factory(Comment)]
pub struct CommentFactory;

impl CommentFactory {
    fn definition(fake: &mut Faker) -> impl IntoCreate<Comment> {
        create!(Comment {
            body: fake.paragraph(),
            post: Post::factory(),
            user: User::factory()
        })
    }
}

#[factory(Tag)]
pub struct TagFactory;

impl TagFactory {
    fn definition(fake: &mut Faker) -> impl IntoCreate<Tag> {
        create!(Tag {
            name: fake.unique().word()
        })
    }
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
        .create()
}

async fn migrate() -> laravel::Result<()> {
    let connection = db::default_connection()?;
    connection
        .schema()
        .create("users", |table| {
            table.id();
            table.string("name");
            table.string("email").unique();
            table.string("password");
            table.timestamps();
        })
        .await?;
    connection
        .schema()
        .create("posts", |table| {
            table.id();
            table.big_integer("user_id");
            table.big_integer("editor_id").nullable();
            table.string("title");
            table.timestamp("published_at").nullable();
        })
        .await?;
    connection
        .schema()
        .create("comments", |table| {
            table.id();
            table.big_integer("post_id");
            table.big_integer("user_id");
            table.text("body");
        })
        .await?;
    connection
        .schema()
        .create("tags", |table| {
            table.id();
            table.string("name").unique();
        })
        .await?;
    connection
        .schema()
        .create("post_tag", |table| {
            table.big_integer("post_id");
            table.big_integer("tag_id");
            table.boolean("pinned").default(false);
        })
        .await
}

async fn count(table: &str) -> laravel::Result<u64> {
    db::table(table).count().await
}

#[tokio::test]
async fn factories_create_rows_from_the_definition_states_and_overrides() -> laravel::Result<()> {
    let app = app();
    app.scope(async || {
        migrate().await?;

        let user = User::factory().create().await?;
        let users = User::factory().named("Abigail").count(3).create().await?;
        let taylor = create!(User::factory() { name: "Taylor", email: "taylor@laravel.com" }).await?;
        let james = User::factory().named("Abigail").create().name("James").await?;

        assert!(
            user.email.ends_with("@example.com")
                || user.email.ends_with("@example.org")
                || user.email.ends_with("@example.net")
        );
        assert_eq!(
            users.iter().map(|user| user.name.as_str()).collect::<Vec<_>>(),
            ["Abigail"; 3]
        );
        assert_eq!(
            (taylor.name.as_str(), taylor.email.as_str()),
            ("Taylor", "taylor@laravel.com")
        );
        assert_eq!(james.name, "James");
        assert_eq!(count("users").await?, 6);
        app.assert_database_has("users", json!({ "id": taylor.id, "name": "Taylor" }))
            .await;

        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_sequence_varies_rows_by_their_position() -> laravel::Result<()> {
    app()
        .scope(async || {
            migrate().await?;

            let posts = Post::factory()
                .count(4)
                .sequence(|post, _, index| post.title(format!("Post {index}")))
                .create()
                .await?;

            let titles: Vec<&str> = posts.iter().map(|post| post.title.as_str()).collect();
            assert_eq!(titles, ["Post 0", "Post 1", "Post 2", "Post 3"]);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn definition_parents_are_per_row_and_for_shares_one() -> laravel::Result<()> {
    app()
        .scope(async || {
            migrate().await?;

            let posts = Post::factory().count(2).create().await?;
            assert_ne!(posts[0].user_id, posts[1].user_id);
            assert_eq!(posts[0].user.id, posts[0].user_id, "the created post holds its user");
            assert_eq!(count("users").await?, 2);

            let user = User::factory().create().await?;
            let mine = Post::factory().count(3).for_(Post::user, &user).create().await?;
            assert!(
                mine.iter()
                    .all(|post| post.user_id == user.id && post.user.id == user.id)
            );
            assert_eq!(
                count("users").await?,
                3,
                "`for_` replaces the definition's parent, so it creates no user"
            );

            let shared = Post::factory()
                .count(3)
                .for_(Post::editor, User::factory().named("Editor"))
                .create()
                .await?;
            let editors: Vec<Option<i64>> = shared.iter().map(|post| post.editor_id).collect();
            assert!(editors[0].is_some() && editors.iter().all(|editor| *editor == editors[0]));
            assert_eq!(
                shared[0].editor.as_ref().map(|editor| editor.name.as_str()),
                Some("Editor")
            );
            assert_eq!(count("users").await?, 7, "three authors and one shared editor");

            let overridden = create!(Post::factory() { user: &user }).await?;
            assert_eq!(overridden.user_id, user.id);
            assert_eq!(count("users").await?, 7, "an override replaces the definition's parent");

            Ok(())
        })
        .await
}

#[tokio::test]
async fn has_creates_children_that_the_new_models_hold() -> laravel::Result<()> {
    app()
        .scope(async || {
            migrate().await?;

            let users = User::factory()
                .count(2)
                .has(
                    User::posts,
                    Post::factory()
                        .published()
                        .count(3)
                        .has(Post::comments, Comment::factory().count(2)),
                )
                .create()
                .await?;

            assert_eq!(users.iter().map(|user| user.posts.len()).collect::<Vec<_>>(), [3, 3]);
            assert!(
                users[0]
                    .posts
                    .iter()
                    .all(|post| post.user_id == users[0].id && post.published_at.is_some())
            );
            assert!(users[1].posts.iter().all(|post| post.comments.len() == 2));
            for user in &users {
                assert!(
                    user.posts
                        .iter()
                        .all(|post| post.user.id == user.id && post.user.name == user.name)
                );
            }
            assert!(
                users[0].posts[0]
                    .comments
                    .iter()
                    .all(|comment| comment.post.id == users[0].posts[0].id)
            );
            assert_eq!(count("posts").await?, 6);
            assert_eq!(count("comments").await?, 12);
            // Two users plus one author per comment; posts' and comments' own parents yield to...
            // the relations' keys...
            assert_eq!(count("users").await?, 2 + 12);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn has_attaches_through_a_join_table_with_values() -> laravel::Result<()> {
    app()
        .scope(async || {
            migrate().await?;

            let post = Post::factory()
                .has(Post::tags, Tag::factory().count(2))
                .create()
                .await?;
            assert_eq!(post.tags.len(), 2);

            let pinned = Post::factory()
                .has(Post::tags, (Tag::factory().count(2), db::values! { pinned: true }))
                .create()
                .await?;
            let tags = Tag::factory().count(3).create().await?;
            let posts = Post::factory()
                .count(2)
                .has(Post::tags, (&tags, |index: usize| db::values! { pinned: index == 0 }))
                .create()
                .await?;

            let pinned_rows = |post: i64| {
                db::table("post_tag")
                    .filter(db::col("post_id").eq(post) & db::col("pinned").eq(true))
                    .count()
            };
            assert_eq!(pinned_rows(pinned.id).await?, 2);
            assert_eq!(pinned_rows(post.id).await?, 0);
            assert_eq!(
                posts[1].tags.iter().map(|tag| tag.id).collect::<Vec<_>>(),
                tags.iter().map(|tag| tag.id).collect::<Vec<_>>()
            );
            assert_eq!(pinned_rows(posts[1].id).await?, 1);
            assert_eq!(count("tags").await?, 7);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn recycle_gives_every_factory_the_same_parent() -> laravel::Result<()> {
    app()
        .scope(async || {
            migrate().await?;
            let taylor = User::factory().create().await?;

            let comments = Comment::factory().count(3).recycle(&taylor).create().await?;

            assert!(
                comments
                    .iter()
                    .all(|comment| comment.user_id == taylor.id && comment.post.user_id == taylor.id)
            );
            let shared = Comment::factory()
                .count(2)
                .for_(Comment::post, Post::factory())
                .recycle(&taylor)
                .create()
                .await?;
            assert_eq!(shared[0].post_id, shared[1].post_id);
            assert_eq!(
                shared[0].post.user_id, taylor.id,
                "the post that `for_` creates recycles too"
            );
            assert_eq!(count("users").await?, 1);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn recycle_works_before_or_after_a_creates_overrides() -> laravel::Result<()> {
    app()
        .scope(async || {
            migrate().await?;
            let taylor = User::factory().create().await?;

            let before = create!(Comment::factory().recycle(&taylor) { body: "Before" }).await?;
            let after = create!(Comment::factory() { body: "After" }).recycle(&taylor).await?;
            assert_eq!(
                [
                    (before.user_id, before.post.user_id),
                    (after.user_id, after.post.user_id)
                ],
                [(taylor.id, taylor.id), (taylor.id, taylor.id)],
                "the comment's user and its post's user are recycled in either order"
            );

            let post = Post::factory().create().await?;
            let shared = create!(Comment::factory().for_(Comment::post, Post::factory()) { body: "Shared" })
                .recycle(&post)
                .recycle(&taylor)
                .await?;
            assert_eq!(
                (shared.post_id, shared.user_id),
                (post.id, taylor.id),
                "a recycled model replaces the parent of `for_`"
            );

            let children = create!(User::factory() { name: "Jess" })
                .has(User::posts, Post::factory().count(2))
                .recycle(&taylor)
                .await?;
            assert_eq!(children.posts.len(), 2);
            assert_eq!(count("users").await?, 3, "Taylor, the first post's user, and Jess");
            assert_eq!(count("posts").await?, 5);

            Ok(())
        })
        .await
}

#[tokio::test]
#[should_panic(expected = "start the create from `Comment::factory()`")]
async fn recycle_on_a_create_without_a_factory_names_the_fix() {
    app()
        .scope(async || {
            migrate().await?;
            let taylor = User::factory().create().await?;
            let _ = create!(Comment {
                body: "Hi",
                post_id: 1,
                user_id: 1
            })
            .recycle(&taylor);
            Ok::<_, laravel::Error>(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn recycle_replaces_the_parent_that_a_factory_given_to_for_would_create() -> laravel::Result<()> {
    app()
        .scope(async || {
            migrate().await?;
            let users = User::factory().count(3).create().await?;

            let post = Post::factory()
                .recycle(&users[0])
                .for_(Post::user, User::factory())
                .create()
                .await?;
            let posts = Post::factory()
                .count(10)
                .for_(Post::user, User::factory())
                .recycle(&users)
                .create()
                .await?;
            Post::factory()
                .count(2)
                .for_(Post::user, User::factory())
                .recycle(&users[0])
                .insert()
                .await?;

            assert_eq!(post.user_id, users[0].id);
            assert!(
                posts.iter().all(|post| post.user_id == posts[0].user_id),
                "every row of a create belongs to one recycled user"
            );
            assert_eq!(count("users").await?, 3);
            assert_eq!(count("posts").await?, 13);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn after_creating_runs_with_the_loaded_model_and_can_roll_back() -> laravel::Result<()> {
    app()
        .scope(async || {
            migrate().await?;

            let user = User::factory()
                .has(
                    User::posts,
                    Post::factory().count(2).after_creating(|post| async move {
                        assert_eq!(post.user.id, post.user_id, "a child's callback sees its parent");
                        Ok(())
                    }),
                )
                .after_creating(|user| async move {
                    assert_eq!(user.posts.len(), 2);
                    Ok(())
                })
                .create()
                .await?;
            assert_eq!(user.posts.len(), 2);

            let failed = User::factory()
                .has(User::posts, Post::factory())
                .after_creating(|_| async { Err(laravel::Error::new(422, std::io::Error::other("no"))) })
                .create()
                .await;
            assert!(failed.is_err());
            assert_eq!(
                count("users").await?,
                1,
                "the callback's error rolls back the user and its posts"
            );
            assert_eq!(count("posts").await?, 2);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn insert_writes_rows_in_bulk_without_reading_them_back() -> laravel::Result<()> {
    app()
        .scope(async || {
            migrate().await?;
            let users = User::factory().count(2).create().await?;
            let posts = Post::factory().count(2).recycle(&users).create().await?;

            let inserted = Comment::factory()
                .count(500)
                .recycle(&users)
                .recycle(&posts)
                .insert()
                .await?;
            assert_eq!(inserted, 500);
            User::factory().count(3).insert().await?;
            Post::factory().count(2).for_(Post::user, &users[0]).insert().await?;
            let author = users[1].id;
            Post::factory()
                .count(2)
                .state(move |post, _| post.user_id(author))
                .insert()
                .await?;

            assert_eq!(count("comments").await?, 500);
            assert_eq!(count("posts").await?, 6);
            assert_eq!(count("users").await?, 5);
            let stamped = db::table("users")
                .filter(!db::col("created_at").is_null())
                .count()
                .await?;
            assert_eq!(stamped, 5);

            let error = User::factory()
                .count(1)
                .after_creating(|_| async { Ok(()) })
                .insert()
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains("can't run the `after_creating` callbacks"),
                "{error}"
            );
            let error = Comment::factory().count(1).insert().await.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("give the factory parents that exist with `for_` or `recycle`"),
                "{error}"
            );

            Ok(())
        })
        .await
}

#[tokio::test]
async fn unique_values_dont_repeat_and_a_password_is_hashed_once() -> laravel::Result<()> {
    app()
        .scope(async || {
            migrate().await?;

            let users = User::factory().count(40).create().await?;
            let mut emails: Vec<&str> = users.iter().map(|user| user.email.as_str()).collect();
            emails.sort_unstable();
            emails.dedup();
            assert_eq!(emails.len(), 40);
            assert!(users.iter().all(|user| user.password == users[0].password));
            assert!(laravel::hash::check("password", &users[0].password).await);

            let tags = Tag::factory()
                .count(3)
                .state(|tag, fake| tag.name(fake.unique().number(1..=3_i64).to_string()))
                .create()
                .await?;
            let mut names: Vec<&str> = tags.iter().map(|tag| tag.name.as_str()).collect();
            names.sort_unstable();
            assert_eq!(names, ["1", "2", "3"]);

            Ok(())
        })
        .await
}

#[tokio::test]
async fn model_assertions_find_a_models_row_by_its_key() -> laravel::Result<()> {
    let app = app();
    app.scope(async || {
        migrate().await?;
        let post = Post::factory().create().await?;
        let deleted = Post::factory().create().await?;
        db::table("posts").filter(db::col("id").eq(deleted.id)).delete().await?;

        app.assert_model_exists(&post).await;
        app.assert_model_missing(&deleted).await;
        app.assert_model_exists(&*post.user).await;

        let missing = tokio::spawn({
            let app = app.clone();
            async move { app.assert_model_exists(&deleted).await }
        });
        let message = missing.await.unwrap_err().into_panic();
        let message = message.downcast_ref::<String>().map(String::as_str).unwrap_or_default();
        assert!(message.contains("to have a row matching {\"id\":2}"), "{message}");

        Ok(())
    })
    .await
}

#[tokio::test]
async fn has_one_creates_one_model_that_holds_its_parent() -> laravel::Result<()> {
    app()
        .scope(async || {
            migrate().await?;

            let user = User::factory().has(User::first_post, Post::factory()).create().await?;

            let post = user.first_post.as_ref().expect("the user holds its post");
            assert_eq!((post.user_id, post.user.id), (user.id, user.id));
            assert_eq!(count("posts").await?, 1);

            // `User` has many posts too, so only the runtime check catches `count` here...
            let counted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                User::factory().has(User::first_post, Post::factory().count(2))
            }));
            let message = counted.unwrap_err();
            let message = message.downcast_ref::<String>().map(String::as_str).unwrap_or_default();
            assert!(
                message.contains("is a `#[has_one]` relation, so `has` takes one factory"),
                "{message}"
            );

            Ok(())
        })
        .await
}

#[tokio::test]
async fn load_missing_keeps_the_relations_a_factory_wrote() -> laravel::Result<()> {
    app()
        .scope(async || {
            migrate().await?;
            let held = User::factory()
                .has(User::posts, Post::factory().count(2))
                .create()
                .await?;
            let other = User::factory().create().await?;
            create!(Post {
                title: "Later",
                user: &held
            })
            .await?;
            create!(Post {
                title: "Theirs",
                user: &other
            })
            .await?;

            let mut users = [held, User::find_or_fail(other.id).await?];
            users.load_missing(User::posts).await?;

            assert_eq!(
                users[0].posts.len(),
                2,
                "the factory's posts stay, without the later post"
            );
            let titles: Vec<&str> = users[1].posts.iter().map(|post| post.title.as_str()).collect();
            assert_eq!(titles, ["Theirs"]);

            // Each post holds the user the factory gave it, so a rename in the table doesn't reach it...
            db::table("users")
                .filter(db::col("id").eq(users[0].id))
                .update(db::values! { name: "Renamed" })
                .await?;
            let mut posts: Vec<Post> = users[0].posts.iter().cloned().collect();
            posts.load_missing(Post::user).await?;
            assert!(posts.iter().all(|post| post.user.name == users[0].name));

            let mut post = posts.remove(0);
            post.load(Post::user).await?;
            assert_eq!(post.user.name, "Renamed", "`load` reads the table again");

            Ok(())
        })
        .await
}

#[model]
struct Invoice {
    pub id: i64,
    pub public_id: laravel::str::Ulid,
    pub slug: String,
    pub amount: laravel::numeric::Decimal,
    pub rating: f64,
    pub issued_on: laravel::time::civil::Date,
    pub due_on: laravel::time::civil::Date,
    pub paid_at: Timestamp,
    pub ip_address: String,
    pub state: String,
    pub postal_code: String,
    pub country: String,
    pub country_code: String,
}

#[factory(Invoice)]
struct InvoiceFactory;

impl InvoiceFactory {
    fn definition(fake: &mut Faker) -> impl IntoCreate<Invoice> {
        let now = laravel::now();
        let start = now.checked_sub(7.days()).expect("7 days ago");
        create!(Invoice {
            public_id: fake.ulid(),
            slug: fake.unique().slug(),
            amount: fake.decimal(10..=500, 2),
            rating: fake.float(1.0..=5.0),
            issued_on: fake.past_date(30.days()),
            due_on: fake.future_date(30.days()),
            paid_at: fake.between(start, now),
            ip_address: fake.ipv4(),
            state: fake.state(),
            postal_code: fake.postal_code(),
            country: fake.country(),
            country_code: fake.country_code(),
        })
    }
}

#[tokio::test]
async fn faker_generates_column_types_and_address_network_values() -> laravel::Result<()> {
    app()
        .scope(async || {
            db::default_connection()?
                .schema()
                .create("invoices", |table| {
                    table.id();
                    table.ulid("public_id");
                    table.string("slug").unique();
                    table.decimal("amount", 10, 2);
                    table.double("rating");
                    table.date("issued_on");
                    table.date("due_on");
                    table.timestamp("paid_at");
                    table.string("ip_address");
                    table.string("state");
                    table.string("postal_code");
                    table.string("country");
                    table.string("country_code");
                })
                .await?;

            let today = laravel::now().date();
            let past_limit = laravel::now().checked_sub(30.days()).expect("30 days ago").date();
            let future_limit = laravel::now().checked_add(30.days()).expect("30 days ahead").date();

            let invoices = Invoice::factory().count(10).create().await?;
            assert_eq!(invoices.len(), 10);

            let min: laravel::numeric::Decimal = "10.00".parse().unwrap();
            let max: laravel::numeric::Decimal = "500.00".parse().unwrap();
            for invoice in &invoices {
                assert!(invoice.amount >= min && invoice.amount <= max);
                assert!((1.0..=5.0).contains(&invoice.rating));
                assert!(invoice.issued_on >= past_limit && invoice.issued_on <= today);
                assert!(invoice.due_on >= today && invoice.due_on <= future_limit);
                assert!(invoice.ip_address.parse::<std::net::Ipv4Addr>().is_ok());
                assert!(!invoice.state.is_empty());
                assert!(!invoice.postal_code.is_empty());
                assert!(!invoice.country.is_empty());
                assert_eq!(invoice.country_code.len(), 2);
            }

            Ok(())
        })
        .await
}

#[tokio::test]
async fn seeding_the_faker_makes_factory_values_repeatable() -> laravel::Result<()> {
    let run = async |seed: u64| -> laravel::Result<(String, String)> {
        app()
            .scope(async || {
                migrate().await?;
                Faker::seed(seed);
                let user = User::factory().create().await?;
                Ok((user.name, user.email))
            })
            .await
    };

    let first = run(42).await?;
    let second = run(42).await?;
    let other = run(43).await?;

    assert_eq!(first, second);
    assert_ne!(first, other);

    Ok(())
}
