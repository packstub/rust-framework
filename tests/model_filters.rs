use crate::support::on_each_database;
use laravel::config::database::{ConnectionConfig, Endpoint};
use laravel::db;
use laravel::model::{
    BelongsTo, BelongsToMany, HasMany, HasManyThrough, HasOne, Relation, create, join_row, joined, model, update,
};
use laravel::testing::prelude::*;
use laravel::time::Timestamp;

#[model]
pub struct User {
    pub id: i64,
    pub name: String,
    #[has_many]
    pub posts: HasMany<Post>,
    #[has_many(filter = !Post::published_at.is_null())]
    pub published_posts: HasMany<Post>,
    #[has_one(latest_of_many)]
    pub latest_post: HasOne<Option<Post>>,
    #[has_one(latest_of_many, filter = !Post::published_at.is_null())]
    pub latest_published_post: HasOne<Option<Post>>,
    #[has_many_through(User::published_posts, Post::comments)]
    pub published_comments: HasManyThrough<Comment>,
    #[has_many_through(User::posts, Post::approved_comments)]
    pub approved_comments: HasManyThrough<Comment>,
    #[has_many_through(User::posts, Post::comments, filter = Comment::approved.eq(false))]
    pub flagged_comments: HasManyThrough<Comment>,
    #[belongs_to_many]
    pub roles: BelongsToMany<Role, Membership>,
    #[belongs_to_many(filter = Membership::level.eq("admin"))]
    pub admin_roles: BelongsToMany<Role, Membership>,
}

#[model]
pub struct Post {
    pub id: i64,
    pub user_id: i64,
    pub title: String,
    pub published_at: Option<Timestamp>,
    #[has_many]
    pub comments: HasMany<Comment>,
    #[has_many(filter = Comment::approved.eq(true))]
    pub approved_comments: HasMany<Comment>,
}

#[model]
pub struct Comment {
    pub id: i64,
    pub post_id: i64,
    pub body: String,
    pub approved: bool,
}

#[model]
pub struct Role {
    pub id: i64,
    pub name: String,
    #[belongs_to_many]
    pub members: BelongsToMany<User, Membership>,
    #[belongs_to_many(filter = Membership::level.eq("admin"))]
    pub admins: BelongsToMany<User, Membership>,
}

#[join_row(table = "role_user")]
pub struct Membership {
    pub level: String,
}

#[model]
pub struct Board {
    pub id: i64,
    pub name: String,
    #[has_many(filter = Card::archived.eq(false))]
    pub cards: HasMany<Card>,
}

#[model]
pub struct Card {
    pub id: i64,
    pub board_id: i64,
    pub reviewer_id: Option<i64>,
    pub title: String,
    pub archived: bool,
    #[belongs_to(filter = Reviewer::active.eq(true))]
    pub reviewer: BelongsTo<Option<Reviewer>>,
}

#[model]
pub struct Reviewer {
    pub id: i64,
    pub name: String,
    pub active: bool,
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
                route.scope_bindings().group(|route| {
                    route.get("/boards/{board}/cards/{card}", |board: Board, card: Card| async move {
                        format!("{}: {}", board.name, card.title)
                    });
                    route.get("/roles/{role}/members/{user}", |role: Role, user: User| async move {
                        format!("{}: {}", role.name, user.name)
                    });
                    route.get(
                        "/reviewers/{reviewer}/cards/{card}",
                        |reviewer: Reviewer, card: Card| async move { format!("{}: {}", reviewer.name, card.title) },
                    );
                });
            });
        })
        .create()
}

fn at(time: &str) -> Timestamp {
    time.parse().unwrap()
}

/// Taylor (1) has the posts `hello` (1) and `world` (2), which are published, and the draft
/// `draft` (3). Abigail (2) has the draft `idea` (4), and Nuno (3) has the published `news` (5).
///
/// | Comment | Post | Approved |
/// | --- | --- | --- |
/// | 1 `c1` | 1 | yes |
/// | 2 `c2` | 1 | no |
/// | 3 `c3` | 3 | yes |
/// | 4 `c4` | 4 | yes |
/// | 5 `c5` | 5 | no |
///
/// Taylor is an admin of `billing` (1) and a member of `support` (2). Abigail is an admin of
/// `support` and a member of `deploys` (3). The board `Roadmap` has the cards `open`, reviewed by
/// the active Ann, and `old`, which is archived, and `stale`, both reviewed by the inactive Bob.
async fn seed() -> laravel::Result<()> {
    let connection = db::default_connection()?;
    connection
        .schema()
        .create("users", |table| {
            table.id();
            table.string("name");
        })
        .await?;
    connection
        .schema()
        .create("posts", |table| {
            table.id();
            table.big_integer("user_id");
            table.string("title");
            table.timestamp("published_at").nullable();
        })
        .await?;
    connection
        .schema()
        .create("comments", |table| {
            table.id();
            table.big_integer("post_id");
            table.string("body");
            table.boolean("approved");
        })
        .await?;
    connection
        .schema()
        .create("roles", |table| {
            table.id();
            table.string("name");
        })
        .await?;
    connection
        .schema()
        .create("role_user", |table| {
            table.big_integer("user_id");
            table.big_integer("role_id");
            table.string("level");
            table.unique(["user_id", "role_id"]);
        })
        .await?;
    connection
        .schema()
        .create("boards", |table| {
            table.id();
            table.string("name");
        })
        .await?;
    connection
        .schema()
        .create("reviewers", |table| {
            table.id();
            table.string("name");
            table.boolean("active");
        })
        .await?;
    connection
        .schema()
        .create("cards", |table| {
            table.id();
            table.big_integer("board_id");
            table.big_integer("reviewer_id").nullable();
            table.string("title");
            table.boolean("archived");
        })
        .await?;

    db::table("users")
        .insert([
            db::values! { name: "Taylor" },
            db::values! { name: "Abigail" },
            db::values! { name: "Nuno" },
        ])
        .await?;
    let published = Some(at("2026-01-01T00:00:00Z"));
    let draft = None::<Timestamp>;
    db::table("posts")
        .insert([
            db::values! { user_id: 1, title: "hello", published_at: published },
            db::values! { user_id: 1, title: "world", published_at: published },
            db::values! { user_id: 1, title: "draft", published_at: draft },
            db::values! { user_id: 2, title: "idea", published_at: draft },
            db::values! { user_id: 3, title: "news", published_at: published },
        ])
        .await?;
    db::table("comments")
        .insert([
            db::values! { post_id: 1, body: "c1", approved: true },
            db::values! { post_id: 1, body: "c2", approved: false },
            db::values! { post_id: 3, body: "c3", approved: true },
            db::values! { post_id: 4, body: "c4", approved: true },
            db::values! { post_id: 5, body: "c5", approved: false },
        ])
        .await?;
    db::table("roles")
        .insert([
            db::values! { name: "billing" },
            db::values! { name: "support" },
            db::values! { name: "deploys" },
        ])
        .await?;
    db::table("role_user")
        .insert([
            db::values! { user_id: 1, role_id: 1, level: "admin" },
            db::values! { user_id: 1, role_id: 2, level: "member" },
            db::values! { user_id: 2, role_id: 2, level: "admin" },
            db::values! { user_id: 2, role_id: 3, level: "member" },
        ])
        .await?;
    db::table("boards").insert(db::values! { name: "Roadmap" }).await?;
    db::table("reviewers")
        .insert([
            db::values! { name: "Ann", active: true },
            db::values! { name: "Bob", active: false },
        ])
        .await?;
    db::table("cards")
        .insert([
            db::values! { board_id: 1, reviewer_id: 1, title: "open", archived: false },
            db::values! { board_id: 1, reviewer_id: 2, title: "old", archived: true },
            db::values! { board_id: 1, reviewer_id: 2, title: "stale", archived: false },
        ])
        .await?;

    Ok(())
}

fn ids<M>(models: &[M], id: impl Fn(&M) -> i64) -> Vec<i64> {
    models.iter().map(id).collect()
}

fn titles(posts: &[Post]) -> Vec<&str> {
    let mut titles: Vec<&str> = posts.iter().map(|post| post.title.as_str()).collect();
    titles.sort_unstable();
    titles
}

fn bodies(comments: &[Comment]) -> Vec<&str> {
    let mut bodies: Vec<&str> = comments.iter().map(|comment| comment.body.as_str()).collect();
    bodies.sort_unstable();
    bodies
}

async fn a_filtered_has_many_loads_counts_and_filters_only_its_rows(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        seed().await?;

        let users = User::query()
            .with((User::published_posts, User::latest_post, User::latest_published_post))
            .with_count((User::posts, User::published_posts))
            .order_by(User::id)
            .get()
            .await?;
        let published: Vec<Vec<&str>> = users.iter().map(|user| titles(&user.published_posts)).collect();
        assert_eq!(published, [vec!["hello", "world"], vec![], vec!["news"]]);
        let counts: Vec<(u64, u64)> = users
            .iter()
            .map(|user| (user.posts.count(), user.published_posts.count()))
            .collect();
        assert_eq!(counts, [(3, 2), (1, 0), (1, 1)]);
        let summarized = User::query()
            .with_min(User::published_posts, Post::title)
            .with_exists(User::published_posts)
            .order_by(User::id)
            .get()
            .await?;
        let aggregates: Vec<(Option<String>, bool)> = summarized
            .iter()
            .map(|user| (user.published_posts.min(Post::title), user.published_posts.exists()))
            .collect();
        assert_eq!(
            aggregates,
            [(Some("hello".into()), true), (None, false), (Some("news".into()), true)],
            "aggregates read only the published posts, not Taylor's draft"
        );
        let prolific = User::query()
            .filter(User::published_posts.count().ge(2))
            .pluck(User::id)
            .await?;
        assert_eq!(prolific, [1], "the count filter reads only published posts");
        let latest = |post: &Option<Post>| post.as_ref().map(|post| post.title.clone());
        let picked: Vec<(Option<String>, Option<String>)> = users
            .iter()
            .map(|user| (latest(&user.latest_post), latest(&user.latest_published_post)))
            .collect();
        assert_eq!(
            picked,
            [
                (Some("draft".into()), Some("world".into())),
                (Some("idea".into()), None),
                (Some("news".into()), Some("news".into())),
            ],
            "`latest_published_post` picks the latest of the published posts"
        );

        let id = |user: &User| user.id;
        let authors = User::query()
            .with_required(User::published_posts)
            .order_by(User::id)
            .get()
            .await?;
        assert_eq!(ids(&authors, id), [1, 3]);
        assert_eq!(titles(&authors[0].published_posts), ["hello", "world"]);
        let unpublished = User::query().doesnt_have(User::published_posts).get().await?;
        assert_eq!(ids(&unpublished, id), [2]);
        let drafted = User::query()
            .has_where(User::posts, Post::title.eq("draft"))
            .get()
            .await?;
        assert_eq!(ids(&drafted, id), [1]);
        let published_draft = User::query()
            .has_where(User::published_posts, Post::title.eq("draft"))
            .get()
            .await?;
        assert_eq!(ids(&published_draft, id), Vec::<i64>::new());
        let without_hello = User::query()
            .doesnt_have_where(User::published_posts, Post::title.eq("hello"))
            .order_by(User::id)
            .get()
            .await?;
        assert_eq!(ids(&without_hello, id), [2, 3]);
        let commented = User::query()
            .filter(User::published_posts.exists() & !User::approved_comments.exists())
            .get()
            .await?;
        assert_eq!(ids(&commented, id), [3]);

        let taylor = User::find_or_fail(1).await?;
        let either = taylor
            .published_posts()
            .filter(Post::title.eq("draft") | Post::title.eq("hello"))
            .get()
            .await?;
        assert_eq!(titles(&either), ["hello"], "the filter stays outside the caller's `|`");
        let constrained = User::query()
            .with_required_where(User::published_posts, Post::title.eq("hello") | Post::title.eq("draft"))
            .get()
            .await?;
        assert_eq!(ids(&constrained, id), [1]);
        assert_eq!(titles(&constrained[0].published_posts), ["hello"]);

        let renamed = update!(taylor.published_posts() { title: "renamed" }).await?;
        assert_eq!(renamed, 2);
        assert_eq!(titles(&taylor.posts().get().await?), ["draft", "renamed", "renamed"]);

        Ok(())
    })
    .await
}

async fn through_relations_apply_the_filters_of_both_relations(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        seed().await?;

        let users = User::query()
            .with((
                User::published_comments,
                User::approved_comments,
                User::flagged_comments,
            ))
            .with_count(User::published_comments)
            .order_by(User::id)
            .get()
            .await?;
        let loaded: Vec<[Vec<&str>; 3]> = users
            .iter()
            .map(|user| {
                [
                    bodies(&user.published_comments),
                    bodies(&user.approved_comments),
                    bodies(&user.flagged_comments),
                ]
            })
            .collect();
        assert_eq!(
            loaded,
            [
                [vec!["c1", "c2"], vec!["c1", "c3"], vec!["c2"]],
                [vec![], vec!["c4"], vec![]],
                [vec!["c5"], vec![], vec!["c5"]],
            ]
        );
        let counts: Vec<u64> = users.iter().map(|user| user.published_comments.count()).collect();
        assert_eq!(counts, [2, 0, 1]);

        let id = |user: &User| user.id;
        let approved = User::query()
            .has(User::approved_comments)
            .order_by(User::id)
            .get()
            .await?;
        assert_eq!(ids(&approved, id), [1, 2]);
        let on_draft = User::query()
            .has_where(User::published_comments, Comment::body.eq("c3"))
            .get()
            .await?;
        assert_eq!(ids(&on_draft, id), Vec::<i64>::new(), "`c3` is on a draft");

        let taylor = User::find_or_fail(1).await?;
        assert_eq!(bodies(&taylor.published_comments().get().await?), ["c1", "c2"]);

        Ok(())
    })
    .await
}

async fn creating_through_a_filtered_relation_sets_its_equalities(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        seed().await?;

        let post = Post::find_or_fail(4).await?;
        let first = create!(post.approved_comments() { body: "first" }).await?;
        assert_eq!((first.post_id, first.approved), (4, true));
        let overridden = create!(post.approved_comments() { body: "second", approved: false }).await?;
        assert!(overridden.approved, "the filter's value wins over the literal's");
        let built = post.approved_comments().create().body("third").await?;
        assert!(built.approved);

        let nested = create!(Post {
            user_id: 2,
            title: "nested",
            published_at: None,
            approved_comments: [Comment { body: "inner" }],
        })
        .await?;
        assert_eq!(nested.approved_comments.len(), 1);
        assert!(nested.approved_comments[0].approved);

        let draft = create!(User::find_or_fail(2).await?.published_posts() { title: "unset" }).await?;
        assert_eq!(
            draft.published_at, None,
            "only `eq` conditions set columns, so a post created through `published_posts` is a draft"
        );

        Ok(())
    })
    .await
}

async fn a_filtered_belongs_to_many_reads_and_writes_only_its_join_rows(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        seed().await?;

        let users = User::query()
            .with(User::admin_roles)
            .with_count(User::admin_roles)
            .order_by(User::id)
            .get()
            .await?;
        let admin: Vec<Vec<(&str, &str)>> = users
            .iter()
            .map(|user| {
                user.admin_roles
                    .iter()
                    .map(|role| (role.name.as_str(), role.join.level.as_str()))
                    .collect()
            })
            .collect();
        assert_eq!(admin, [vec![("billing", "admin")], vec![("support", "admin")], vec![]]);
        let counts: Vec<u64> = users.iter().map(|user| user.admin_roles.count()).collect();
        assert_eq!(counts, [1, 1, 0]);

        let id = |user: &User| user.id;
        let on_support = User::query()
            .has_where(User::roles, Role::name.eq("support"))
            .order_by(User::id)
            .get()
            .await?;
        assert_eq!(ids(&on_support, id), [1, 2]);
        let admin_of_support = User::query()
            .has_where(User::admin_roles, Role::name.eq("support"))
            .get()
            .await?;
        assert_eq!(ids(&admin_of_support, id), [2]);

        let taylor = User::find_or_fail(1).await?;
        let deploys = Role::find_or_fail(3).await?;
        let support = Role::find_or_fail(2).await?;
        taylor.admin_roles().attach(&deploys).await?;
        assert_eq!(levels(&taylor).await?, ["1:admin", "2:member", "3:admin"]);

        assert_eq!(
            taylor.admin_roles().detach(&support).await?,
            0,
            "support isn't an admin role"
        );
        let updated = taylor
            .admin_roles()
            .update_join_row(&support, joined!(Membership { level: "owner" }))
            .await?;
        assert_eq!(updated, 0);
        assert_eq!(levels(&taylor).await?, ["1:admin", "2:member", "3:admin"]);

        let changes = taylor.admin_roles().sync([1]).await?;
        assert_eq!((changes.attached, changes.detached), (vec![], vec![3]));
        assert_eq!(
            levels(&taylor).await?,
            ["1:admin", "2:member"],
            "sync keeps the member row"
        );

        let audit = create!(taylor.admin_roles() { name: "audit" }).await?;
        assert_eq!(
            levels(&taylor).await?,
            ["1:admin".to_owned(), "2:member".into(), format!("{}:admin", audit.id)]
        );
        assert_eq!(taylor.admin_roles().count().await?, 2);

        let changes = taylor.admin_roles().attach_missing(&deploys).await?;
        assert_eq!(changes.attached, [3]);
        assert_eq!(taylor.admin_roles().count().await?, 3);
        assert_eq!(taylor.roles().count().await?, 4);

        Ok(())
    })
    .await
}

#[tokio::test]
async fn many_to_many_writes_read_links_from_the_writer() -> laravel::Result<()> {
    let dir = tempfile::tempdir()?;
    let reader = format!("sqlite://{}?mode=rwc", dir.path().join("reader.sqlite").display());
    let writer = format!("sqlite://{}?mode=rwc", dir.path().join("writer.sqlite").display());
    app(ConnectionConfig::new(&reader)).scope(seed).await?;
    let primary = app(ConnectionConfig::new(&writer));
    primary
        .scope(async || {
            seed().await?;
            let user = User::find_or_fail(1).await?;
            user.admin_roles().attach(3).await?;
            user.roles()
                .update_join_row(1, joined!(Membership { level: "member" }))
                .await?;
            Ok::<_, laravel::Error>(())
        })
        .await?;

    // The replica still lists role 1 as admin and doesn't know about role 3 yet.
    let split = app(ConnectionConfig::new(writer).read(Endpoint::new(reader)));
    let changes = split
        .scope(async || {
            let user = User::find_or_fail(1).await?;
            assert_eq!(levels(&user).await?, ["1:admin", "2:member"]);
            user.roles().sync([1, 2]).await
        })
        .await?;

    // A separate request starts on the replica again, even with sticky reads enabled.
    let detached = split
        .scope(async || {
            let user = User::find_or_fail(1).await?;
            user.admin_roles().detach(1).await
        })
        .await?;
    assert_eq!(changes.detached, [3]);
    assert_eq!(detached, 0);

    primary
        .scope(async || {
            let user = User::find_or_fail(1).await?;
            assert_eq!(levels(&user).await?, ["1:member", "2:member"]);
            Ok(())
        })
        .await
}

/// Each of `user`'s join rows, as the role's key and the row's level, such as `1:admin`.
async fn levels(user: &User) -> laravel::Result<Vec<String>> {
    let rows = db::table("role_user")
        .select(["role_id", "level"])
        .filter(db::col("user_id").eq(user.id))
        .order_by(db::col("role_id"))
        .order_by(db::col("level"))
        .get::<(i64, String)>()
        .await?;
    Ok(rows
        .into_iter()
        .map(|(role, level)| format!("{role}:{level}"))
        .collect())
}

async fn a_filtered_belongs_to_holds_only_a_parent_that_meets_it(app: Application) -> laravel::Result<()> {
    app.scope(async || {
        seed().await?;

        let cards = Card::query().with(Card::reviewer).order_by(Card::id).get().await?;
        let reviewers: Vec<Option<&str>> = cards
            .iter()
            .map(|card| card.reviewer.as_ref().map(|reviewer| reviewer.name.as_str()))
            .collect();
        assert_eq!(reviewers, [Some("Ann"), None, None]);
        let reviewed = Card::query().has(Card::reviewer).get().await?;
        assert_eq!(ids(&reviewed, |card| card.id), [1]);

        let board = Board::query().with_count(Board::cards).find_or_fail(1).await?;
        assert_eq!(board.cards.count(), 2);

        Ok(())
    })
    .await
}

async fn nested_bindings_scope_through_the_filter(app: Application) -> laravel::Result<()> {
    app.scope(async || seed().await).await?;

    app.get("/boards/1/cards/1")
        .await
        .assert_ok()
        .assert_see("Roadmap: open");
    app.get("/boards/1/cards/2").await.assert_not_found();
    app.get("/reviewers/1/cards/1")
        .await
        .assert_ok()
        .assert_see("Ann: open");
    app.get("/reviewers/1/cards/3").await.assert_not_found();
    app.get("/reviewers/2/cards/3").await.assert_not_found();

    // `Role::members` (unfiltered) beats `Role::admins` (filtered), so Taylor binds as a member...
    app.get("/roles/2/members/1")
        .await
        .assert_ok()
        .assert_see("support: Taylor");
    app.get("/roles/3/members/1").await.assert_not_found();

    Ok(())
}

async fn a_filtered_belongs_to_many_writes_only_matching_join_rows_when_a_pair_has_several(
    app: Application,
) -> laravel::Result<()> {
    app.scope(async || {
        let connection = db::default_connection()?;
        for table in ["role_user", "users", "roles"] {
            connection.schema().drop_if_exists(table).await?;
        }
        connection
            .schema()
            .create("users", |table| {
                table.id();
                table.string("name");
            })
            .await?;
        connection
            .schema()
            .create("roles", |table| {
                table.id();
                table.string("name");
            })
            .await?;
        connection
            .schema()
            .create("role_user", |table| {
                table.big_integer("user_id");
                table.big_integer("role_id");
                table.string("level");
                table.unique(["user_id", "role_id", "level"]);
            })
            .await?;

        let user = create!(User { name: "Taylor" }).await?;
        db::table("roles")
            .insert([db::values! { name: "billing" }, db::values! { name: "support" }])
            .await?;
        db::table("role_user")
            .insert([
                db::values! { user_id: user.id, role_id: 1, level: "admin" },
                db::values! { user_id: user.id, role_id: 1, level: "member" },
                db::values! { user_id: user.id, role_id: 2, level: "member" },
            ])
            .await?;

        assert_eq!(user.admin_roles().detach([1, 2]).await?, 1);
        assert_eq!(levels(&user).await?, ["1:member", "2:member"]);

        user.admin_roles().attach(1).await?;
        let changes = user.admin_roles().sync([] as [i64; 0]).await?;
        assert_eq!(changes.detached, [1]);
        assert_eq!(levels(&user).await?, ["1:member", "2:member"]);

        user.admin_roles().attach(1).await?;
        let changes = user.admin_roles().toggle(1).await?;
        assert_eq!(changes.detached, [1]);
        assert_eq!(levels(&user).await?, ["1:member", "2:member"]);

        user.admin_roles().attach(1).await?;
        let updated = user
            .admin_roles()
            .update_join_row(1, joined!(Membership { level: "owner" }))
            .await?;
        assert_eq!(updated, 1);
        assert_eq!(levels(&user).await?, ["1:member", "1:owner", "2:member"]);

        Ok(())
    })
    .await
}

on_each_database! {
    a_filtered_has_many_loads_counts_and_filters_only_its_rows => "laravel_filter_has_many",
    through_relations_apply_the_filters_of_both_relations => "laravel_filter_through",
    creating_through_a_filtered_relation_sets_its_equalities => "laravel_filter_create",
    a_filtered_belongs_to_many_reads_and_writes_only_its_join_rows => "laravel_filter_join_rows",
    a_filtered_belongs_to_many_writes_only_matching_join_rows_when_a_pair_has_several => "laravel_filter_multi_join_rows",
    a_filtered_belongs_to_holds_only_a_parent_that_meets_it => "laravel_filter_belongs_to",
    nested_bindings_scope_through_the_filter => "laravel_filter_bindings",
}
